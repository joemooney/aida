// trace:ARCH-distributed-git-ops | ai:claude
//! Git operations for distributed AIDA.
//!
//! Provides wrappers around git commands for:
//! - Node registration CAS (compare-and-swap) loop
//! - Committing object changes
//! - Push/pull synchronization
//!
//! These operations shell out to the `git` CLI rather than using libgit2,
//! keeping the dependency light and behavior identical to what users see
//! when they run git manually.

#[cfg(unix)]
use crate::launch_policy::inherit_lock;
use anyhow::{Context, Result};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;
use std::{cell::RefCell, ffi::OsString, fs::File, sync::Arc};

#[path = "work_commit.rs"]
#[cfg(unix)]
mod work_commit;
#[cfg(unix)]
pub(crate) use work_commit::PreparedCommit;

#[cfg(feature = "native")]
mod private_rebase;
#[cfg(feature = "native")]
use private_rebase::rebase_auto_merge_onto;

/// Result of a git command execution.
#[derive(Debug)]
pub struct GitResult {
    pub success: bool,
    pub stdout: String,
    pub stderr: String,
    /// Exit code; `None` when git was killed by a signal. trace:BUG-034 | ai:claude
    pub code: Option<i32>,
}

/// Run a git command in the given working directory.
///
/// Sets `AIDA_STORE_WRITE_GUARD` on the git subprocess (BUG-766): the
/// scaffolded pre-commit hook refuses a bulk requirements-store write
/// unless the committing binary carries this marker. Any build compiled
/// from this source has the field-preservation save guards, so tagging
/// every git invocation here is the "built at or after the guard commit"
/// version floor — a stale installed binary (whose `git_ops` predates
/// this line) commits WITHOUT the marker and gets refused by the hook.
/// Scoped to the git subprocess only, never exported process-wide, so a
/// child session's own stale `aida` can't inherit it.
// trace:BUG-766 | ai:claude
fn git(cwd: &Path, args: &[&str]) -> Result<GitResult> {
    git_with_env(cwd, args, &[])
}

/// [`git`] for a call that takes the repository's config lock (`worktree
/// add`, `branch -D`, `git config <key> <value>`): clears a sandbox-left
/// placeholder `config.lock` first and retries once if git still reports it.
// trace:BUG-2211 | ai:claude
fn git_config_writer(cwd: &Path, args: &[&str]) -> Result<GitResult> {
    clear_sandbox_config_lock(cwd);
    let first = git(cwd, args)?;
    if first.success
        || !config_lock::is_config_lock_refusal(first.stderr.as_bytes())
        || clear_sandbox_config_lock(cwd).is_none()
    {
        return Ok(first);
    }
    let retry = config_lock::retry_args(
        &args
            .iter()
            .map(std::ffi::OsString::from)
            .collect::<Vec<_>>(),
    );
    let retry: Vec<String> = retry
        .iter()
        .map(|a| a.to_string_lossy().into_owned())
        .collect();
    let retry: Vec<&str> = retry.iter().map(String::as_str).collect();
    git(cwd, &retry)
}

/// [`git`] with extra environment for this one subprocess (e.g. a C locale
/// where the caller classifies git's stderr).
// trace:BUG-1969 | ai:claude
fn git_with_env(cwd: &Path, args: &[&str], envs: &[(&str, &str)]) -> Result<GitResult> {
    run_git_result(host_git_command(cwd), args, envs)
}

/// [`git`] for a call that contacts `remote`: the remote's stored
/// credentials stay out of every child's `argv`
/// ([`configure_remote_credentials`]).
// trace:BUG-2181 | ai:claude
fn remote_git(cwd: &Path, remote: &str, args: &[&str]) -> Result<GitResult> {
    let cmd = host_remote_git_command(cwd, remote);
    // A network call under the store write lock is bounded, so a hung remote
    // cannot pin the lock for every other writer. trace:BUG-2824 | ai:claude
    if crate::db::any_store_write_lock_held() {
        return run_git_result_with_deadline(cmd, args, &[], locked_remote::deadline());
    }
    run_git_result(cmd, args, &[])
}

// trace:BUG-2824 | ai:claude
fn run_git_result_with_deadline(
    mut cmd: Command,
    args: &[&str],
    envs: &[(&str, &str)],
    limit: std::time::Duration,
) -> Result<GitResult> {
    cmd.env("AIDA_STORE_WRITE_GUARD", env!("CARGO_PKG_VERSION"))
        .envs(envs.iter().copied())
        .args(args);
    let what = format!("git {}", args.join(" "));
    let output = locked_remote::output_with_deadline(cmd, limit, &what)?;
    Ok(GitResult {
        success: output.status.success(),
        stdout: trimmed(&output.stdout),
        stderr: String::from_utf8_lossy(&output.stderr).trim().to_string(),
        code: output.status.code(),
    })
}

// A branch name may end in a space outside ASCII, so only ASCII space goes.
// trace:BUG-3115 | ai:claude
fn trimmed(stdout: &[u8]) -> String {
    let text = String::from_utf8_lossy(stdout);
    text.trim_matches(|c: char| c.is_ascii_whitespace())
        .to_string()
}

fn run_git_result(mut cmd: Command, args: &[&str], envs: &[(&str, &str)]) -> Result<GitResult> {
    let output = cmd
        .env("AIDA_STORE_WRITE_GUARD", env!("CARGO_PKG_VERSION"))
        .envs(envs.iter().copied())
        .args(args)
        .output()
        .with_context(|| format!("Failed to run: git {}", args.join(" ")))?;

    Ok(GitResult {
        success: output.status.success(),
        stdout: trimmed(&output.stdout),
        stderr: String::from_utf8_lossy(&output.stderr).trim().to_string(),
        code: output.status.code(),
    })
}

/// The one way to build a host `git` command over a repository that may be an
/// AIDA store (BUG-1929 F1): `git` run in `cwd`, carrying
/// [`host_git_hardening`] and [`transaction_git_config`]. Callers add the
/// subcommand, its arguments and any stdio or environment. Every
/// execution-capable git call on the store (fetch, pull, push, status, diff,
/// add, commit, anything that walks the tree, runs hooks or contacts a remote)
/// must start here; a raw `Command::new("git")` aimed at the store skips the
/// hardening and lets a planted embedded repository run its config on the
/// host. `aida-cli-lib`'s `bug_1929_store_git_guard` test enforces it.
// trace:BUG-1929 | ai:claude
pub fn host_git_command(cwd: impl AsRef<Path>) -> Command {
    build_host_git_command(cwd.as_ref(), true)
}

/// Build a fetch or read-only probe with store hooks disabled. Store writes
/// must use the ordinary builder to establish the verified hooks profile.
// trace:BUG-2750.AC1 | ai:codex
pub fn host_fetch_git_command(cwd: &Path) -> Command {
    let mut cmd = build_host_git_command(cwd, false);
    cmd.args(["-c", "core.hooksPath=/dev/null"]);
    cmd
}

// trace:BUG-2840 | ai:codex
struct PrivateCheckout {
    live: PathBuf,
    checkout: PathBuf,
    path: std::ffi::OsString,
    lock: Arc<File>,
    committer: Option<(OsString, OsString)>,
}

thread_local! {
    static PRIVATE_CHECKOUT: RefCell<Option<PrivateCheckout>> = const { RefCell::new(None) };
}

#[cfg(feature = "native")]
fn with_private_checkout<T>(
    live: &Path,
    checkout: &Path,
    lock: &Arc<File>,
    f: impl FnOnce() -> Result<T>,
) -> Result<T> {
    struct Reset;
    impl Drop for Reset {
        fn drop(&mut self) {
            PRIVATE_CHECKOUT.set(None);
        }
    }
    anyhow::ensure!(
        PRIVATE_CHECKOUT.with_borrow(Option::is_none),
        "nested checkout scope"
    );
    let env = crate::exec_context::Environment::capture();
    let path = crate::store_hooks::safe_path(live, env.get("PATH").unwrap_or_default());
    let mut git = host_git_command(live);
    let ident = git.args(["var", "GIT_COMMITTER_IDENT"]).output();
    let committer = ident.ok().and_then(|out| {
        let split = out.stdout.windows(2).position(|pair| pair == b" <")?;
        let rest = &out.stdout[split + 2..];
        let email = &rest[..rest.iter().position(|&b| b == b'>')?];
        let name = git_os_str(&out.stdout[..split]).ok()?;
        let email = git_os_str(email).ok()?;
        out.status.success().then(|| (name.into(), email.into()))
    });
    PRIVATE_CHECKOUT.set(Some(PrivateCheckout {
        lock: lock.clone(),
        committer,
        live: live.to_owned(),
        checkout: checkout.to_owned(),
        path: crate::store_hooks::safe_path(checkout, &path),
    }));
    let _reset = Reset;
    f()
}

#[cfg(feature = "native")]
fn git_os_str(bytes: &[u8]) -> Result<&std::ffi::OsStr> {
    #[cfg(unix)]
    return Ok(std::os::unix::ffi::OsStrExt::from_bytes(bytes));
    #[cfg(not(unix))]
    Ok(std::ffi::OsStr::new(std::str::from_utf8(bytes)?))
}

impl PrivateCheckout {
    fn protect(&self, cmd: &mut Command) {
        cmd.env("PATH", &self.path)
            .env_remove("GIT_DIR")
            .env_remove("GIT_WORK_TREE")
            .env_remove("GIT_COMMON_DIR")
            .env_remove("GIT_INDEX_FILE");
        if let Some((name, email)) = &self.committer {
            cmd.env("GIT_COMMITTER_NAME", name)
                .env("GIT_COMMITTER_EMAIL", email);
        }
        #[cfg(unix)]
        inherit_lock(cmd, self.lock.clone());
    }
}

pub(crate) fn protect_private_checkout_probe(cmd: &mut Command) {
    PRIVATE_CHECKOUT.with_borrow(|slot| match slot {
        Some(scope) if cmd.get_current_dir() == Some(&scope.checkout) => scope.protect(cmd),
        _ => (),
    });
}

fn build_host_git_command(cwd: &Path, enable_store_hooks: bool) -> Command {
    PRIVATE_CHECKOUT.with_borrow(|slot| {
        let scope = slot.as_ref().filter(|scope| scope.checkout == cwd);
        let mut cmd = hardened_git(cwd, enable_store_hooks, scope);
        if let Some(scope) = scope {
            scope.protect(&mut cmd);
        }
        cmd
    })
}

fn hardened_git(cwd: &Path, enable_store_hooks: bool, scope: Option<&PrivateCheckout>) -> Command {
    // Git never runs under the mailbox Lifecycle lock. trace:STORY-1843 | ai:claude
    #[cfg(all(unix, feature = "native"))]
    crate::mailbox_lifecycle::enter_lock_class("git");
    // BUG-2169: a contained seat's private clone runs seat-written config and
    // hooks; host git never runs there. Same fixed refusal process as below.
    // trace:BUG-2169 | ai:claude
    if let Some(clone_root) = crate::seat_clone_detect::seat_clone_root(cwd) {
        // BUG-HOME-038: the seat itself, proven contained by capability in a
        // host-leased clone it alone can write (TASK-139), may run git there, with
        // hooks, fsmonitor and every config file but the clone's own off.
        // trace:BUG-HOME-038 | ai:claude
        if crate::seat_clone_detect::contained_in_clone(&clone_root) {
            return contained_seat_git_command(cwd);
        }
        let mut refused = Command::new("sh");
        refused
            .args([
                "-c",
                "printf '%s\n' \"$1\" >&2; exit 1",
                "aida-seat-clone-refusal",
            ])
            .arg(crate::seat_clone_detect::host_git_refusal(&clone_root));
        return refused;
    }
    let checkout = cwd;
    let cwd = scope.map_or(cwd, |scope| scope.live.as_path());
    // BUG-2192: resolve the store hooks directory once per command. The pin
    // below and the refusal check both need it; resolving it twice ran an
    // extra `git rev-parse` and re-verified the hooks on every store git call.
    // trace:BUG-2192 | ai:claude
    let store_hooks = if enable_store_hooks {
        is_store_tree(cwd).then(|| resolve_store_hooks_dir(cwd))
    } else {
        Some(Ok(None))
    };
    let mut cmd = Command::new("git");
    cmd.current_dir(checkout)
        .env_remove(crate::store_locate::INTENT_WRITER_STORE_ENV)
        .args(host_git_hardening_with(cwd, store_hooks.as_ref()))
        .args(transaction_git_config());
    // Every commit an aida build makes in a store tree carries the store
    // write marker, whatever the caller: the shipped hooks key their
    // store-commit handling on it (the commit-msg hook never sources the
    // tree's commit-config when it is set).
    // trace:BUG-1929 | ai:claude
    if is_store_tree(cwd) {
        // Store repacks run through the bounded, explicit GC entry points.
        // trace:BUG-2686 | ai:codex
        cmd.args(["-c", "maintenance.auto=false"]);
        cmd.env("AIDA_STORE_WRITE_GUARD", env!("CARGO_PKG_VERSION"));
        cmd.env("AIDA_STORE_HOOKS_ONLY", "1");
        let path = scope.map(|s| s.path.clone()).unwrap_or_else(|| {
            let env = crate::exec_context::Environment::capture();
            crate::store_hooks::safe_path(cwd, env.get("PATH").unwrap_or_default())
        });
        cmd.env("PATH", &path);
        // Git's empty tree object; never read tree-controlled attributes.
        // Below git 2.40 the variable is ignored, so store git refuses when a
        // contained writer may exist and warns once otherwise (BUG-2131).
        // trace:BUG-2131 | ai:claude
        cmd.env(
            "GIT_ATTR_SOURCE",
            "4b825dc642cb6eb9a060e54bf8d69288fbee4904",
        );
        let refusal =
            crate::store_hooks::ensure_attr_source(cwd)
                .err()
                .or_else(|| match store_hooks {
                    Some(Err(err)) => Some(err),
                    Some(Ok(_)) => None,
                    None => resolve_store_hooks_dir(cwd).err(),
                });
        if let Some(err) = refusal {
            // The builder's contract returns Command, so direct callers get a
            // fixed refusal process, never a partially hardened git command.
            // The static script prints only its first positional argument (the
            // failed check, passed as data, never interpolated into the
            // script) and consumes none of the caller's appended args.
            // trace:BUG-1929 | ai:claude
            let mut refused = Command::new("sh");
            refused
                .current_dir(checkout)
                .env("PATH", path)
                .args([
                    "-c",
                    "printf '%s\n' \"$1\" >&2; exit 1",
                    "aida-store-refusal",
                ])
                .arg(format!("{err:#}"));
            return refused;
        }
    } else {
        cmd.env_remove("AIDA_STORE_HOOKS_ONLY");
    }
    // BUG-1985 F1: a `.gitmodules` `ignore = none` on a planted submodule
    // outranks `diff.ignoreSubmodules`, so incidental status/diff would enter
    // it and run its own config. A per-submodule `-c` outranks `.gitmodules`
    // (only an explicit `--ignore-submodules` flag outranks it, which is how
    // the safety checks recurse into host-owned submodules after
    // `refuse_untrusted_gitlinks`). A `.gitmodules` the override cannot cover
    // gets the fixed refusal process instead.
    // trace:BUG-1985 | ai:claude
    let store = is_store_tree(cwd);
    if store || is_contained_writable_tree(cwd) {
        let value = if store { "all" } else { "dirty" };
        let names = gitmodules_submodule_names(cwd).and_then(|mut names| {
            if scope.is_some() {
                names.extend(gitmodules_submodule_names(checkout)?);
            }
            Ok(names)
        });
        match names {
            Ok(names) => {
                for name in names {
                    cmd.arg("-c")
                        .arg(format!("submodule.{name}.ignore={value}"));
                }
            }
            Err(err) => {
                let mut refused = Command::new("sh");
                refused
                    .current_dir(checkout)
                    .args([
                        "-c",
                        "printf '%s\n' \"$1\" >&2; exit 1",
                        "aida-gitmodules-refusal",
                    ])
                    .arg(format!("{err:#}"));
                return refused;
            }
        }
    }
    cmd
}

/// The seat clone [`host_git_command`] refuses for `cwd`: the clone `cwd` is
/// in, unless this process is proven contained there
/// ([`crate::seat_clone_detect::contained_in_clone`]). `None` when git may run.
// trace:BUG-HOME-038 | ai:claude
pub fn refused_seat_clone(cwd: impl AsRef<Path>) -> Option<PathBuf> {
    let clone_root = crate::seat_clone_detect::seat_clone_root(cwd.as_ref())?;
    (!crate::seat_clone_detect::contained_in_clone(&clone_root)).then_some(clone_root)
}

/// Git for a contained seat in its own leased clone (BUG-HOME-038 ruling,
/// condition 2): no hooks, no fsmonitor, no system or global config file. The clone's
/// own config is the seat's to write and is read as usual. The author and
/// committer default to the user's global identity, which the disabled
/// global config would otherwise drop.
// trace:BUG-HOME-038 | ai:claude
fn contained_seat_git_command(cwd: &Path) -> Command {
    // raw-git-ok(TASK-2053): only for a process proven contained in its own
    // clone (BUG-HOME-038), hardened below.
    let mut cmd = Command::new("git");
    cmd.current_dir(cwd)
        .args([
            "-c",
            "core.hooksPath=/dev/null",
            "-c",
            "core.fsmonitor=false",
        ])
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null");
    for (key, vars) in [
        ("user.name", ["GIT_AUTHOR_NAME", "GIT_COMMITTER_NAME"]),
        ("user.email", ["GIT_AUTHOR_EMAIL", "GIT_COMMITTER_EMAIL"]),
    ] {
        if vars.iter().all(|v| std::env::var_os(v).is_some()) {
            continue;
        }
        // `--global` reads only the user's own file; `/` is no repository.
        // raw-git-ok(TASK-2053): runs in `/`, never in a clone.
        let mut probe = Command::new("git");
        probe
            .current_dir("/")
            .args(["config", "--global", "--get", key]);
        let value = crate::store_hooks::probe_output(probe)
            .ok()
            .filter(|o| o.status.success())
            .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
            .filter(|v| !v.is_empty());
        if let Some(value) = value {
            for var in vars {
                if std::env::var_os(var).is_none() {
                    cmd.env(var, &value);
                }
            }
        }
    }
    cmd
}

/// Every submodule name in the `.gitmodules` git itself would read for the
/// tree holding `cwd`: the checked-out file, or when there is none the index
/// blob, then `HEAD`'s (git's own fallback order). Errors when the registry
/// cannot be read or holds a name a `-c submodule.<name>.ignore=` override
/// cannot express, so the caller fails closed.
// trace:BUG-1985 | ai:claude
fn gitmodules_submodule_names(cwd: &Path) -> Result<Vec<String>> {
    let start = std::path::absolute(cwd).unwrap_or_else(|_| cwd.to_path_buf());
    let Some(top) = start
        .ancestors()
        .find(|a| std::fs::symlink_metadata(a.join(".git")).is_ok())
    else {
        return Ok(Vec::new());
    };
    let file = top.join(".gitmodules");
    if std::fs::symlink_metadata(&file).is_ok() {
        // trace:TASK-1952 | trace:TASK-1942 | ai:claude
        return crate::host_git_cache::gitmodules_file_names(&file, || {
            let source = vec!["--file".into(), file.to_string_lossy().into_owned()];
            gitmodules_names_from(top, vec![source])
        });
    }
    // BUG-2192: the index and HEAD registries change only when the index or
    // HEAD does, so the probe's answer is memoised per process on them.
    // trace:BUG-2192 | ai:claude
    crate::host_git_cache::gitmodules_blob_names(top, || {
        gitmodules_names_from(
            top,
            vec![
                vec!["--blob".into(), ":.gitmodules".into()],
                vec!["--blob".into(), "HEAD:.gitmodules".into()],
            ],
        )
    })
}

/// [`gitmodules_submodule_names`] read from the first of `sources` (`git
/// config` source arguments) that exists, in the repository at `top`.
// trace:BUG-1985 | ai:claude
fn gitmodules_names_from(top: &Path, sources: Vec<Vec<String>>) -> Result<Vec<String>> {
    let blob = sources.len() > 1;
    for source in sources {
        crate::host_git_cache::note_lookup_spawn();
        // raw-git-ok(BUG-1985): `git config` reads one file or blob and never
        // walks the tree; host_git_command itself calls this.
        let mut cmd = Command::new("git");
        cmd.current_dir(top)
            .args(["-c", "core.fsmonitor=false", "config"])
            .args(&source)
            .args(["-z", "--get-regexp", r"^submodule\."]);
        let out =
            crate::store_hooks::probe_output(cmd).context("run git config over .gitmodules")?;
        match out.status.code() {
            Some(0) => {}
            // No submodule key at all.
            Some(1) => return Ok(Vec::new()),
            // An absent blob: try the next source.
            Some(128) if blob => continue,
            _ => anyhow::bail!(
                "refusing to run git in {}: its .gitmodules cannot be read ({}), so host git \
                 cannot be kept out of its submodules",
                top.display(),
                String::from_utf8_lossy(&out.stderr).trim()
            ),
        }
        let mut names: Vec<String> = Vec::new();
        for entry in out.stdout.split(|b| *b == 0).filter(|e| !e.is_empty()) {
            let key = entry.split(|b| *b == b'\n').next().unwrap_or_default();
            let key = std::str::from_utf8(key).ok();
            let name = key
                .and_then(|k| k.strip_prefix("submodule."))
                .and_then(|k| k.rsplit_once('.'))
                .map(|(name, _)| name);
            let Some(name) = name.filter(|n| !n.contains('=') && !n.chars().any(char::is_control))
            else {
                anyhow::bail!(
                    "refusing to run git in {}: its .gitmodules names a submodule host git \
                     cannot be kept out of",
                    top.display()
                );
            };
            if !names.iter().any(|n| n == name) {
                names.push(name.to_string());
            }
        }
        return Ok(names);
    }
    Ok(Vec::new())
}

/// `-c` options that stop a git command from starting automatic maintenance
/// (`maintenance run --auto`, or `gc --auto` on older git). Store writers use
/// them under the write lock ([`transaction_git_config`]); test fixtures use
/// them on every git call, because since git 2.54 the detached geometric
/// repack can prune an object fanout dir while the fixture's next git call
/// writes into it.
// trace:TASK-1717 | ai:claude trace:BUG-2191 | ai:claude
pub const NO_AUTO_MAINTENANCE: [&str; 4] = ["-c", "maintenance.auto=false", "-c", "gc.auto=0"];

/// `-c` options for a git command run inside a store-writer transaction:
/// no automatic maintenance. `git commit`, `fetch`, `merge` and `rebase`
/// otherwise start `maintenance --auto` (or `gc --auto`), which would run
/// optional, possibly detached maintenance and its `pre-auto-gc` hook while
/// the store write lock is held. Store maintenance runs after the
/// transaction instead (`opportunistic_store_gc`). Empty when this thread
/// holds no store write lock. The settings reach child git processes
/// through `GIT_CONFIG_PARAMETERS`.
// trace:TASK-1717 | ai:claude
pub fn transaction_git_config() -> &'static [&'static str] {
    if crate::db::any_store_write_lock_held() {
        &NO_AUTO_MAINTENANCE
    } else {
        &[]
    }
}

/// `-c` options on every host git run (BUG-1929 E1). A contained session can
/// write its worktree and the main checkout's store, so it can plant an
/// embedded repository there (`<dir>/.git` naming a git directory it made)
/// whose own config sets `core.fsmonitor=<cmd>`. A host `git status` or
/// `git diff` that recurses into it would run `<cmd>` outside the sandbox.
/// Command-line `-c` outranks every config file, including the embedded
/// repository's, and reaches child git processes through
/// `GIT_CONFIG_PARAMETERS`.
///
/// - Always: `core.fsmonitor=false`.
/// - In a store tree ([`is_store_tree`]) also `diff.ignoreSubmodules=all`,
///   `submodule.recurse=false` and `fetch.recurseSubmodules=false`, so git
///   never descends into a gitlink at all. A fetch that recursed on demand
///   into a planted `objects/zz/.git` would run its `remote.origin.uploadpack`
///   (F1).
/// - In a code tree a contained session may have written
///   ([`is_contained_writable_tree`]) `diff.ignoreSubmodules=dirty` plus the
///   same two recursion switches (BUG-1985): status and porcelain diff still
///   report a moved gitlink but never run git inside it, where a planted
///   repository's own config could name a filter driver. Other code checkouts
///   keep git's submodule handling: a user project with real submodules must
///   still see them as dirty.
/// - In a store tree also pin core.hooksPath to verified, host-owned shipped
///   hooks. A project hook manager must never load executable store content.
///   Store writes refuse when the host profile cannot be verified.
// trace:BUG-1929 | ai:claude
pub fn host_git_hardening(cwd: &Path) -> Vec<String> {
    host_git_hardening_with(cwd, None)
}

/// [`host_git_hardening`] given the store's already-resolved hooks directory
/// (`None` resolves it here).
// trace:BUG-2192 | ai:claude
fn host_git_hardening_with(
    cwd: &Path,
    store_hooks: Option<&Result<Option<PathBuf>>>,
) -> Vec<String> {
    let mut args = vec!["-c".to_string(), "core.fsmonitor=false".to_string()];
    if !is_store_tree(cwd) {
        // trace:BUG-1985 | ai:claude
        if is_contained_writable_tree(cwd) {
            for setting in CONTAINED_TREE_GIT_CONFIG {
                args.push("-c".to_string());
                args.push(setting.to_string());
            }
        }
        return args;
    }
    for setting in [
        "diff.ignoreSubmodules=all",
        // trace:BUG-2490 | ai:codex
        "rebase.autoStash=false",
        "merge.autoStash=false",
        "submodule.recurse=false",
        "fetch.recurseSubmodules=false",
    ] {
        args.push("-c".to_string());
        args.push(setting.to_string());
    }
    let resolved;
    let store_hooks = match store_hooks {
        Some(hooks) => hooks,
        None => {
            resolved = resolve_store_hooks_dir(cwd);
            &resolved
        }
    };
    let hooks = store_hooks
        .as_ref()
        .ok()
        .and_then(|dir| dir.as_deref())
        .and_then(|dir| dir.to_str().map(str::to_string))
        .unwrap_or_else(|| NO_HOOKS_DIR.to_string());
    #[cfg(test)]
    if DROP_STORE_HOOK_PIN.with(std::cell::Cell::get) {
        return args;
    }
    args.push("-c".to_string());
    args.push(format!("core.hooksPath={hooks}"));
    args
}

// Test-only mutation seam: cannot be selected by an agent or child process.
// trace:BUG-1929 | ai:codex
#[cfg(test)]
thread_local! { static DROP_STORE_HOOK_PIN: std::cell::Cell<bool> = const { std::cell::Cell::new(false) }; }

// Test-only counter of `resolve_store_hooks_dir` calls on this thread, so a
// test can pin how many resolutions one `host_git_command` makes.
// trace:BUG-2192 | ai:claude
#[cfg(test)]
thread_local! { static STORE_HOOKS_RESOLVES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) }; }

/// Refuse launching (or enabling) contained mode when host git is older than
/// 2.40 or its version cannot be parsed (BUG-2131).
// trace:BUG-2131 | ai:claude
pub fn ensure_git_supports_contained() -> Result<()> {
    crate::store_hooks::ensure_git_supports_contained()
}

/// Run `f` with this thread's host git version reported as `version`
/// (`git --version` text). For tests in this and dependent crates; the
/// override is thread-local and restored afterwards, even on panic.
// trace:BUG-2131 | ai:claude
#[doc(hidden)]
pub fn with_host_git_version<R>(version: &str, f: impl FnOnce() -> R) -> R {
    struct Restore(Option<String>);
    impl Drop for Restore {
        fn drop(&mut self) {
            let old = self.0.take();
            crate::store_hooks::FAKE_GIT_VERSION.with(|v| *v.borrow_mut() = old);
        }
    }
    let previous =
        crate::store_hooks::FAKE_GIT_VERSION.with(|v| v.borrow_mut().replace(version.to_string()));
    let _restore = Restore(previous);
    f()
}

/// Record, in the store's host-owned git common directory, that a contained
/// session was launched against `store`. Store git on a later old git then
/// refuses even when the project config does not enable contained mode
/// (a `--sandbox` launch). No-op when `store` is not a git checkout.
// trace:BUG-2131 | ai:claude
pub fn mark_store_contained(store: &Path) -> Result<()> {
    let Some(common) = crate::store_hooks::git_common_dir(store) else {
        return Ok(());
    };
    let marker = common.join(crate::store_hooks::CONTAINED_MARKER);
    if !marker.exists() {
        std::fs::write(
            &marker,
            "A contained AIDA session was launched against this store (BUG-2131).\n",
        )
        .with_context(|| format!("writing {}", marker.display()))?;
    }
    Ok(())
}

/// A hooks directory that holds no hook: git run with it runs none.
// trace:BUG-1929 | ai:claude
pub const NO_HOOKS_DIR: &str = if cfg!(windows) { "NUL" } else { "/dev/null" };

/// Establish and verify the shipped hooks in the host-owned git common directory.
/// Project core.hooksPath is deliberately ignored for store trees. Own-repository
/// stores use their denied .git subtree; other writable-store locations refuse.
// trace:BUG-1929 | ai:codex
pub fn resolve_store_hooks_dir(store: &Path) -> Result<Option<PathBuf>> {
    #[cfg(test)]
    STORE_HOOKS_RESOLVES.with(|n| n.set(n.get() + 1));
    // Read-only lookups `host_git_command` itself depends on, so they cannot
    // be built with it: `rev-parse`, `config --get` and `worktree list` run
    // no hook, fsmonitor, filter or remote helper.
    let read = |args: &[&str]| -> Result<Option<String>> {
        crate::host_git_cache::note_lookup_spawn();
        // raw-git-ok(BUG-1929): read-only lookup used to build the hardening.
        let mut cmd = Command::new("git");
        cmd.env(
            "PATH",
            crate::store_hooks::safe_path(store, &std::env::var_os("PATH").unwrap_or_default()),
        )
        .current_dir(store)
        .args(["-c", "core.fsmonitor=false"])
        .args(args);
        let out = crate::store_hooks::probe_output(cmd)
            .with_context(|| format!("Failed to run: git {}", args.join(" ")))?;
        Ok(out.status.success().then(|| {
            String::from_utf8_lossy(&out.stdout)
                .trim_end_matches(['\n', '\r'])
                .to_string()
        }))
    };
    // BUG-2192: the common directory changes only when the store's `.git`
    // entry or `commondir` file does, so the lookup is memoised per process
    // on them; the checks and hook verification below still run every time.
    // trace:BUG-2192 | ai:claude
    let common = crate::host_git_cache::common_dir(store, || {
        read(&["rev-parse", "--path-format=absolute", "--git-common-dir"])
    })?;
    let Some(common) = common else {
        return Ok(None);
    };
    let common = PathBuf::from(common);
    let dir = common.join("aida-store-hooks");
    let dir = lexically_normal(&dir);
    let store_abs = lexically_normal(&std::path::absolute(store).unwrap_or(store.to_path_buf()));
    let store_real = std::fs::canonicalize(store).unwrap_or_else(|_| store_abs.clone());
    let dir_real = canonical_best_effort(&dir);
    // A store that is its own repository (`<store>/.git` a directory, as in a
    // cloned or override store) keeps its hooks in that git directory. It is
    // not part of the tree a contained session may write (the store's `.git`
    // is denied), so only the working tree counts as "inside the store".
    let common_lex = lexically_normal(&common);
    let common_real = canonical_best_effort(&common_lex);
    let is_own_git_dir = |g: &Path| g == common_lex || g == common_real;
    let in_own_git_dir = (is_own_git_dir(&store_abs.join(".git"))
        || is_own_git_dir(&store_real.join(".git")))
        && (dir.starts_with(&common_lex) || dir_real.starts_with(&common_real));
    if !in_own_git_dir && (dir.starts_with(&store_abs) || dir_real.starts_with(&store_real)) {
        anyhow::bail!(
            "refusing AIDA store write: git's hooks directory for the store at {} is {}, inside the store's \
             own files, which agent sessions can change. Hooks there would run on this machine at every store \
             commit. Nothing was changed. Restore the store's git common directory outside its writable files.",
            store.display(),
            dir.display()
        );
    }
    Ok(Some(crate::store_hooks::establish(&common, store)?))
}

/// `path` with `.` dropped and `..` applied, without touching the filesystem.
// trace:BUG-1929 | ai:claude
fn lexically_normal(path: &Path) -> PathBuf {
    use std::path::Component;
    let mut out = PathBuf::new();
    for part in path.components() {
        match part {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

/// `path` with its longest existing ancestor resolved through symlinks.
// trace:BUG-1929 | ai:claude
fn canonical_best_effort(path: &Path) -> PathBuf {
    let mut rest = Vec::new();
    let mut cur = path;
    loop {
        if let Ok(real) = std::fs::canonicalize(cur) {
            let mut out = real;
            for part in rest.iter().rev() {
                out.push(part);
            }
            return out;
        }
        match (cur.parent(), cur.file_name()) {
            (Some(parent), Some(name)) => {
                rest.push(name.to_os_string());
                cur = parent;
            }
            _ => return path.to_path_buf(),
        }
    }
}

/// The `-c` settings [`host_git_hardening`] adds in a code tree a contained
/// session may have written (BUG-1985 policy A).
// trace:BUG-1985 | ai:claude
pub const CONTAINED_TREE_GIT_CONFIG: [&str; 3] = [
    "diff.ignoreSubmodules=dirty",
    "submodule.recurse=false",
    "fetch.recurseSubmodules=false",
];

/// Could a contained session have written the code tree at `dir` (BUG-1985)?
/// True for a linked worktree, whose `.git` is a pointer file (every pool and
/// session worktree), and for any tree of a repository a contained session
/// was launched against: the BUG-2131 marker sits in its git directory or in
/// its store's. Filesystem reads only, because it runs before every host git
/// call. Claude Code's sandbox denies writes to a worktree's own `.git`
/// pointer and to the main git directory, so a contained session cannot
/// reclassify its tree.
// trace:BUG-1985 | ai:claude
pub fn is_contained_writable_tree(dir: &Path) -> bool {
    let start = std::path::absolute(dir).unwrap_or_else(|_| dir.to_path_buf());
    for ancestor in start.ancestors() {
        let dotgit = ancestor.join(".git");
        let Ok(meta) = std::fs::symlink_metadata(&dotgit) else {
            continue;
        };
        if !meta.is_dir() {
            return true;
        }
        return [dotgit, ancestor.join(".aida-store").join(".git")]
            .iter()
            .any(|git_dir| git_dir.join(crate::store_hooks::CONTAINED_MARKER).exists());
    }
    false
}

/// Refuse host git over a code tree a contained session may have written
/// ([`is_contained_writable_tree`]) unless every gitlink in its index is a
/// submodule the host owns (BUG-1985 policy B). The gitlink must be
/// registered in `.gitmodules`, and its checked-out `.git` (when there is one)
/// must be a pointer file that resolves to a submodule git directory inside
/// the repository's common git directory, which the contained sandbox denies
/// (BUG-1982). A planted embedded repository fails one of these. Its own
/// config can name commands, and `git add -A`, `add -u` and the plumbing
/// diffs recurse into it whatever `diff.ignoreSubmodules` says. Reads only the
/// index, `.gitmodules` and the pointer files. No-op in a store tree
/// ([`refuse_embedded_repos`] covers it) and in other code trees. The safety
/// checks never let git recurse into a submodule even after this passes; they
/// inspect each one themselves ([`worktree_status_porcelain`]).
// trace:BUG-1985 | ai:claude
pub fn refuse_untrusted_gitlinks(tree: &Path) -> Result<()> {
    if is_store_tree(tree) || !is_contained_writable_tree(tree) {
        return Ok(());
    }
    contained_top_gitlinks(tree).map(|_| ())
}

/// The toplevel of the code tree holding `tree` and its validated gitlinks
/// ([`validated_gitlinks`] against the repository's common git directory).
// trace:BUG-1985 | ai:claude
fn contained_top_gitlinks(tree: &Path) -> Result<(PathBuf, Vec<TrustedGitlink>)> {
    let dirs = git(
        tree,
        &[
            "rev-parse",
            "--path-format=absolute",
            "--show-toplevel",
            "--git-common-dir",
        ],
    )?;
    anyhow::ensure!(
        dirs.success,
        "git rev-parse failed in {}: {}",
        tree.display(),
        dirs.stderr
    );
    let mut lines = dirs.stdout.lines();
    let (Some(top), Some(common)) = (lines.next(), lines.next()) else {
        anyhow::bail!("git rev-parse gave no toplevel in {}", tree.display());
    };
    let top = PathBuf::from(top);
    let common = canonical_best_effort(Path::new(common));
    // F3: only a submodule git directory git itself made counts, under
    // `<common>/modules/` or a linked worktree's `<common>/worktrees/<wt>/modules/`.
    // Any other directory inside the common dir (`objects`, `refs`, the common
    // dir's worktree metadata) is not a repository the host owns.
    let owned = |target: &Path| {
        let Ok(rest) = target.strip_prefix(&common) else {
            return false;
        };
        let parts: Vec<Option<&str>> = rest.components().map(|c| c.as_os_str().to_str()).collect();
        matches!(parts.as_slice(), [Some("modules"), _, ..])
            || matches!(
                parts.as_slice(),
                [Some("worktrees"), _, Some("modules"), _, ..]
            )
    };
    let links = validated_gitlinks(&top, None, &owned)?;
    Ok((top, links))
}

/// A gitlink that passed policy B: its path relative to the tree that indexes
/// it, and the canonical submodule git directory its `.git` pointer named when
/// it was checked (`None` when not checked out: nothing to inspect).
// trace:BUG-1985 | ai:claude
struct TrustedGitlink {
    path: String,
    git_dir: Option<PathBuf>,
}

/// Policy B over one index: every gitlink of the repository whose work tree
/// is `work_tree` (with an explicit, already validated `git_dir` for a
/// submodule; `None` for the toplevel) must be registered in that work tree's
/// `.gitmodules`, and a checked-out one must carry a `.git` pointer file whose
/// canonical target satisfies `owned` and is a git directory. Errors (refuses)
/// otherwise.
// trace:BUG-1985 | ai:claude
fn validated_gitlinks(
    work_tree: &Path,
    git_dir: Option<&Path>,
    owned: &dyn Fn(&Path) -> bool,
) -> Result<Vec<TrustedGitlink>> {
    let mut cmd = host_git_command(work_tree);
    if let Some(dir) = git_dir {
        cmd.arg(format!("--git-dir={}", dir.display()))
            .arg(format!("--work-tree={}", work_tree.display()));
    }
    let staged = cmd
        .args(["ls-files", "--stage", "-z"])
        .output()
        .context("run git ls-files")?;
    anyhow::ensure!(
        staged.status.success(),
        "git ls-files failed in {}: {}",
        work_tree.display(),
        String::from_utf8_lossy(&staged.stderr).trim()
    );
    let staged = String::from_utf8_lossy(&staged.stdout).into_owned();
    let links: Vec<&str> = staged
        .split('\0')
        .filter_map(|entry| entry.strip_prefix("160000 "))
        .map(|rest| rest.split_once('\t').map_or(rest, |(_, path)| path))
        .collect();
    if links.is_empty() {
        return Ok(Vec::new());
    }
    // `git config --file` never follows an include from the file, and a
    // missing `.gitmodules` (or no match) is an empty registry.
    let modules = git(
        work_tree,
        &[
            "config",
            "--file",
            &work_tree.join(".gitmodules").to_string_lossy(),
            "-z",
            "--get-regexp",
            r"^submodule\..*\.path$",
        ],
    )?;
    let registered: Vec<&str> = modules
        .stdout
        .split('\0')
        .filter_map(|entry| entry.split_once('\n').map(|(_, path)| path))
        .collect();
    let mut trusted = Vec::new();
    let mut untrusted: Vec<String> = Vec::new();
    for link in links {
        if !registered.contains(&link) {
            untrusted.push(format!("{link} (not in .gitmodules)"));
            continue;
        }
        match submodule_git_dir(&work_tree.join(link), owned) {
            Ok(git_dir) => trusted.push(TrustedGitlink {
                path: link.to_string(),
                git_dir,
            }),
            Err(()) => untrusted.push(format!("{link} (its .git is not a host-owned submodule)")),
        }
    }
    if untrusted.is_empty() {
        return Ok(trusted);
    }
    untrusted.sort_unstable();
    anyhow::bail!(
        "refusing to run git over {}: its index holds a gitlink that is not a host-owned \
         submodule, which a sandboxed session may have planted to run commands on this \
         machine. Check who added it, then remove it with `git rm --cached <path>`: {}",
        work_tree.display(),
        untrusted.join(", ")
    )
}

/// The canonical git directory the checked-out submodule at `dir` points at:
/// `Ok(None)` when it has no `.git` (not checked out; never inspected),
/// `Ok(Some(_))` for a `.git` pointer file naming a git directory that
/// satisfies `owned`, `Err(())` for anything else (a planted directory, a
/// symlink, a pointer elsewhere).
// trace:BUG-1985 | ai:claude
fn submodule_git_dir(dir: &Path, owned: &dyn Fn(&Path) -> bool) -> Result<Option<PathBuf>, ()> {
    let dotgit = dir.join(".git");
    let Ok(meta) = std::fs::symlink_metadata(&dotgit) else {
        return Ok(None);
    };
    if !meta.is_file() {
        return Err(());
    }
    let text = std::fs::read_to_string(&dotgit).map_err(|_| ())?;
    let target = text.trim_end().strip_prefix("gitdir: ").ok_or(())?;
    let target = std::fs::canonicalize(dir.join(target)).map_err(|_| ())?;
    if owned(&target) && target.join("HEAD").is_file() && target.join("objects").is_dir() {
        Ok(Some(target))
    } else {
        Err(())
    }
}

/// [`refuse_untrusted_gitlinks`] plus a refusal for an untracked nested
/// repository that `git add -A` would stage as a new gitlink, in a code tree
/// a contained session may have written. Run before host staging there.
/// No-op in a store tree and in other code trees.
// trace:BUG-1985 | ai:claude
pub fn refuse_untrusted_staging(tree: &Path) -> Result<()> {
    refuse_untrusted_gitlinks(tree)?;
    if is_store_tree(tree) || !is_contained_writable_tree(tree) {
        return Ok(());
    }
    let untracked = git(
        tree,
        &[
            "ls-files",
            "--others",
            "--exclude-standard",
            "--directory",
            "-z",
        ],
    )?;
    anyhow::ensure!(
        untracked.success,
        "git ls-files failed in {}: {}",
        tree.display(),
        untracked.stderr
    );
    // F2: `--directory` collapses an untracked parent to `a/`, so a repository
    // at `a/b/.git` is found by walking each untracked directory for a `.git`
    // entry (file or directory), never by trusting the listed level alone.
    // trace:BUG-1985 | ai:claude
    let mut nested: Vec<String> = Vec::new();
    for dir in untracked.stdout.split('\0').filter(|p| p.ends_with('/')) {
        nested.extend(
            nested_git_entries(&tree.join(dir))?
                .into_iter()
                .map(|found| {
                    found
                        .strip_prefix(tree)
                        .unwrap_or(&found)
                        .display()
                        .to_string()
                }),
        );
    }
    if nested.is_empty() {
        return Ok(());
    }
    nested.sort_unstable();
    anyhow::bail!(
        "refusing to stage {}: it holds an untracked embedded git repository, which a \
         sandboxed session may have planted to run commands on this machine: {}",
        tree.display(),
        nested.join(", ")
    )
}

/// Every directory at or under `dir` that holds a `.git` entry (a nested
/// repository `git add -A` would stage as a gitlink). Symlinks are not
/// followed; an unreadable directory is an error so staging fails closed.
// trace:BUG-1985 | ai:claude
fn nested_git_entries(dir: &Path) -> Result<Vec<PathBuf>> {
    let mut found = Vec::new();
    let mut stack = vec![dir.to_path_buf()];
    while let Some(current) = stack.pop() {
        if std::fs::symlink_metadata(current.join(".git")).is_ok() {
            found.push(current);
            continue;
        }
        let entries = std::fs::read_dir(&current)
            .with_context(|| format!("read untracked directory {}", current.display()))?;
        for entry in entries {
            let entry = entry.with_context(|| format!("read {}", current.display()))?;
            if entry.file_type().is_ok_and(|t| t.is_dir()) {
                stack.push(entry.path());
            }
        }
    }
    Ok(found)
}

/// Is `dir` the root of an AIDA store worktree? True for a directory named
/// `.aida-store` (the attached layout; the only store a contained session can
/// write, and a name a sandboxed session cannot change because the parent is
/// outside its write set), or a directory holding both `objects/` and
/// `metadata.yaml` (an override store).
// trace:BUG-1929 | ai:claude
pub fn is_store_tree(dir: &Path) -> bool {
    let named = |p: &Path| p.file_name().is_some_and(|n| n == ".aida-store");
    named(dir)
        || std::fs::canonicalize(dir).is_ok_and(|c| named(&c))
        || (dir.join("objects").is_dir() && dir.join("metadata.yaml").is_file())
}

/// Refuse to stage, commit or push a store that holds an embedded repository
/// (BUG-1929 E1): a gitlink (mode 160000) in the index, or a `.git` entry
/// (file, directory or symlink) anywhere below the store root other than the
/// root's own pointer. The store holds only YAML; an embedded repository there
/// is planted, and its config can name commands git would run on the host.
/// The walk never follows symlinks. No-op outside a store tree.
// trace:BUG-1929 | ai:claude
pub fn refuse_embedded_repos(store: &Path) -> Result<()> {
    if !is_store_tree(store) {
        return Ok(());
    }
    // A hooks directory inside the store tree refuses the write too.
    // trace:BUG-1929 | ai:claude
    resolve_store_hooks_dir(store)?;
    let mut found: Vec<String> = Vec::new();
    let staged = git(store, &["ls-files", "--stage", "-z"])?;
    anyhow::ensure!(
        staged.success,
        "git ls-files failed in {}: {}",
        store.display(),
        staged.stderr
    );
    for entry in staged.stdout.split('\0') {
        if let Some(path) = entry.strip_prefix("160000 ") {
            let path = path.split_once('\t').map_or(path, |(_, p)| p);
            found.push(format!("{path} (staged gitlink)"));
        }
    }
    let mut stack = vec![store.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            let is_git = entry.file_name().eq_ignore_ascii_case(".git");
            if is_git && dir != store {
                found.push(
                    path.strip_prefix(store)
                        .unwrap_or(&path)
                        .display()
                        .to_string(),
                );
                continue;
            }
            if !is_git && entry.file_type().is_ok_and(|t| t.is_dir()) {
                stack.push(path);
            }
        }
    }
    if found.is_empty() {
        return Ok(());
    }
    found.sort();
    anyhow::bail!(
        "refusing to stage, commit or push the AIDA store at {}: it contains an embedded \
         git repository, which the store never holds and which can run commands on this \
         machine. Remove it after checking who planted it (`git rm --cached <path>` for a \
         staged gitlink): {}",
        store.display(),
        found.join(", ")
    )
}

/// [`refuse_embedded_repos`] plus a gitlink check over the tree of `rev`, for a
/// push: a gitlink an older binary already committed is not published either.
// trace:BUG-1929 | ai:claude
pub fn refuse_embedded_repos_for_push(store: &Path, rev: &str) -> Result<()> {
    refuse_embedded_repos(store)?;
    if !is_store_tree(store) {
        return Ok(());
    }
    let tree = git(store, &["ls-tree", "-r", "-z", "--end-of-options", rev])?;
    if !tree.success {
        // An unborn or unknown rev: git push reports it.
        return Ok(());
    }
    let links: Vec<&str> = tree
        .stdout
        .split('\0')
        .filter(|e| e.starts_with("160000 "))
        .filter_map(|e| e.split_once('\t').map(|(_, p)| p))
        .collect();
    anyhow::ensure!(
        links.is_empty(),
        "refusing to push the AIDA store at {}: {rev} commits an embedded git repository \
         (gitlink), which the store never holds: {}",
        store.display(),
        links.join(", ")
    );
    Ok(())
}

/// Check if a directory is a git repository.
pub fn is_git_repo(path: &Path) -> bool {
    // BUG-2169: host git never runs in a contained seat's private clone, so
    // to host code it is not a repository it may use. trace:TASK-2053 | ai:claude
    if crate::seat_clone_detect::seat_clone_root(path).is_some() {
        return false;
    }
    // A hook refusal must never be misclassified as "not a repository".
    // raw-git-ok(BUG-1929): rev-parse is a read-only identity probe, with fsmonitor off.
    let mut command = Command::new("git");
    command
        .current_dir(path)
        .args(["-c", "core.fsmonitor=false", "rev-parse", "--git-dir"]);
    if is_store_tree(path) {
        command.env(
            "PATH",
            crate::store_hooks::safe_path(path, &std::env::var_os("PATH").unwrap_or_default()),
        );
    }
    command.output().is_ok_and(|out| out.status.success())
}

/// [`is_git_repo`] that tells "git answered: not a repository" (`Ok(false)`)
/// apart from "git could not answer" (`Err`): a spawn failure, a host-git
/// refusal (a contained seat's private clone, BUG-2169), an unreadable
/// config, or any other failure. A caller that would take a local-only path
/// on `false` must not take it on a probe failure.
// trace:BUG-2696 | ai:claude
pub fn probe_git_repo(path: &Path) -> Result<bool> {
    if crate::seat_clone_detect::seat_clone_root(path).is_some() {
        anyhow::bail!(
            "host git does not run in the seat clone at {}",
            path.display()
        );
    }
    // The hardened host builder: fsmonitor off, store hooks pinned, and a
    // fixed refusal process when the store's hooks cannot be verified.
    // Discovery is path-only: an inherited GIT_DIR / GIT_WORK_TREE /
    // GIT_COMMON_DIR would answer about some other repository (or none), so
    // the child never sees them and the marker check below is the whole
    // discovery input, with no ambient environment read on our side.
    let out = host_git_command(path)
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env_remove("GIT_COMMON_DIR")
        .args(["rev-parse", "--git-dir"])
        .output()
        .with_context(|| format!("could not run `git rev-parse` in {}", path.display()))?;
    if out.status.success() {
        return Ok(true);
    }
    // Git exits 128 for "not a repository" and for every other fatal error,
    // and its message is locale prose. Decide from typed evidence instead:
    // only when no repository marker exists at or above `path` can git's
    // path-only discovery failure mean "no repository";
    // every other failure is an error, never a local-only `false`.
    if !repository_marker_reachable(path) {
        return Ok(false);
    }
    anyhow::bail!(
        "`git rev-parse --git-dir` failed in {}: {}",
        path.display(),
        String::from_utf8_lossy(&out.stderr).trim()
    )
}

/// Whether git's path-only repository discovery (the probe strips the
/// `GIT_DIR` family) could find anything from `path`: a `.git` entry
/// (directory, gitfile or symlink) in
/// `path` or any ancestor, or a directory on that chain shaped like a bare
/// repository (`HEAD`, `objects/`, `refs/`). Conservative by design: any
/// marker, or an unreadable entry, counts as reachable.
// trace:BUG-2696 | ai:claude
fn repository_marker_reachable(path: &Path) -> bool {
    let start = std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf());
    start.ancestors().any(|dir| {
        let exists = |name: &str| {
            !matches!(
                std::fs::symlink_metadata(dir.join(name)),
                Err(err) if err.kind() == std::io::ErrorKind::NotFound
            )
        };
        exists(".git") || (exists("HEAD") && exists("objects") && exists("refs"))
    })
}

/// Append AIDA's runtime paths to the repository's git exclude file.
///
/// Linked worktrees expose `.git` as a pointer file, so callers must not assume
/// `<worktree>/.git/info/exclude`. `git rev-parse --git-path info/exclude`
/// resolves the exclude file, which lives in the COMMON git dir: it is one
/// file shared by the main checkout and every linked worktree, so every
/// pattern written here applies repository-wide.
/// Private seat clones instead use their own real `.git/info/exclude`
/// directly, preserving the refusal to execute host Git inside a clone.
///
/// The `.aida` pattern is therefore anchored and narrow: `/.aida/*` hides the
/// root runtime directory's contents (BUG-914: a repository that does not
/// commit AIDA scaffolding must not see `.aida/` as stageable) without
/// matching other directories named `.aida` (template masters such as
/// `aida-core/templates/.aida/`) and without excluding the `.aida` directory
/// itself, so a tracked `.gitignore`'s `!.aida/discipline/**` /
/// `!.aida/config.toml` re-includes still win. A legacy unanchored `.aida/`
/// line, which shadowed both, is rewritten in place.
// trace:BUG-914 trace:BUG-2141 | ai:claude
pub fn ensure_aida_runtime_excluded(worktree: &Path) -> Result<bool> {
    // Private seat clones have their own real .git directory. Never spawn
    // host Git there: its seat-writable config/hooks are deliberately refused.
    // This setup writer needs only the clone-local runtime exclude file.
    // trace:STORY-2630 | ai:codex
    let entries = &[
        AIDA_RUNTIME_EXCLUDE,
        ".aida-store",
        ".aida-store/",
        // Include symlinks on older bases whose ignore only has .codegraph/.
        // trace:STORY-2630 | ai:codex
        ".codegraph",
        ".aida-compete-*.log",
    ];
    let migrations = &[(LEGACY_AIDA_RUNTIME_EXCLUDE, AIDA_RUNTIME_EXCLUDE)];
    if let Some(clone) = crate::seat_clone_detect::seat_clone_root(worktree) {
        return update_clone_exclude_entries(&clone, entries, migrations);
    }
    update_exclude_entries(&resolve_exclude_path(worktree)?, entries, migrations)
}

/// Anchored root-runtime exclude written by [`ensure_aida_runtime_excluded`].
// trace:BUG-2141 | ai:claude
const AIDA_RUNTIME_EXCLUDE: &str = "/.aida/*";

/// The pre-BUG-2141 unanchored entry; migrated in place to
/// [`AIDA_RUNTIME_EXCLUDE`].
// trace:BUG-2141 | ai:claude
const LEGACY_AIDA_RUNTIME_EXCLUDE: &str = ".aida/";

/// Exclude the store's runtime lock files (`.aida/*.lock`, e.g. the store
/// write lock) from git in a store worktree, so `git add -A` (db sync,
/// auto-push) can never commit them, even in a store whose `.gitignore`
/// lacks the pattern. Idempotent; returns whether it wrote anything.
///
/// Only this one anchored pattern belongs here. The store is usually a
/// linked worktree of the PROJECT repo, so `info/exclude` resolves to the
/// project's shared common dir: anything written here applies to the user's
/// whole project, not just the store. Store-scoped ignores (the atomic-write
/// staging files, for example) go in the store's tracked `.gitignore`.
// trace:BUG-1612 trace:BUG-1677 | ai:claude
pub fn ensure_store_lock_excluded(store_root: &Path) -> Result<bool> {
    let exclude_path = resolve_exclude_path(store_root)?;
    append_exclude_entries(&exclude_path, &[".aida/*.lock"])
}

/// Keep host-owned durable retry evidence out of canonical Git publication.
/// The anchored runtime path is reserved in both project and store worktrees.
// trace:TASK-3223 | ai:codex
pub fn ensure_store_redo_excluded(store_root: &Path) -> Result<bool> {
    let exclude_path = resolve_exclude_path(store_root)?;
    append_exclude_entries(&exclude_path, &["/.aida/redo/"])
}

/// `git rev-parse --git-path info/exclude`, absolutized.
// trace:BUG-914 trace:BUG-1612 | ai:claude
fn resolve_exclude_path(worktree: &Path) -> Result<PathBuf> {
    let output = host_git_command(worktree)
        .args(["rev-parse", "--git-path", "info/exclude"])
        .output()
        .with_context(|| {
            format!(
                "resolve worktree-local git exclude for {}",
                worktree.display()
            )
        })?;
    if !output.status.success() {
        anyhow::bail!(
            "git rev-parse --git-path info/exclude failed: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }

    let raw = String::from_utf8_lossy(&output.stdout).trim().to_string();
    if raw.is_empty() {
        anyhow::bail!("git returned an empty path for info/exclude");
    }
    Ok(if Path::new(&raw).is_absolute() {
        PathBuf::from(raw)
    } else {
        worktree.join(raw)
    })
}

// trace:BUG-914 | ai:codex
fn append_exclude_entries(exclude_path: &Path, entries: &[&str]) -> Result<bool> {
    update_exclude_entries(exclude_path, entries, &[])
}

/// Append missing `entries`, first rewriting each `(legacy, replacement)`
/// line in place: the first legacy line becomes the replacement (or is
/// dropped when the replacement is already present), later duplicates are
/// dropped. Idempotent; returns whether it wrote anything.
// trace:BUG-914 trace:BUG-2141 | ai:claude
fn update_exclude_entries(
    exclude_path: &Path,
    entries: &[&str],
    migrations: &[(&str, &str)],
) -> Result<bool> {
    // An absent exclude file is empty; any other read failure is an error,
    // because this function rewrites the whole file and must never replace a
    // user's exclude file with only its own entries.
    // trace:BUG-1677 | ai:claude
    let existing = match crate::read_atomic(exclude_path) {
        Ok(existing) => existing,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(e) => {
            return Err(e).with_context(|| format!("read {}", exclude_path.display()));
        }
    };
    let Some(contents) = amended_exclude_contents(existing, entries, migrations) else {
        return Ok(false);
    };
    if let Some(parent) = exclude_path.parent() {
        std::fs::create_dir_all(parent).with_context(|| format!("create {}", parent.display()))?;
    }
    crate::write_atomic(exclude_path, contents.as_bytes())
        .with_context(|| format!("write {}", exclude_path.display()))?;
    Ok(true)
}

/// Seat-owned Git metadata must never redirect host reads or writes. Pin both
/// directories before inspecting exclude; all subsequent operations use the
/// pinned info directory even if the seat replaces either directory by name.
// trace:STORY-2630 | ai:codex
#[cfg(target_os = "linux")]
fn update_clone_exclude_entries(
    clone: &Path,
    entries: &[&str],
    migrations: &[(&str, &str)],
) -> Result<bool> {
    use std::io::Write;
    use std::os::fd::AsRawFd;
    use std::os::unix::fs::OpenOptionsExt;

    let open_directory = |path: &Path| -> Result<std::fs::File> {
        anyhow::ensure!(
            std::fs::symlink_metadata(path)?.file_type().is_dir(),
            "refusing non-directory clone metadata: {}",
            path.display()
        );
        std::fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
            .open(path)
            .with_context(|| format!("pin clone metadata directory {}", path.display()))
    };
    let git_dir = open_directory(&clone.join(".git"))?;
    let git_path = PathBuf::from(format!("/proc/self/fd/{}", git_dir.as_raw_fd()));
    let info_dir = open_directory(&git_path.join("info"))?;
    let info_path = PathBuf::from(format!("/proc/self/fd/{}", info_dir.as_raw_fd()));
    let exclude_path = info_path.join("exclude");
    let existing = match std::fs::symlink_metadata(&exclude_path) {
        Ok(metadata) => {
            anyhow::ensure!(
                metadata.file_type().is_file(),
                "refusing non-regular clone exclude"
            );
            crate::seat_clone_detect::read_regular_file(&exclude_path)
                .context("refusing unreadable or oversized clone exclude")?
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(error) => return Err(error).context("inspect clone exclude"),
    };
    let Some(contents) = amended_exclude_contents(existing, entries, migrations) else {
        return Ok(false);
    };
    let temporary = info_path.join(format!("exclude.tmp.{}", uuid::Uuid::new_v4()));
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(&temporary)
        .context("create clone exclude temporary file")?;
    let result = (|| -> Result<()> {
        file.write_all(contents.as_bytes())?;
        file.sync_all()?;
        std::fs::rename(&temporary, &exclude_path)?;
        Ok(())
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(&temporary);
    }
    result.context("write clone exclude")?;
    Ok(true)
}

#[cfg(not(target_os = "linux"))]
fn update_clone_exclude_entries(
    _clone: &Path,
    _entries: &[&str],
    _migrations: &[(&str, &str)],
) -> Result<bool> {
    anyhow::bail!("safe clone exclude updates require Linux")
}

// trace:STORY-2630 | ai:codex
fn amended_exclude_contents(
    existing: String,
    entries: &[&str],
    migrations: &[(&str, &str)],
) -> Option<String> {
    let mut changed = false;
    let mut migrated = existing.clone();
    for (legacy, replacement) in migrations {
        if !migrated.lines().any(|line| line.trim() == *legacy) {
            continue;
        }
        let mut have_replacement = migrated.lines().any(|line| line.trim() == *replacement);
        let mut out = String::with_capacity(migrated.len());
        for line in migrated.split_inclusive('\n') {
            if line.trim() == *legacy {
                if !have_replacement {
                    out.push_str(replacement);
                    out.push('\n');
                    have_replacement = true;
                }
                continue;
            }
            out.push_str(line);
        }
        migrated = out;
        changed = true;
    }
    let existing = migrated;
    let mut contents = existing.clone();
    for entry in entries {
        if existing.lines().any(|line| line.trim() == *entry) {
            continue;
        }
        if !contents.is_empty() && !contents.ends_with('\n') {
            contents.push('\n');
        }
        contents.push_str(entry);
        contents.push('\n');
        changed = true;
    }
    changed.then_some(contents)
}

/// Initialize a new git repository.
pub fn init(path: &Path) -> Result<()> {
    std::fs::create_dir_all(path)?;
    let result = git(path, &["init"])?;
    if !result.success {
        anyhow::bail!("git init failed: {}", result.stderr);
    }
    Ok(())
}

/// Keep a pending roster change that drops an advisor out of a sync commit.
///
/// The roster writers (`aida team ...`) commit their own change, so a pending
/// `registry/team.toml` that removes an advisor seat was written by something
/// else, as when a test wrote the hermetic user's roster over the operator's
/// and a sync commit published it (BUG-2209). Before a sync stages the store,
/// this saves the pending file to `<git-dir>/aida/rejected-team.toml`, restores
/// the committed roster, and warns, naming the members it would have removed.
/// Returns those members (empty when nothing was restored).
// trace:BUG-2209 | ai:claude
pub fn protect_roster_advisors(store: &Path) -> Result<Vec<String>> {
    const REL: &str = "registry/team.toml";
    if !is_git_repo(store) {
        return Ok(Vec::new());
    }
    let head = git(store, &["show", &format!("HEAD:{REL}")])?;
    if !head.success {
        // No committed roster (or an unborn branch): nothing to protect.
        return Ok(Vec::new());
    }
    let path = store.join(REL);
    let pending = match std::fs::read_to_string(&path) {
        Ok(text) => Some(text),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        Err(e) => return Err(e).with_context(|| format!("cannot read {}", path.display())),
    };
    let lost = crate::team::advisors_lost(&head.stdout, pending.as_deref());
    if lost.is_empty() {
        return Ok(lost);
    }
    let saved = git(
        store,
        &["rev-parse", "--git-path", "aida/rejected-team.toml"],
    )?;
    let saved = Path::new(saved.stdout.trim());
    let saved = if saved.is_absolute() {
        saved.to_path_buf()
    } else {
        store.join(saved)
    };
    if let Some(text) = &pending {
        if let Some(parent) = saved.parent() {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::write(&saved, text)?;
    }
    let restore = git(store, &["checkout", "-q", "HEAD", "--", REL])?;
    anyhow::ensure!(
        restore.success,
        "git checkout HEAD -- {REL} failed: {}",
        restore.stderr
    );
    eprintln!(
        "WARNING: the pending store change to {REL} removes the advisor seat of {}; it was \
         NOT committed. The committed roster is restored{}. Change seats with `aida team \
         allow-seat` / `aida team disallow-seat`.",
        lost.join(", "),
        if pending.is_some() {
            format!(" and the rejected file saved to {}", saved.display())
        } else {
            String::new()
        }
    );
    Ok(lost)
}

/// Stage specific files.
pub fn add(repo: &Path, paths: &[&str]) -> Result<()> {
    // Preserve conflict stages before git add can implicitly resolve them.
    // trace:BUG-2490 | ai:codex
    if is_store_tree(repo) {
        refuse_unmerged_store_paths(repo)?;
    }
    stage_resolved_paths(repo, paths)
}

// Only structured conflict resolvers may deliberately replace unmerged stages.
// trace:BUG-2490 | ai:codex
fn stage_resolved_paths(repo: &Path, paths: &[&str]) -> Result<()> {
    refuse_embedded_repos(repo)?;
    ensure_index_lock_clear_for_write(repo, 10, 100)?;
    let mut args = vec!["add"];
    args.extend(paths);
    let result = git_with_index_lock_retry(repo, &args)?;
    if !result.success {
        anyhow::bail!("git add failed: {}", result.stderr);
    }
    Ok(())
}

/// Stage all changes (tracked and untracked) in a subdirectory.
pub fn add_all(repo: &Path, subdir: &str) -> Result<()> {
    // trace:BUG-1929 | ai:claude
    refuse_embedded_repos(repo)?;
    // Preserve conflict stages before git add can implicitly resolve them.
    // trace:BUG-2490 | ai:codex
    if is_store_tree(repo) {
        refuse_unmerged_store_paths(repo)?;
    }
    ensure_index_lock_clear_for_write(repo, 10, 100)?;
    let result = git_with_index_lock_retry(repo, &["add", "-A", subdir])?;
    if !result.success {
        anyhow::bail!("git add -A {} failed: {}", subdir, result.stderr);
    }
    Ok(())
}

// Store writes are often unattended drain steps. A leftover per-worktree
// `index.lock` from a crashed or collided writer should not wedge every later
// spec in the drain. trace:BUG-1164 | ai:codex
fn git_with_index_lock_retry(repo: &Path, args: &[&str]) -> Result<GitResult> {
    let mut result = git(repo, args)?;
    if result.success || !looks_like_index_lock_failure(&result.stderr) {
        return Ok(result);
    }

    for _ in 0..5 {
        ensure_index_lock_clear_for_write(repo, 5, 100)?;
        std::thread::sleep(Duration::from_millis(100));
        result = git(repo, args)?;
        if result.success || !looks_like_index_lock_failure(&result.stderr) {
            break;
        }
    }
    Ok(result)
}

fn looks_like_index_lock_failure(stderr: &str) -> bool {
    // external-prose-classifier: git_ops::looks_like_index_lock_failure
    let tokens = crate::external_tool_output::GIT_INDEX_LOCK;
    crate::external_tool_output::contains_any_case_insensitive(stderr, &tokens[..1])
        && crate::external_tool_output::contains_any_case_insensitive(stderr, &tokens[1..])
}

/// TASK-1122: the `-c` overrides that AUTHOR a store commit with the public
/// email when identity redaction is enabled (empty when it is not). Pure so the
/// override construction is unit-tested. trace:TASK-1122 | ai:claude
fn commit_redaction_args(public_email: Option<&str>) -> Vec<String> {
    match public_email {
        Some(email) => vec!["-c".to_string(), format!("user.email={email}")],
        None => Vec::new(),
    }
}

/// Commit staged changes. TASK-1122 / BUG-715: if the machine opted into
/// identity redaction (`[node] public_email` in `~/.aida/config.toml`), the
/// commit is AUTHORED with the public email via a `-c user.email=` override so a
/// redacted machine does not leak its raw (corporate) email in the git author of
/// every store commit — the file CONTENT is already redacted by BUG-715 core;
/// this closes the metadata leak. The `-c` override never rewrites the machine's
/// global git config. trace:TASK-1122 | ai:claude
pub fn commit(repo: &Path, message: &str) -> Result<bool> {
    // external-prose-classifier: git_ops::commit
    refuse_embedded_repos(repo)?; // trace:BUG-1929 | ai:claude
    let (_h, public_email) = read_public_identity();
    let redact = commit_redaction_args(public_email.as_deref());
    let mut argv: Vec<&str> = redact.iter().map(String::as_str).collect();
    argv.extend_from_slice(&["commit", "-m", message]);
    let result = commit_with_lock_recovery(repo, &argv, None)?;
    if result.success {
        Ok(true)
    } else if crate::external_tool_output::contains_any_case_insensitive(
        &result.stdout,
        crate::external_tool_output::GIT_NOTHING_TO_COMMIT,
    ) || crate::external_tool_output::contains_any_case_insensitive(
        &result.stderr,
        crate::external_tool_output::GIT_NOTHING_TO_COMMIT,
    ) {
        Ok(false) // nothing to commit — not an error
    } else {
        Err(commit_failure::error(&result)) // trace:BUG-034 | ai:claude
    }
}

/// Commit ONLY `paths` (`git commit -m <msg> -- <paths>`), leaving every
/// other staged change in the index untouched — a setup command that rewrote
/// one config file must never sweep unrelated work into its commit. Authored
/// with the same identity redaction as [`commit`]. The caller is expected to
/// know the paths are changed; any non-zero exit is an error.
// trace:BUG-1938 | ai:claude
pub fn commit_paths(repo: &Path, message: &str, paths: &[&str]) -> Result<()> {
    refuse_embedded_repos(repo)?; // trace:BUG-1929 | ai:claude
    let (_h, public_email) = read_public_identity();
    let redact = commit_redaction_args(public_email.as_deref());
    let mut argv: Vec<&str> = redact.iter().map(String::as_str).collect();
    argv.extend_from_slice(&["commit", "-q", "-m", message, "--"]);
    argv.extend_from_slice(paths);
    if is_store_tree(repo) {
        validate_store_worktree_paths(repo, paths)?;
    }
    let result = commit_with_lock_recovery(repo, &argv, Some(paths))?;
    if !result.success {
        return Err(commit_failure::error(&result)); // trace:BUG-034 | ai:claude
    }
    Ok(())
}

/// Under the store write lock, commit only the paths just written and staged.
/// Git reads these paths from the worktree. A no-op has no rollback target.
// trace:BUG-3085 | ai:codex
pub fn commit_own_paths(repo: &Path, message: &str, paths: &[&str]) -> Result<Option<String>> {
    if paths.is_empty() {
        return Ok(None);
    }
    let mut args = vec!["diff", "--cached", "--quiet", "--"];
    args.extend_from_slice(paths);
    let diff = git(repo, &args)?;
    match diff.code {
        Some(0) => return Ok(None),
        Some(1) => {}
        _ => anyhow::bail!("cannot inspect the staged paths: {}", diff.stderr),
    }
    commit_paths(repo, message, paths)?;
    Ok(Some(head_sha(repo)?))
}

/// Run one `git commit` argv, first clearing a stale `index.lock` (one no live
/// git process holds) and clearing it again before each lock-contention
/// retry, so an abandoned lock cannot fail every later store commit.
// trace:BUG-034 | ai:claude
fn commit_with_lock_recovery(
    repo: &Path,
    argv: &[&str],
    paths: Option<&[&str]>,
) -> Result<GitResult> {
    if is_store_tree(repo) {
        validate_store_index_paths(repo, paths)?;
    }
    ensure_index_lock_clear_for_write(repo, 10, 100)?;
    commit_failure::with_lock_backoff(
        || git(repo, argv),
        std::thread::sleep,
        || ensure_index_lock_clear_for_write(repo, 1, 0).map(drop),
    )
}

/// Where a store push from `repo` to a remote goes, as decided by the
/// registered [`StorePushGate`].
// trace:STORY-B6B1278890774EF993D2EBC327862470-097 | ai:claude
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StorePushRoute {
    /// Push to the remote as asked.
    Allow,
    /// The remote is excluded, but this clone publishes the store to these
    /// hubs instead (never empty). The first is the clone's store upstream:
    /// store writers rebase onto it when it rejects a push.
    Redirect(Vec<String>),
    /// Never push the store there; the reason.
    Refuse(String),
}

/// Decides where this clone may push the spec store from `repo` to
/// `remote`. Registered once by the CLI (the policy lives in a machine-local
/// layer this crate does not read); unset means every remote is allowed.
// trace:STORY-B6B1278890774EF993D2EBC327862470-097 | ai:claude
pub type StorePushGate = fn(&Path, &str) -> StorePushRoute;

/// The error a store push the gate refuses fails with, so a caller that
/// must not fail (an id allocation that is already committed locally) can
/// defer the publish instead. Test with [`is_store_push_refusal`].
// trace:STORY-B6B1278890774EF993D2EBC327862470-097 | ai:claude
#[derive(Debug)]
pub struct StorePushRefused(pub String);

impl std::fmt::Display for StorePushRefused {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for StorePushRefused {}

/// Is `e` a store push the registered gate refused before git ran?
pub fn is_store_push_refusal(e: &anyhow::Error) -> bool {
    e.downcast_ref::<StorePushRefused>().is_some()
}

static STORE_PUSH_GATE: std::sync::OnceLock<StorePushGate> = std::sync::OnceLock::new();

/// Register the process-wide [`StorePushGate`]. The first registration wins.
// trace:STORY-B6B1278890774EF993D2EBC327862470-097 | ai:claude
pub fn set_store_push_gate(gate: StorePushGate) {
    let _ = STORE_PUSH_GATE.set(gate);
}

/// Does a push of `target` (a branch name or a `<src>:<dst>` refspec) update
/// the spec store branch?
fn targets_store_branch(target: &str) -> bool {
    let dst = target.rsplit(':').next().unwrap_or(target);
    let dst = dst.trim_start_matches('+');
    dst == "aida-store" || dst == "refs/heads/aida-store"
}

/// The registered gate's route for a push of `target` to `remote`. Only a
/// push that updates the store branch is gated.
// trace:STORY-B6B1278890774EF993D2EBC327862470-097 | ai:claude
pub fn store_push_route(repo: &Path, remote: &str, target: &str) -> StorePushRoute {
    if !targets_store_branch(target) {
        return StorePushRoute::Allow;
    }
    STORE_PUSH_GATE
        .get()
        .map_or(StorePushRoute::Allow, |gate| gate(repo, remote))
}

/// The remote a store pull of `branch` from `remote` fetches. Every
/// origin-addressed store pull (`db sync --pull`, `aida pull`, a writer's
/// retry), not only writer retries, reads the first push hub on a clone
/// whose push hubs exclude origin. That hub is where this clone publishes,
/// so it is the tip the next push must fast-forward. Origin only receives
/// this clone's writes through the hub bridge, so a rebase onto origin
/// could miss commits already on the hub and get the next push rejected.
// trace:STORY-B6B1278890774EF993D2EBC327862470-097 | ai:claude
pub fn store_pull_remote(repo: &Path, remote: &str, branch: &str) -> String {
    pull_remote_for_route(store_push_route(repo, remote, branch), remote)
}

/// [`store_pull_remote`] for an already decided route.
fn pull_remote_for_route(route: StorePushRoute, remote: &str) -> String {
    match route {
        StorePushRoute::Redirect(hubs) if !hubs.is_empty() => hubs[0].clone(),
        _ => remote.to_string(),
    }
}

/// Run a redirected store push against each hub: the first hub's result is
/// the push's result (its rejection is the caller's rebase-and-retry signal).
/// The later hubs are pushed only once the first hub accepted, so a commit
/// the writer is about to rebase never lands on a secondary hub; a later hub
/// that fails is reported and left for the hub bridge.
// trace:STORY-B6B1278890774EF993D2EBC327862470-097 | ai:claude
fn push_to_redirect_hubs<T>(
    remote: &str,
    hubs: &[String],
    push_one: impl Fn(&str) -> Result<T>,
    landed: impl Fn(&T) -> bool,
) -> Result<T> {
    let Some((first, rest)) = hubs.split_first() else {
        return Err(StorePushRefused(format!(
            "this clone's push hubs exclude `{remote}` and name no remote configured here"
        ))
        .into());
    };
    anyhow::ensure!(
        hubs.iter().all(|h| h != remote),
        "store push gate redirected `{remote}` to itself"
    );
    let primary = push_one(first);
    if !matches!(&primary, Ok(r) if landed(r)) {
        return primary;
    }
    for hub in rest {
        match push_one(hub) {
            Ok(r) if landed(&r) => {}
            Ok(_) => eprintln!(
                "  Warning: store push to `{hub}` did not land (diverged); the hub bridge reconciles it"
            ),
            Err(e) => eprintln!("  Warning: store push to `{hub}` failed: {e:#}"),
        }
    }
    primary
}

#[cfg(test)]
mod store_push_gate_tests {
    use super::StorePushRoute;
    use super::{pull_remote_for_route, push_to_redirect_hubs, targets_store_branch};

    // trace:STORY-B6B1278890774EF993D2EBC327862470-097.acb959c8 | ai:claude
    #[test]
    fn redirected_push_returns_the_first_hub_and_still_tries_the_rest() {
        let tried = std::cell::RefCell::new(Vec::new());
        let hubs = vec!["gitlab".to_string(), "backup".to_string()];
        let first = push_to_redirect_hubs(
            "origin",
            &hubs,
            |h| {
                tried.borrow_mut().push(h.to_string());
                Ok(h == "gitlab")
            },
            |ok| *ok,
        )
        .unwrap();
        assert!(first);
        assert_eq!(*tried.borrow(), hubs);
        let none = push_to_redirect_hubs("origin", &[], |_| Ok(true), |ok| *ok).unwrap_err();
        assert!(super::is_store_push_refusal(&none), "{none:#}");
        assert!(
            push_to_redirect_hubs("origin", &["origin".into()], |_| Ok(true), |ok| *ok).is_err()
        );
    }

    /// A first hub that rejects (or fails) the push stops the fan-out: the
    /// writer rebases next, so the pre-rebase commit must not land on a
    /// secondary hub.
    // trace:STORY-B6B1278890774EF993D2EBC327862470-097.acb959c8 | ai:claude
    #[test]
    fn redirected_push_skips_later_hubs_when_the_first_does_not_land() {
        let hubs = vec!["gitlab".to_string(), "backup".to_string()];
        let tried = std::cell::RefCell::new(Vec::new());
        let rejected = push_to_redirect_hubs(
            "origin",
            &hubs,
            |h| {
                tried.borrow_mut().push(h.to_string());
                Ok(false)
            },
            |ok| *ok,
        )
        .unwrap();
        assert!(!rejected);
        assert_eq!(*tried.borrow(), vec!["gitlab".to_string()]);

        tried.borrow_mut().clear();
        let failed = push_to_redirect_hubs(
            "origin",
            &hubs,
            |h| -> anyhow::Result<bool> {
                tried.borrow_mut().push(h.to_string());
                anyhow::bail!("unreachable")
            },
            |ok| *ok,
        );
        assert!(failed.is_err());
        assert_eq!(*tried.borrow(), vec!["gitlab".to_string()]);
    }

    /// Every store pull a redirect applies to reads the first push hub; an
    /// allowed or refused remote is pulled as asked.
    // trace:STORY-B6B1278890774EF993D2EBC327862470-097.acb959c8 | ai:claude
    #[test]
    fn redirected_store_pulls_read_the_first_push_hub() {
        let redirect = StorePushRoute::Redirect(vec!["gitlab".into(), "backup".into()]);
        assert_eq!(pull_remote_for_route(redirect, "origin"), "gitlab");
        assert_eq!(
            pull_remote_for_route(StorePushRoute::Allow, "origin"),
            "origin"
        );
        assert_eq!(
            pull_remote_for_route(StorePushRoute::Refuse("no".into()), "github"),
            "github"
        );
        assert_eq!(
            pull_remote_for_route(StorePushRoute::Redirect(Vec::new()), "origin"),
            "origin"
        );
    }

    // trace:STORY-B6B1278890774EF993D2EBC327862470-097.acb959c8 | ai:claude
    #[test]
    fn only_store_branch_targets_are_gated() {
        assert!(targets_store_branch("aida-store"));
        assert!(targets_store_branch("refs/heads/aida-store"));
        assert!(targets_store_branch("abc123:refs/heads/aida-store"));
        assert!(targets_store_branch("+HEAD:aida-store"));
        assert!(!targets_store_branch("main"));
        assert!(!targets_store_branch("abc123:refs/heads/main"));
        assert!(!targets_store_branch("refs/heads/aida-store-backup"));
    }
}

/// Push to the remote. Returns true on success, false if rejected (non-fast-forward).
pub fn push(repo: &Path, remote: &str, branch: &str) -> Result<bool> {
    // external-prose-classifier: git_ops::push
    // `--end-of-options` keeps a dash-led remote or branch from reading as
    // an option. trace:BUG-1622 | ai:claude
    // trace:STORY-B6B1278890774EF993D2EBC327862470-097 | ai:claude
    match store_push_route(repo, remote, branch) {
        StorePushRoute::Allow => {}
        StorePushRoute::Refuse(reason) => return Err(StorePushRefused(reason).into()),
        StorePushRoute::Redirect(hubs) => {
            return push_to_redirect_hubs(remote, &hubs, |hub| push(repo, hub, branch), |ok| *ok)
        }
    }
    refuse_embedded_repos_for_push(repo, "HEAD")?; // trace:BUG-1929 | ai:claude
    let result = remote_git(repo, remote, &["push", "--end-of-options", remote, branch])?;
    if result.success {
        Ok(true)
    } else if crate::external_tool_output::contains_any_case_insensitive(
        &result.stderr,
        crate::external_tool_output::GIT_PUSH_REJECTED,
    ) {
        Ok(false) // push rejected — caller should pull and retry
    } else {
        anyhow::bail!("git push failed: {}", result.stderr);
    }
}

/// Why a `git push` failed. Git reports no structured reason (only an exit
/// status and stderr prose), so [`classify_push_failure`] derives this from
/// stderr through the central `external_tool_output` registry.
// trace:BUG-1969 | ai:claude
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PushFailure {
    /// The remote ref moved (non-fast-forward / fetch first): pull and retry.
    NonFastForward,
    /// The remote refused because the target branch is protected.
    ProtectedRef,
    /// Missing credentials or no write permission on the remote.
    PermissionDenied,
    /// A server-side hook or policy declined the ref update.
    RemoteDeclined,
    /// The remote could not be reached at all (offline / network down).
    Unreachable,
    /// Anything else: surface git's own message.
    Other,
}

// trace:BUG-3079 | ai:codex
fn rejected_refs_moved(stderr: &str) -> bool {
    use crate::external_tool_output::*;
    static MOVED: std::sync::LazyLock<regex::Regex> =
        std::sync::LazyLock::new(|| regex::Regex::new(GIT_PUSH_MOVED_REF).unwrap());
    let moved = stderr.lines().filter_map(|line| {
        let error = line.strip_prefix(GIT_PUSH_REMOTE_ERROR)?;
        MOVED.captures(error.trim_end_matches(' '))?.get(1)
    });
    // Only git's own status table reports a moved ref: it starts at the last
    // `To <url>` line, and a declined hook is never a race. A local hook that
    // quotes a status without a table stays a refusal.
    // trace:BUG-3079 | ai:claude
    let lines: Vec<&str> = stderr.lines().collect();
    if lines
        .iter()
        .any(|line| line.contains(GIT_PUSH_HOOK_DECLINED))
    {
        return false;
    }
    let Some(table) = lines
        .iter()
        .rposition(|line| line.starts_with(GIT_PUSH_TABLE))
    else {
        return false;
    };
    let mut statuses = lines[table + 1..]
        .iter()
        .filter_map(|s| s.trim_start_matches(' ').strip_prefix(GIT_PUSH_STATUS))
        .peekable();
    statuses.peek().is_some()
        && statuses.all(|status| {
            let tail = status.split_once(" -> ").map_or("", |(_, tail)| tail);
            let Some((dest, reason)) = tail.strip_suffix(')').and_then(|s| s.split_once(" ("))
            else {
                return false;
            };
            let matches =
                |m: regex::Match| m.as_str() == dest || m.as_str().ends_with(&format!("/{dest}"));
            reason == GIT_PUSH_OLD_VALUE
                || MOVED.is_match(reason)
                || (reason == GIT_PUSH_UPDATE_FAILED && moved.clone().any(matches))
        })
}

/// Classify a failed `git push`'s stderr. Order matters: protected-ref,
/// permission and server-declined wording all overlap the bare "rejected"
/// that marks a non-fast-forward, and git appends "check access rights"
/// prose to unreachable-host failures too, so the specific classes are
/// tested first and unknown prose falls through to [`PushFailure::Other`]
/// rather than being mistaken for the retryable or offline cases.
// trace:BUG-1969 | ai:claude
pub fn classify_push_failure(stderr: &str) -> PushFailure {
    // external-prose-classifier: git_ops::classify_push_failure
    use crate::external_tool_output::{
        contains_any_case_insensitive as has, GIT_PUSH_PERMISSION_DENIED, GIT_PUSH_PROTECTED_REF,
        GIT_PUSH_REJECTED, GIT_PUSH_REMOTE_DECLINED, GIT_REMOTE_UNREACHABLE,
    };
    if has(stderr, GIT_PUSH_PROTECTED_REF) {
        PushFailure::ProtectedRef
    } else if has(stderr, GIT_PUSH_PERMISSION_DENIED) {
        PushFailure::PermissionDenied
    } else if rejected_refs_moved(stderr) {
        PushFailure::NonFastForward
    } else if has(stderr, GIT_PUSH_REMOTE_DECLINED) {
        PushFailure::RemoteDeclined
    } else if has(stderr, GIT_PUSH_REJECTED) {
        PushFailure::NonFastForward
    } else if has(stderr, GIT_REMOTE_UNREACHABLE) {
        PushFailure::Unreachable
    } else {
        PushFailure::Other
    }
}

/// Result of [`push_exact_outcome`]: pushed, or failed with git's stderr and
/// its [`PushFailure`] class.
// trace:BUG-1969 | ai:claude
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PushOutcome {
    Pushed,
    Failed { kind: PushFailure, stderr: String },
}

/// Push exactly commit `sha` to `remote`'s `branch` (`<sha>:refs/heads/<branch>`).
/// Returns true on success, false if rejected (non-fast-forward), like
/// [`push`]. Store writers capture `sha` under the store write lock and push
/// it after releasing the lock, so a later local commit is never published
/// by accident. Never call this while holding a store write lock: the push
/// runs hooks and network I/O.
// trace:TASK-1717 | ai:claude
#[cfg(feature = "native")]
pub fn push_exact(repo: &Path, remote: &str, sha: &str, branch: &str) -> Result<bool> {
    // external-prose-classifier: git_ops::push_exact
    match push_exact_outcome(repo, remote, sha, branch)? {
        PushOutcome::Pushed => Ok(true),
        PushOutcome::Failed { stderr, .. }
            if crate::external_tool_output::contains_any_case_insensitive(
                &stderr,
                crate::external_tool_output::GIT_PUSH_REJECTED,
            ) =>
        {
            Ok(false)
        }
        PushOutcome::Failed { stderr, .. } => anyhow::bail!("git push failed: {}", stderr),
    }
}

/// [`push_exact`] with the failure classified rather than collapsed to
/// rejected-or-error. `Err` covers refusals before push and failures to
/// obtain a push result (for example, a deadline).
// trace:BUG-1969 trace:TASK-1717 | ai:claude
#[cfg(feature = "native")]
pub fn push_exact_outcome(
    repo: &Path,
    remote: &str,
    sha: &str,
    branch: &str,
) -> Result<PushOutcome> {
    self::push_exact_with_route(repo, remote, sha, branch, true)
}

/// Push to the named remote, refusing a store policy redirect so success
/// is evidence that this remote accepted the commit.
// trace:BUG-dba5aefa4a8f4b11ae8f4609ac7dd19a-016 | ai:codex
#[cfg(feature = "native")]
pub fn push_exact_to_remote(
    repo: &Path,
    remote: &str,
    sha: &str,
    branch: &str,
) -> Result<PushOutcome> {
    self::push_exact_with_route(repo, remote, sha, branch, false)
}

/// Git was started, but the caller could not obtain a push result.
// trace:BUG-2876 | ai:codex
#[cfg(feature = "native")]
#[derive(Debug, thiserror::Error)]
#[error(transparent)]
pub(crate) struct PushStarted(anyhow::Error);

/// Did git start the push that failed with `e`? False for an error raised
/// before any push ran (a refusal, a bad argument, a spawn failure).
// trace:BUG-2902 | ai:claude
#[cfg(feature = "native")]
pub fn push_was_started(e: &anyhow::Error) -> bool {
    e.is::<PushStarted>()
}

#[cfg(feature = "native")]
fn push_exact_with_route(
    repo: &Path,
    remote: &str,
    sha: &str,
    branch: &str,
    allow_redirect: bool,
) -> Result<PushOutcome> {
    anyhow::ensure!(
        !crate::db::any_store_write_lock_held(),
        "refusing to push while this thread holds a store write lock: publish after the store-writer transaction ends"
    );
    // trace:TASK-1930 | ai:agy
    anyhow::ensure!(
        !sha.trim().is_empty(),
        "push_exact requires a non-empty commit SHA"
    );
    reject_option_like("branch", branch)?;
    // `current_branch` reports a detached HEAD as the literal `HEAD`; never
    // turn that into a remote `refs/heads/HEAD`. trace:TASK-1981 | ai:claude
    anyhow::ensure!(
        branch.trim() != "HEAD",
        "refusing to push to a branch named `HEAD`: the local checkout is detached"
    );
    // A store push to a hub this clone excludes goes to its declared hubs
    // instead, before any git runs against the excluded one.
    // trace:STORY-B6B1278890774EF993D2EBC327862470-097 | ai:claude
    match store_push_route(repo, remote, branch) {
        StorePushRoute::Allow => {}
        StorePushRoute::Refuse(reason) => return Err(StorePushRefused(reason).into()),
        StorePushRoute::Redirect(_) if !allow_redirect => {
            return Err(
                StorePushRefused(format!("this clone's push hubs exclude `{remote}`")).into(),
            );
        }
        StorePushRoute::Redirect(hubs) => {
            return push_to_redirect_hubs(
                remote,
                &hubs,
                |hub| push_exact_outcome(repo, hub, sha, branch),
                |o| matches!(o, PushOutcome::Pushed),
            )
        }
    }
    refuse_embedded_repos_for_push(repo, sha)?; // trace:BUG-1929 | ai:claude
    let refspec = format!("{sha}:refs/heads/{branch}");
    // git's own event log says whether a local pre-push hook refused; stderr
    // text alone cannot (a hook may quote a whole status table). The file is
    // private (mode 600), removed when `trace` drops on every path, and its
    // content is never printed: its argv can hold a URL.
    // trace:BUG-3079 | ai:claude
    // Without a file (a full or read-only temp folder) the push runs as
    // before, and a "race" text is not trusted.
    let trace = tempfile::Builder::new()
        .prefix("aida-push-trace-")
        .tempfile()
        .ok();
    #[cfg(test)]
    let trace = trace.filter(|_| !tests::NO_PUSH_TRACE.with(|no| no.get()));
    let trace_path = trace
        .as_ref()
        .map(|t| t.path().to_string_lossy().into_owned());
    #[cfg(test)]
    tests::LAST_PUSH_TRACE.with(|last| last.replace(trace.as_ref().map(|t| t.path().to_owned())));
    let mut envs = vec![("LC_ALL", "C"), ("LANGUAGE", "C")];
    if let Some(path) = &trace_path {
        envs.push((crate::external_tool_output::GIT_TRACE2_EVENT_ENV, path));
    }
    // The failure is classified from stderr prose, so pin git's (and ssh's /
    // libcurl's) messages to untranslated English. trace:BUG-1969 | ai:claude
    // A store push is bounded even outside the lock: a stalled post-verdict
    // publication push must not keep a finished launcher alive. trace:BUG-2824 | ai:claude
    let result = run_git_result_with_deadline(
        host_remote_git_command(repo, remote),
        &["push", "--end-of-options", remote, &refspec],
        &envs,
        locked_remote::deadline(),
    )
    .map_err(|err| {
        // The deadline runner adds context to the spawn I/O error only.
        // Its post-spawn errors are a bare wait I/O error or a deadline.
        if err
            .chain()
            .nth(1)
            .is_some_and(|cause| cause.is::<std::io::Error>())
        {
            err
        } else {
            PushStarted(err).into()
        }
    })?;
    if result.success {
        return Ok(PushOutcome::Pushed);
    }
    let mut kind = classify_push_failure(&result.stderr);
    // trace:BUG-3079 | ai:claude
    if kind == PushFailure::NonFastForward
        && rejected_refs_moved(&result.stderr)
        && !push_trace_allows_race(trace.as_ref().map(|t| t.path()))
    {
        kind = PushFailure::RemoteDeclined;
    }
    Ok(PushOutcome::Failed {
        kind,
        stderr: result.stderr,
    })
}

/// A push's trace2 event log allows the "race" reading only when it is
/// readable, holds the top-level `exit` event, and every pre-push hook the
/// top-level git started ended with code 0. Events of child gits (a `sid`
/// with `/`; for a local-path remote also the server's hooks) do not count.
/// Anything else (refused or killed hook, no log, old git, bad JSON) is not
/// a race.
// trace:BUG-3079 | ai:claude
#[cfg(feature = "native")]
fn push_trace_allows_race(path: Option<&Path>) -> bool {
    use crate::external_tool_output::{GIT_TRACE2_HOOK_CLASS, GIT_TRACE2_PRE_PUSH};
    let Some(Ok(text)) = path.map(std::fs::read_to_string) else {
        return false;
    };
    let mut exited = false;
    let mut hooks: std::collections::HashMap<u64, Option<i64>> = Default::default();
    for line in text.lines() {
        let Ok(event) = serde_json::from_str::<serde_json::Value>(line) else {
            return false;
        };
        let Some(sid) = event.get("sid").and_then(|v| v.as_str()) else {
            return false;
        };
        if sid.contains('/') {
            continue;
        }
        let field = |name: &str| event.get(name).and_then(|v| v.as_str());
        let child = event.get("child_id").and_then(|v| v.as_u64());
        match (field("event"), child) {
            (Some("exit"), _) => exited = true,
            (Some("child_start"), Some(id))
                if field("child_class") == Some(GIT_TRACE2_HOOK_CLASS)
                    && field("hook_name") == Some(GIT_TRACE2_PRE_PUSH) =>
            {
                hooks.insert(id, None);
            }
            (Some("child_exit"), Some(id)) if hooks.contains_key(&id) => {
                hooks.insert(id, event.get("code").and_then(|v| v.as_i64()));
            }
            _ => {}
        }
    }
    exited && hooks.values().all(|code| *code == Some(0))
}

/// Refuse a dash-led `value` that git would read as an option. Used where
/// `--end-of-options` is not honored end to end, e.g. `git pull`, which
/// forwards its remote and branch to `git fetch` without the marker.
/// Mirrors `aida-cli-lib`'s `git_arg_guard::reject_option_like`.
// trace:BUG-1624 | ai:claude
pub fn reject_option_like(what: &str, value: &str) -> Result<()> {
    if value.trim_start().starts_with('-') {
        anyhow::bail!(
            "invalid {what} value `{}`: it starts with `-`, so git would read it as an option",
            value.trim()
        );
    }
    Ok(())
}

/// Fetch one branch into an invocation-private ref and pin its commit before
/// rebasing. FETCH_HEAD is shared mutable state: another fetch (including a
/// code fetch in the same clone) can replace it with multiple branch entries.
/// Keep configured tracking-ref updates, but never read or write FETCH_HEAD.
// trace:TASK-1604 | ai:codex
pub fn fetch_rebase_target(repo: &Path, remote: &str, branch: &str) -> Result<String> {
    fetch_rebase_target_within(repo, remote, branch, None, true)
}

/// [`fetch_rebase_target`]; `limit` bounds the fetch even with no lock held.
// trace:BUG-2824 | ai:claude
fn fetch_rebase_target_within(
    repo: &Path,
    remote: &str,
    branch: &str,
    limit: Option<std::time::Duration>,
    track: bool,
) -> Result<String> {
    // trace:STORY-B6B1278890774EF993D2EBC327862470-097 | ai:claude
    let remote = &store_pull_remote(repo, remote, branch);
    reject_option_like("remote", remote)?;
    reject_option_like("branch", branch)?;
    let source = format!("refs/heads/{branch}");
    let valid = git(repo, &["check-ref-format", &source])?;
    anyhow::ensure!(valid.success, "invalid branch `{branch}`: {}", valid.stderr);
    let target = format!("refs/aida/store-pull/{}", uuid::Uuid::new_v4());
    let refspec = format!("{source}:{target}");
    let result = (|| {
        let mut args = vec!["fetch", "--no-write-fetch-head", "--no-tags"];
        // `--refmap=` empty: only the private ref is written. // trace:BUG-3150 | ai:claude
        args.extend((!track).then_some("--refmap="));
        args.extend([remote.as_str(), &refspec]);
        let fetched = match limit {
            Some(limit) => {
                let cmd = host_remote_git_command(repo, remote);
                run_git_result_with_deadline(cmd, &args, &[], limit)?
            }
            None => remote_git(repo, remote, &args)?,
        };
        anyhow::ensure!(fetched.success, "store fetch failed: {}", fetched.stderr);
        let commit = git(
            repo,
            &["rev-parse", "--verify", &format!("{target}^{{commit}}")],
        )?;
        anyhow::ensure!(
            commit.success,
            "resolve store fetch target failed: {}",
            commit.stderr
        );
        Ok(commit.stdout)
    })();
    // The resolved SHA remains an object even after its temporary ref is gone.
    // Cleanup also runs when fetch fails, without masking the original error.
    let cleanup = git(repo, &["update-ref", "-d", &target]);
    let sha = result?;
    let cleanup = cleanup?;
    anyhow::ensure!(
        cleanup.success,
        "clean up store fetch ref failed: {}",
        cleanup.stderr
    );
    Ok(sha)
}

// trace:BUG-034 | ai:claude
mod commit_failure;
// trace:BUG-2211 | ai:claude
mod config_lock;
mod evidence;
// trace:BUG-2824 | ai:claude
mod locked_remote;
#[cfg(feature = "mailbox-test-support")]
pub use locked_remote::set_test_deadline_for_this_thread as set_locked_remote_test_deadline;
// trace:BUG-2181 | ai:claude
mod remote_credentials;
#[cfg(feature = "native")]
mod remove_path;
pub use crate::allocation_conflicts::{is_sync_refusal, AllocationRefusal};
pub use crate::hypothesis::{is_evidence_refusal, EvidenceRefusal};
pub use config_lock::{
    clear_sandbox_config_lock, config_lock_path, is_sandbox_placeholder,
    output_healing_config_lock, repair_push_upstream, sandbox_config_lock,
};
pub(crate) use remote_credentials::CONFIG_READ_DEADLINE;
pub use remote_credentials::{
    configure_remote_credentials, configure_remote_credentials_with, host_remote_git_command,
    operator_credential_helper_configured, percent_decode, split_http_url_userinfo,
    upstream_remote, with_config_read_deadline, FallbackCredentials, RemoteCredentialsExt,
    GIT_CREDENTIAL_HELPER_SCRIPT,
};

#[cfg(feature = "native")]
pub use remove_path::commit_without_path;

/// Pull with rebase from remote.
///
/// On an AIDA store the rebase runs under the store write lock behind the
/// hypothesis evidence boundary ([`evidence`]): incompatible evidence refuses
/// before Git runs, and success waits for the resulting graph to validate.
pub fn pull_rebase(repo: &Path, remote: &str, branch: &str) -> Result<()> {
    // trace:TASK-1604 | ai:codex
    let target = fetch_rebase_target(repo, remote, branch)?;
    // trace:BUG-2162 | ai:claude
    evidence::with_sync_lock(repo, || rebase_onto_pinned(repo, &target))
}

/// The network half of [`pull_rebase`], for a caller that must not hold the
/// store write lock across it: fetch `branch` with a deadline and return the
/// pinned tip for [`pull_rebase_fetched`] to apply under the lock.
// trace:BUG-2824 | ai:claude
pub fn fetch_store_tip(repo: &Path, remote: &str, branch: &str) -> Result<String> {
    fetch_store_tip_tracked(repo, remote, branch, true)
}

/// [`fetch_store_tip`]; `track` false updates no tracking ref.
// trace:BUG-3150 | ai:claude
fn fetch_store_tip_tracked(repo: &Path, remote: &str, branch: &str, track: bool) -> Result<String> {
    anyhow::ensure!(
        !crate::db::any_store_write_lock_held(),
        "refusing to fetch a publication retry tip while this thread holds a store write lock"
    );
    let limit = Some(locked_remote::deadline());
    fetch_rebase_target_within(repo, remote, branch, limit, track)
}

/// The local half of [`pull_rebase`]: rebase onto an already-fetched commit
/// behind the same admission and evidence checks. It makes no network call.
// trace:BUG-2824 | ai:claude
pub fn pull_rebase_fetched(repo: &Path, target: &str) -> Result<()> {
    evidence::with_sync_lock(repo, || rebase_onto_pinned(repo, target))
}

/// The admission, evidence gate and rebase both halves share; the caller
/// holds the sync lock.
fn rebase_onto_pinned(repo: &Path, target: &str) -> Result<()> {
    {
        // trace:BUG-2501 | ai:codex — public pulls do not adopt pending work or recovery.
        anyhow::ensure!(
            !rebase_in_progress(repo),
            "store pull refused: rebase already in progress; resolve or abort it before retrying"
        );
        if has_tracked_changes_checked(repo)? {
            return Err(DirtyStoreRefusal("store pull refused: uncommitted changes; commit or stash the store before retrying".into()).into());
        }
        let gate = evidence::preflight(repo, target)?;
        // trace:BUG-2501 | ai:codex
        if let StorePullOutcome::AutoMerged { notes } = rebase_auto_merge_onto(repo, target)? {
            for note in notes {
                eprintln!("{note}");
            }
        }
        gate.map_or(Ok(()), |gate| gate.finalize(repo))
    }
}

/// Pull admission ignores untracked files, as Git rebase does. Embedded
/// repositories and unreadable status still refuse.
// trace:BUG-2501 | ai:codex
pub fn has_tracked_changes_checked(repo: &Path) -> Result<bool> {
    let result = git(
        repo,
        &[
            "status",
            "--porcelain",
            "--untracked-files=no",
            "--ignore-submodules=all",
        ],
    )?;
    anyhow::ensure!(
        result.success,
        "git status failed in {}: {}",
        repo.display(),
        result.stderr.trim()
    );
    refuse_embedded_repos(repo)?;
    Ok(!result.stdout.is_empty())
}

/// Pending tracked writes need operator action, never an offline fallback.
// trace:BUG-2501 | ai:codex
#[derive(Debug, thiserror::Error)]
#[error("{0}")]
pub struct DirtyStoreRefusal(pub String);

pub fn is_dirty_store_refusal(error: &anyhow::Error) -> bool {
    error.downcast_ref::<DirtyStoreRefusal>().is_some()
}

/// Retry a rejected store publication without stashing or committing another
/// writer's pending changes. The dirty check and pull share the store lock.
// trace:BUG-2490 | ai:codex
pub fn pull_rebase_store_retry(repo: &Path, remote: &str, branch: &str) -> Result<()> {
    evidence::with_sync_lock(repo, || {
        if has_changes_checked(repo)? {
            return Err(DirtyStoreRefusal(format!(
                "store publication retry refused: pending store changes at {}. \
                 Automatic stashing is disabled; pending changes were preserved. \
                 Review and commit the pending store changes on the host, then retry the command",
                repo.display()
            ))
            .into());
        }
        pull_rebase(repo, remote, branch)
    })
}

// trace:BUG-2490 | ai:codex
fn abort_failed_store_operation(
    repo: &Path,
    operation: &str,
    error: anyhow::Error,
) -> anyhow::Error {
    match git(repo, &[operation, "--abort"]) {
        Ok(abort) if abort.success => error,
        Ok(abort) => anyhow::anyhow!(
            "{error:#}; automatic `git {operation} --abort` also failed: {}",
            abort.stderr
        ),
        Err(abort) => {
            anyhow::anyhow!("{error:#}; automatic `git {operation} --abort` also failed: {abort:#}")
        }
    }
}

/// Outcome of an auto-merging store-leg pull.
#[derive(Debug, Clone)]
pub enum StorePullOutcome {
    /// `git pull --rebase` succeeded with no conflict.
    Clean,
    /// One or more conflicting spec objects were structurally auto-merged
    /// (history unioned, scalars three-way merged with upstream winning collisions) and the rebase completed.
    /// Carries a one-line note per resolved spec for the caller to surface.
    AutoMerged { notes: Vec<String> },
}

/// Pull-rebase the orphan store, auto-reconciling conflicting spec YAMLs.
///
/// Ordinary and reporting pulls share the structural resolver: three-way
/// scalars and set fields, and append-only evidence unioned by id.
/// Known oplog, queue and schedule conflicts retain their existing resolvers.
/// trace:BUG-2501 | ai:codex
///
/// SAFETY: if ANY conflicting path has no union rule, or any structured
/// parse/merge fails, the private rebase stops and the function returns an Err —
/// the caller falls back to the manual-conflict path. We never force-resolve
/// unknown files and never corrupt the store. trace:STORY-641 | ai:claude
///
/// Every success exit, clean or after resolved conflicts, passes the same
/// hypothesis evidence boundary as [`pull_rebase`]. `Clean` means no textual
/// conflict; it may include a descendant commit that writes hypothesis locks
/// the combined graph first established.
#[cfg(feature = "native")]
pub fn pull_rebase_auto_merge(repo: &Path, remote: &str, branch: &str) -> Result<StorePullOutcome> {
    // trace:TASK-1604 | ai:codex
    let target = fetch_rebase_target(repo, remote, branch)?;
    self::auto_merge_pinned(repo, &target, None)?.context("an unprepared pull found HEAD moved")
}

/// A store pull fetched and checked without the store write lock: the remote
/// and branch fetched and, when the fetch worked, HEAD as branch name and
/// commit, the pinned fetched tip, and the evidence gate of exactly these two
/// commits or its refusal.
// trace:BUG-3150 | ai:claude
#[cfg(feature = "native")]
pub struct PreparedStorePull {
    remote: String,
    branch: String,
    fetched: Result<(HeadState, String, Result<Option<evidence::EvidenceGate>>)>,
}

#[cfg(feature = "native")]
type HeadState = (Option<String>, Option<String>);

#[cfg(feature = "native")]
fn head_state(repo: &Path) -> HeadState {
    let read = |args: &[&str]| git(repo, args).ok().filter(|r| r.success).map(|r| r.stdout);
    let branch = read(&["symbolic-ref", "--quiet", "HEAD"]);
    (
        branch,
        read(&["rev-parse", "--verify", "--quiet", "HEAD^{commit}"]),
    )
}

/// Fetch `branch` and prepare the evidence gate before the store write lock.
/// It reads commits and blobs only and writes nothing but the fetch's private
/// ref: no tracking ref, no index, no working file. A failed fetch is kept
/// with its branch; its error is that of [`pull_rebase_auto_merge`].
// trace:BUG-3150 | ai:claude
#[cfg(feature = "native")]
pub fn prepare_store_pull(repo: &Path, remote: &str, branch: &str) -> PreparedStorePull {
    store_pull_seam("fetch");
    let fetched = fetch_store_tip_tracked(repo, remote, branch, false).map(|target| {
        let (on, commit) = head_state(repo);
        // A HEAD on another branch than the one fetched never matches under the lock.
        let on = on.filter(|on| *on == format!("refs/heads/{branch}"));
        let head = (on, commit);
        store_pull_seam("head");
        let gate = evidence::preflight_pinned(repo, &target, head.1.as_deref(), true);
        store_pull_seam("prepared");
        (head, target, gate)
    });
    PreparedStorePull {
        remote: remote.to_string(),
        branch: branch.to_string(),
        fetched,
    }
}

/// [`pull_rebase_auto_merge`] onto a prepared pull, under the store write
/// lock. None when HEAD's branch name or commit moved since the preparation,
/// also after a failed fetch: its gate is then dropped whole and nothing ran.
// trace:BUG-3150 | ai:claude
#[cfg(feature = "native")]
pub fn pull_rebase_auto_merge_prepared(
    repo: &Path,
    prepared: PreparedStorePull,
) -> Result<Option<StorePullOutcome>> {
    let on = format!("refs/heads/{}", prepared.branch);
    let (head, target, gate) = match prepared.fetched {
        Err(_) if head_state(repo).0 != Some(on) => return Ok(None),
        fetched => fetched?,
    };
    track_pinned(repo, &prepared.remote, &prepared.branch, &target)?;
    self::auto_merge_pinned(repo, &target, Some((head, gate)))
}

/// What the fetch of [`pull_rebase_auto_merge`] does to the tracking ref of
/// `branch`, for a pull fetched before the lock: set it to `target` unless it
/// already holds a commit that contains `target`. The caller holds the lock.
// trace:BUG-3150 | ai:claude
#[cfg(feature = "native")]
fn track_pinned(repo: &Path, remote: &str, branch: &str, target: &str) -> Result<()> {
    let remote = store_pull_remote(repo, remote, branch);
    let url = git(repo, &["config", "--get", &format!("remote.{remote}.url")])?;
    if !url.success {
        return Ok(());
    }
    let tracking = format!("refs/remotes/{remote}/{branch}");
    let now = git(repo, &["rev-parse", "--verify", "--quiet", &tracking])?;
    let contains = || git(repo, &["merge-base", "--is-ancestor", target, &now.stdout]);
    if now.success && contains()?.success {
        return Ok(());
    }
    let set = git(repo, &["update-ref", &tracking, target])?;
    anyhow::ensure!(set.success, "update {tracking} failed: {}", set.stderr);
    Ok(())
}

#[cfg(feature = "native")]
fn auto_merge_pinned(
    repo: &Path,
    target: &str,
    prepared: Option<(HeadState, Result<Option<evidence::EvidenceGate>>)>,
) -> Result<Option<StorePullOutcome>> {
    // trace:BUG-2162 | ai:claude
    evidence::with_sync_lock(repo, || {
        // trace:BUG-2501 | ai:codex — public pulls do not adopt pending work or recovery.
        anyhow::ensure!(
            !rebase_in_progress(repo),
            "store pull refused: rebase already in progress; resolve or abort it before retrying"
        );
        if has_tracked_changes_checked(repo)? {
            return Err(DirtyStoreRefusal("store pull refused: uncommitted changes; commit or stash the store before retrying".into()).into());
        }
        let gate = match prepared {
            Some((head, _)) if head != head_state(repo) => return Ok(None), // trace:BUG-3150 | ai:claude
            Some((_, gate)) => gate?,
            None => evidence::preflight(repo, target)?,
        };
        let outcome = rebase_auto_merge_onto(repo, target)?;
        if let Some(gate) = gate {
            gate.finalize(repo)?;
        }
        Ok(Some(outcome))
    })
}

#[cfg(any(test, feature = "mailbox-test-support"))]
thread_local! {
    /// Test builds only: called by a store pull preparation with "fetch"
    /// first, "head" once it read HEAD and "prepared" at its end, and by the
    /// evidence reader with "worktree" before it reads and "hash" between the
    /// read of working files and their hash.
    pub static STORE_PULL_SEAM: std::cell::RefCell<Option<Box<dyn FnMut(&str)>>> =
        std::cell::RefCell::new(None);
}

fn store_pull_seam(point: &str) {
    #[cfg(any(test, feature = "mailbox-test-support"))]
    STORE_PULL_SEAM.with(|s| s.borrow_mut().as_mut().map(|seam| seam(point)));
    let _ = point;
}

#[cfg(feature = "native")]
// trace:BUG-2609 | ai:codex — GIT_EDITOR overrides core.editor, so pin the subprocess environment.
fn rebase_in_worktree(repo: &Path, target: &str, private: bool) -> Result<StorePullOutcome> {
    let mut args = vec!["-c", "rebase.autoStash=false"];
    if private {
        args.extend(["-c", "rebase.updateRefs=false"]);
    }
    args.extend(["rebase", "--end-of-options", target]);
    let result = git(repo, &args)?;
    if result.success {
        return Ok(StorePullOutcome::Clean);
    }

    // The rebase may have paused on a conflict. If we're not actually
    // mid-rebase, this was some other failure — surface it.
    if !rebase_in_progress(repo) {
        anyhow::bail!("git pull --rebase failed: {}", result.stderr);
    }

    continue_rebase(repo)
}

#[cfg(feature = "native")]
fn continue_rebase(repo: &Path) -> Result<StorePullOutcome> {
    let mut notes: Vec<String> = Vec::new();

    // Drive the rebase forward one conflicted step at a time. Each
    // `--continue` may surface a fresh batch of conflicts (one rebased
    // commit at a time), so loop until the rebase is no longer in progress.
    loop {
        let conflicted = unmerged_paths(repo)?;
        if conflicted.is_empty() {
            // No conflicts right now but still mid-rebase — let git advance.
            // trace:BUG-2490 | ai:codex — continuation can create a store commit.
            validate_store_index(repo)?;
            let cont = git_with_env(repo, &["rebase", "--continue"], &[("GIT_EDITOR", "true")])?;
            if !rebase_in_progress(repo) {
                if cont.success || rebase_completed_ok(repo) {
                    return Ok(if notes.is_empty() {
                        StorePullOutcome::Clean
                    } else {
                        StorePullOutcome::AutoMerged { notes }
                    });
                }
                anyhow::bail!("git rebase --continue failed: {}", cont.stderr);
            }
            anyhow::ensure!(
                cont.success,
                "git rebase --continue failed without conflicts: {}",
                cont.stderr
            );
            continue;
        }

        // Every conflicted path must be a structurally-mergeable artifact: a
        // spec object (history union + upstream scalars), the oplog (operations
        // union by id + lamport reconcile), or a per-user queue registry
        // (entry union by requirement_id — BUG-725, the same-user-two-machines
        // collision). Anything else (agreed_counters, blocks, nodes) → bail to
        // the manual path; we never force-resolve files without a known union
        // rule.
        for path in &conflicted {
            if !is_spec_object_path(path)
                && !is_oplog_path(path)
                && !is_queue_registry_path(path)
                && !is_schedule_ledger_path(path)
                && !is_timing_record_path(path)
            {
                anyhow::bail!("rebase conflict in non-mergeable path `{path}` — cannot auto-merge; falling back to manual resolution");
            }
        }

        for path in &conflicted {
            let resolved = if is_oplog_path(path) {
                resolve_oplog_conflict(repo, path)
            } else if is_queue_registry_path(path) {
                resolve_queue_conflict(repo, path)
            } else if is_schedule_ledger_path(path) {
                // trace:STORY-1226 | ai:claude
                resolve_schedule_ledger_conflict(repo, path)
            } else if is_timing_record_path(path) {
                // trace:BUG-2550 | ai:claude
                resolve_timing_record_conflict(repo, path)
            } else {
                resolve_spec_conflict(repo, path, true)
            };
            match resolved {
                Ok(note) => {
                    stage_resolved_paths(repo, &[path])
                        .with_context(|| format!("git add {path} after auto-merge"))?;
                    notes.push(note);
                }
                Err(e) => {
                    anyhow::bail!("structured merge of `{path}` failed: {e:#}");
                }
            }
        }

        // Continue the rebase with the resolved objects staged. Force a
        // no-op editor so `--continue` never blocks waiting for a commit
        // message on a TTY-less drain.
        // trace:BUG-2490 | ai:codex
        validate_store_index(repo)?;
        let cont = git_with_env(repo, &["rebase", "--continue"], &[("GIT_EDITOR", "true")])?;
        if !rebase_in_progress(repo) {
            if cont.success || rebase_completed_ok(repo) {
                return Ok(StorePullOutcome::AutoMerged { notes });
            }
            anyhow::bail!("git rebase --continue failed: {}", cont.stderr);
        }
        // trace:BUG-2501 | ai:codex — a failed continuation must expose conflicts.
        anyhow::ensure!(
            cont.success || !unmerged_paths(repo)?.is_empty(),
            "git rebase --continue failed without conflicts: {}",
            cont.stderr
        );
        // else: another conflicted commit ahead — loop and resolve it too.
    }
}

/// True when a rebase is currently in progress in `repo`.
#[cfg(feature = "native")]
pub fn rebase_in_progress(repo: &Path) -> bool {
    let git_dir = match git(repo, &["rev-parse", "--git-dir"]) {
        Ok(r) if r.success => PathBuf::from(r.stdout),
        _ => return false,
    };
    let git_dir = if git_dir.is_absolute() {
        git_dir
    } else {
        repo.join(git_dir)
    };
    git_dir.join("rebase-merge").exists() || git_dir.join("rebase-apply").exists()
}

/// Refuse mutations while a managed git store is on a disposable HEAD.
///
/// A rebase detaches HEAD by design. Commits made there vanish when the
/// documented recovery command (`git rebase --abort`) restores the branch.
/// Call this before changing any store file, not merely before committing it.
// trace:BUG-1229 | ai:codex
#[cfg(feature = "native")]
pub fn ensure_store_write_safe(repo: &Path) -> Result<()> {
    if !is_git_repo(repo) {
        return Ok(());
    }
    // An unverifiable hook profile makes every store git call the refusal
    // shim, so the HEAD probe below would misreport it as "detached".
    // Surface the failed check itself first.
    // trace:BUG-1929 | ai:claude
    if is_store_tree(repo) {
        // trace:BUG-2131 | ai:claude
        crate::store_hooks::ensure_attr_source(repo)?;
        resolve_store_hooks_dir(repo)?;
    }
    if let Some(state) = store_worktree_issue(repo) {
        anyhow::bail!(
            "refusing AIDA store write: {state}. Run `git -C {} rebase --continue` to finish recovery or `git -C {} rebase --abort`, then retry the AIDA command",
            repo.display(),
            repo.display()
        );
    }
    Ok(())
}

/// Human-readable unsafe store state, shared by write guards and diagnostics.
// trace:BUG-1229 | ai:codex
#[cfg(feature = "native")]
pub fn store_worktree_issue(repo: &Path) -> Option<&'static str> {
    if !is_git_repo(repo) {
        return None;
    }
    // The HEAD probe runs through `host_git_command`, which is the refusal
    // shim when the store's hooks can't be verified: report that instead
    // of a false "detached".
    // trace:BUG-1929 | ai:claude
    // trace:BUG-2131 | ai:claude
    if is_store_tree(repo) && crate::store_hooks::ensure_attr_source(repo).is_err() {
        return Some("contained sessions are enabled and host git is older than 2.40");
    }
    if is_store_tree(repo) && resolve_store_hooks_dir(repo).is_err() {
        return Some("host-owned AIDA store hooks could not be verified");
    }
    let rebasing = rebase_in_progress(repo);
    // `rev-parse --abbrev-ref HEAD` also prints `HEAD` on an unborn but
    // correctly attached branch. `symbolic-ref` distinguishes that harmless
    // initialization state from a genuinely detached checkout.
    let branch = git(repo, &["symbolic-ref", "--quiet", "--short", "HEAD"])
        .ok()
        .filter(|result| result.success)
        .map(|result| result.stdout);
    let detached = branch.is_none();
    // Production orphan stores are linked worktrees (`.git` is a pointer
    // file). Standalone repositories are common in backend tests and embeds,
    // so only linked stores have the canonical branch-name invariant.
    let wrong_branch =
        repo.join(".git").is_file() && branch.as_deref().is_some_and(|name| name != "aida-store");
    match (detached, rebasing) {
        (true, true) => Some("store worktree detached / rebase in progress"),
        (true, false) => Some("store worktree detached"),
        (false, true) => Some("store rebase in progress"),
        (false, false) if wrong_branch => Some("store worktree is not on aida-store branch"),
        (false, false) => None,
    }
}

/// Return the first store git metadata directory (`<git-dir>` or
/// `<git-common-dir>/objects`) that this process cannot write, or `None` when
/// both are writable (or cannot be resolved).
// trace:BUG-2140 | ai:antigravity
#[cfg(feature = "native")]
pub fn store_unwritable_git_path(repo: &Path) -> Option<PathBuf> {
    #[cfg(unix)]
    {
        let writable = |p: &Path| -> bool {
            use std::os::unix::ffi::OsStrExt;
            let Ok(c) = std::ffi::CString::new(p.as_os_str().as_bytes()) else {
                return false;
            };
            // SAFETY: `c` is a valid NUL-terminated path for the call's duration.
            unsafe { libc::access(c.as_ptr(), libc::W_OK) == 0 }
        };
        let dir = |args: &[&str]| {
            git(repo, args)
                .ok()
                .filter(|r| r.success && !r.stdout.is_empty())
                .map(|r| PathBuf::from(r.stdout))
        };
        let git_dir = dir(&["rev-parse", "--absolute-git-dir"]);
        let common = dir(&["rev-parse", "--path-format=absolute", "--git-common-dir"]);
        match (git_dir, common) {
            (Some(g), Some(c)) => {
                if !writable(&g) {
                    Some(g)
                } else {
                    let objects = c.join("objects");
                    (!writable(&objects)).then_some(objects)
                }
            }
            // Can't resolve the git directories: let the commit run and
            // report its own failure.
            _ => None,
        }
    }
    #[cfg(not(unix))]
    None
}

/// Whether this process cannot commit to the store at `repo` and must leave
/// its store change for a host-side aida run to commit (BUG-1929 r4): the
/// store's git directory or object database is not writable here. The
/// contained sandbox write set covers the store's files but denies
/// `<main>/.git`, so a contained session can never write the history. The
/// check is on the filesystem, not `AIDA_CONTAINED`: that variable is set
/// in host-side launcher processes and can leak into host children
/// (BUG-2124), and a host process must never skip its own commit. The host commits the
/// pending YAML at its next store sync (`aida db sync`), which stages
/// through the hardened builder and keeps the embedded-repository refusal.
// trace:BUG-1929 trace:BUG-2140 | ai:antigravity
#[cfg(feature = "native")]
pub fn store_commit_deferred_to_host(repo: &Path) -> bool {
    store_unwritable_git_path(repo).is_some()
}

/// Format the deferral notice for `repo` naming the unwritable git metadata
/// path without assuming a sandboxed session (BUG-2140).
// trace:BUG-2140 | ai:antigravity
#[cfg(feature = "native")]
pub fn format_store_commit_deferred_notice(repo: &Path) -> String {
    let target = store_unwritable_git_path(repo).unwrap_or_else(|| repo.join(".git"));
    format!(
        "note: cannot write {}: store change queued for host commit",
        target.display()
    )
}

/// Tell the user, once per process, that a store change was written but its
/// commit is left to the host (BUG-1929 r4, BUG-2140). A notice, not an error:
/// the write itself succeeded and is visible to every reader.
// trace:BUG-1929 trace:BUG-2140 | ai:antigravity
#[cfg(feature = "native")]
pub fn notice_store_commit_deferred(repo: &Path) {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
        eprintln!("{}", format_store_commit_deferred_notice(repo));
    });
}

/// Commit any pending changes in the git-canonical store worktree on the host
/// through the hardened `add_all` / `commit` (`host_git_command`) path, under
/// the store write lock.
///
/// No-ops (returns `Ok(false)`) when `store_path` is not a git repo, when
/// this process itself cannot write the store's git directory (inside a
/// contained sandbox), or when nothing is pending in the store worktree.
/// Checks `refuse_embedded_repos` and `has_changes_checked` before acquiring
/// `with_store_write_lock` so an unrelated store worktree issue (e.g. a rebase
/// in progress or detached HEAD) does not fail `session end` or contained phases
/// when nothing is pending, while embedded-repository plants still fail loudly.
// trace:BUG-2140 | ai:antigravity
#[cfg(feature = "native")]
pub fn commit_pending_store_changes_on_host(store_path: &Path) -> Result<bool> {
    if !is_git_repo(store_path) || store_commit_deferred_to_host(store_path) {
        return Ok(false);
    }
    refuse_embedded_repos(store_path)?;
    if !has_changes_checked(store_path)? {
        return Ok(false);
    }
    crate::db::with_store_write_lock(store_path, || {
        refuse_embedded_repos(store_path)?;
        protect_roster_advisors(store_path)?; // trace:BUG-2209 | ai:claude
        if !has_changes_checked(store_path)? {
            return Ok(false);
        }
        validate_pending_store_commit(store_path)?;
        add_all(store_path, ".")?;
        commit(store_path, "chore: sync pending changes")
    })
}

/// True when HEAD has advanced and no rebase is in progress (sanity check
/// after a `--continue` that reported a non-zero status but actually finished).
#[cfg(feature = "native")]
fn rebase_completed_ok(repo: &Path) -> bool {
    !rebase_in_progress(repo)
}

/// List the currently-unmerged (conflicted) paths, relative to the repo root.
#[cfg(feature = "native")]
fn unmerged_paths(repo: &Path) -> Result<Vec<String>> {
    let result = git(repo, &["diff", "--name-only", "--diff-filter=U"])?;
    if !result.success {
        anyhow::bail!("git diff --diff-filter=U failed: {}", result.stderr);
    }
    Ok(result
        .stdout
        .lines()
        .map(|l| l.trim().to_string())
        .filter(|l| !l.is_empty())
        .collect())
}

/// True when `path` looks like a spec object: under `objects/` and `.yaml`.
fn is_spec_object_path(path: &str) -> bool {
    let p = path.replace('\\', "/");
    (p.starts_with("objects/") || p.contains("/objects/")) && p.ends_with(".yaml")
}

/// True when `path` is the store's append-only operation log.
fn is_oplog_path(path: &str) -> bool {
    let p = path.replace('\\', "/");
    p == "oplog.yaml" || p.ends_with("/oplog.yaml")
}

/// True when `path` is a per-user queue registry file
/// (`registry/queues/<user>.yaml`).
// trace:BUG-725 | ai:claude
fn is_queue_registry_path(path: &str) -> bool {
    let p = path.replace('\\', "/");
    let rest = if let Some(r) = p.strip_prefix("registry/queues/") {
        r
    } else if let Some(idx) = p.find("/registry/queues/") {
        &p[idx + "/registry/queues/".len()..]
    } else {
        return false;
    };
    rest.ends_with(".yaml") && !rest.contains('/')
}

/// Resolve a conflicted `oplog.yaml` by unioning the operation logs. The
/// `OpLog` is append-only and id-keyed, so `OpLog::merge` (dedupe by op id +
/// lamport reconcile + deterministic sort) is the exact union we want. A
/// single `aida edit` writes BOTH the spec object and the oplog, so without
/// this the spec auto-merge alone would still leave the oplog conflicted and
/// stop the rebase. trace:STORY-641 | ai:claude
#[cfg(feature = "native")]
fn resolve_oplog_conflict(repo: &Path, path: &str) -> Result<String> {
    use crate::oplog::OpLog;

    let ours_yaml = git_show_stage(repo, 2, path)?;
    let theirs_yaml = git_show_stage(repo, 3, path)?;

    let parse = |label: &str, yaml: &Option<String>| -> Result<Option<OpLog>> {
        match yaml {
            Some(y) => {
                let log: OpLog = serde_yaml::from_str(y)
                    .with_context(|| format!("parse {label} stage of {path}"))?;
                Ok(Some(log))
            }
            None => Ok(None),
        }
    };

    let ours = parse("ours", &ours_yaml)?;
    let theirs = parse("theirs", &theirs_yaml)?;

    let (mut merged, other) = match (ours, theirs) {
        (Some(o), Some(t)) => (o, t),
        (Some(o), None) => (o.clone(), o),
        (None, Some(t)) => (t.clone(), t),
        (None, None) => anyhow::bail!("both sides of {path} are absent"),
    };
    merged.merge(&other);

    let yaml = serde_yaml::to_string(&merged)
        .with_context(|| format!("serialize merged oplog for {path}"))?;
    let abs = repo.join(path);
    if let Some(parent) = abs.parent() {
        std::fs::create_dir_all(parent).ok();
    }
    crate::write_atomic(&abs, yaml.as_bytes()).with_context(|| format!("write merged {path}"))?;

    Ok(format!(
        "auto-merged oplog: {} operations after union",
        merged.operations.len()
    ))
}

/// Resolve a conflicted per-user queue registry (`registry/queues/<user>.yaml`)
/// via the pure three-way entry union. Reads the base/ours/theirs blobs from
/// the index stages and writes the merged YAML back to the working tree.
///
/// A missing stage parses as an EMPTY queue: the file may not exist in the
/// merge base (both machines created it concurrently — add/add), or one side
/// may have deleted it (`queue clear`, or the last entry removed). The 3-way
/// union then does the right thing per entry — base-relative removals stay
/// removed, fresh adds survive.
// trace:BUG-725 | ai:claude
#[cfg(feature = "native")]
fn resolve_queue_conflict(repo: &Path, path: &str) -> Result<String> {
    use crate::conflict::merge_queue_three_way;
    use crate::models::QueueEntry;

    let parse = |label: &str, yaml: Option<String>| -> Result<Vec<QueueEntry>> {
        match yaml {
            Some(y) if y.trim().is_empty() => Ok(Vec::new()),
            Some(y) => {
                serde_yaml::from_str(&y).with_context(|| format!("parse {label} stage of {path}"))
            }
            None => Ok(Vec::new()),
        }
    };
    let base = parse("base", git_show_stage(repo, 1, path)?)?;
    let ours = parse("ours", git_show_stage(repo, 2, path)?)?;
    let theirs = parse("theirs", git_show_stage(repo, 3, path)?)?;

    let merged = merge_queue_three_way(&base, &ours, &theirs);

    let yaml = serde_yaml::to_string(&merged)
        .with_context(|| format!("serialize merged queue registry for {path}"))?;
    let abs = repo.join(path);
    if let Some(parent) = abs.parent() {
        std::fs::create_dir_all(parent).ok();
    }
    crate::write_atomic(&abs, yaml.as_bytes()).with_context(|| format!("write merged {path}"))?;

    let n = merged.len();
    Ok(format!(
        "auto-merged queue registry {path}: {n} entr{} after union",
        if n == 1 { "y" } else { "ies" }
    ))
}

/// Resolve a single conflicted spec object via three-way structured merge.
/// Reads the base/ours/theirs blobs from the index stages and writes the
/// merged YAML back to the working tree. Returns a one-line note.
#[cfg(feature = "native")]
fn resolve_spec_conflict(repo: &Path, path: &str, upstream: bool) -> Result<String> {
    use crate::conflict::{merge_spec_three_way, merge_spec_upstream_with_overrides};
    use crate::models::Requirement;

    // Stage 1 = merge base, 2 = ours (HEAD/onto), 3 = theirs (the commit
    // being rebased). Pull conflicts require all three stages; reconciliation
    // retains its legacy no-base union policy.
    let base_yaml = git_show_stage(repo, 1, path)?;
    let ours_yaml = git_show_stage(repo, 2, path)?;
    let theirs_yaml = git_show_stage(repo, 3, path)?;

    let parse = |label: &str, yaml: &Option<String>| -> Result<Option<Requirement>> {
        match yaml {
            Some(y) => {
                let req: Requirement = serde_yaml::from_str(y)
                    .with_context(|| format!("parse {label} stage of {path}"))?;
                Ok(Some(req))
            }
            None => Ok(None),
        }
    };

    let ours = parse("ours", &ours_yaml)?;
    let theirs = parse("theirs", &theirs_yaml)?;
    let base = parse("base", &base_yaml)?;

    // Both sides must exist to do a 3-way merge. If one side deleted the
    // file, that's not an append-only history conflict — defer to manual.
    let (ours, theirs) = match (ours, theirs) {
        (Some(o), Some(t)) => (o, t),
        _ => anyhow::bail!("one side deleted {path}; not auto-mergeable"),
    };
    // A fabricated base cannot distinguish an edit from an independent add.
    // Refuse before writing rather than silently dropping either side's values.
    // trace:BUG-2613 | ai:codex
    if upstream && base.is_none() {
        anyhow::bail!("no merge base for {path}; add/add requires manual resolution");
    }
    // Reconciliation retains its existing symmetric no-base union policy.
    let base = base.unwrap_or_else(|| ours.clone());

    // trace:BUG-2501 | ai:codex — reconciliation keeps its symmetric policy.
    // trace:BUG-2613 | ai:codex
    let (merged, mut overridden) = if upstream {
        merge_spec_upstream_with_overrides(&base, &ours, &theirs)
    } else {
        (merge_spec_three_way(&base, &ours, &theirs), Vec::new())
    };

    for field in &mut overridden {
        if field == "implementation_info" {
            let dropped = serde_json::to_string(&theirs.implementation_info)?;
            *field = format!("{field} (dropped {dropped})");
        }
    }
    let yaml = serde_yaml::to_string(&merged)
        .with_context(|| format!("serialize merged requirement for {path}"))?;
    let abs = repo.join(path);
    if let Some(parent) = abs.parent() {
        std::fs::create_dir_all(parent).ok();
    }
    // Use the atomic writer: the store object dir is a known torn-write race
    // path (TASK-331) and a concurrent reader can otherwise see a half-file.
    crate::write_atomic(&abs, yaml.as_bytes()).with_context(|| format!("write merged {path}"))?;

    let spec_label = merged
        .agreed_id
        .clone()
        .or_else(|| merged.spec_id.clone())
        .unwrap_or_else(|| path.to_string());
    let hist_count = merged.history.len();
    // trace:BUG-dba5aefa4a8f4b11ae8f4609ac7dd19a-022 | ai:codex
    let kept_local = merged.status != ours.status || merged.custom_status != ours.custom_status;
    let mut policy = if upstream { "upstream" } else { "LWW" };
    if upstream && kept_local {
        policy = "local";
    }
    let dropped = if kept_local { &ours } else { &theirs };
    let field_count = overridden.len();
    overridden.retain(|name| name != "status");
    let (status, status_note) = if overridden.len() != field_count {
        let label = |req: &Requirement| match &req.custom_status {
            Some(custom) => format!("{} (custom {custom:?})", req.status),
            None => req.status.to_string(),
        };
        (
            label(&merged),
            format!("; dropped status {}", label(dropped)),
        )
    } else if upstream {
        // trace:BUG-2875 | ai:codex
        let dropped = crate::conflict::pull_reverted_local_status(&base, &ours, &theirs);
        let note = dropped.map_or_else(String::new, |status| format!("; dropped status {status}"));
        (merged.effective_status(), note)
    } else {
        (merged.effective_status(), String::new())
    };
    let override_note = if overridden.is_empty() {
        String::new()
    } else {
        format!(
            "; upstream overrode local fields: {}",
            overridden.join(", ")
        )
    };
    Ok(format!(
        "auto-merged {spec_label}: unioned {hist_count} history entr{}, status {policy}={status}{status_note}{override_note}",
        if hist_count == 1 { "y" } else { "ies" }
    ))
}

/// `git show :<stage>:<path>` — returns None when the stage is absent.
#[cfg(feature = "native")]
fn git_show_stage(repo: &Path, stage: u8, path: &str) -> Result<Option<String>> {
    let spec = format!(":{stage}:{path}");
    let result = git(repo, &["show", &spec])?;
    if result.success {
        Ok(Some(result.stdout))
    } else {
        // Missing stage (e.g. add/add) is not an error here.
        Ok(None)
    }
}

/// True when `path` is the shared block registry (`registry/blocks.yaml`).
fn is_registry_blocks_path(path: &str) -> bool {
    let p = path.replace('\\', "/");
    p == "registry/blocks.yaml" || p.ends_with("/registry/blocks.yaml")
}

/// True when `path` is the shared node roster (`registry/nodes.toml`).
fn is_registry_nodes_path(path: &str) -> bool {
    let p = path.replace('\\', "/");
    p == "registry/nodes.toml" || p.ends_with("/registry/nodes.toml")
}

/// True when `path` is a per-job schedule ledger (`schedule/<job>.yaml`,
/// STORY-1226). Resolved last-writer-wins on merge.
// trace:STORY-1226 | ai:claude
fn is_schedule_ledger_path(path: &str) -> bool {
    let p = path.replace('\\', "/");
    let rel = p
        .rsplit_once("/schedule/")
        .map(|(_, r)| r)
        .or_else(|| p.strip_prefix("schedule/"));
    match rel {
        Some(r) => !r.contains('/') && r.ends_with(".yaml"),
        None => false,
    }
}

/// True when `path` is a published timing record,
/// `timings/<TYPE>/<shard>/<ID>.json` (STORY-1480).
// trace:BUG-2550 | ai:claude
fn is_timing_record_path(path: &str) -> bool {
    let p = path.replace('\\', "/");
    match p.strip_prefix("timings/") {
        Some(rel) => rel.split('/').count() == 3 && rel.ends_with(".json"),
        None => false,
    }
}

/// The typed timing-record merger: given our and their side of a conflicted
/// record (either may be absent), return the merged text and how many
/// entries their side contributed, or refuse. Installed by the CLI, which
/// owns the record's schema (`TimingRecord`); aida-core cannot parse it.
// trace:BUG-2550 | ai:claude
pub type TimingRecordMerger = fn(Option<&str>, Option<&str>) -> Result<(String, usize)>;

fn timing_record_merger_slot() -> &'static std::sync::OnceLock<TimingRecordMerger> {
    static SLOT: std::sync::OnceLock<TimingRecordMerger> = std::sync::OnceLock::new();
    &SLOT
}

/// Install the process-wide timing-record merger (first install wins).
/// Without one, a timing-record conflict falls back to manual resolution.
// trace:BUG-2550 | ai:claude
pub fn install_timing_record_merger(merger: TimingRecordMerger) {
    let _ = timing_record_merger_slot().set(merger);
}

/// Union-merge two sides of a conflicted timing record and write the result.
/// Two clones that each auto-bump the same merge both publish the spec's
/// record (BUG-2550); the record is append-only evidence, so the union is the
/// only correct answer. The merge goes through the installed typed merger,
/// which refuses any side the production reader would not read losslessly;
/// a refusal leaves both sides untouched and the pull falls back to manual.
// trace:BUG-2550 | ai:claude
fn resolve_timing_record_conflict(repo: &Path, path: &str) -> Result<String> {
    let Some(merger) = timing_record_merger_slot().get() else {
        anyhow::bail!("no timing-record merger is installed for `{path}`");
    };
    let ours = git_show_stage(repo, 2, path)?;
    let theirs = git_show_stage(repo, 3, path)?;
    let (merged, added) = merger(ours.as_deref(), theirs.as_deref())
        .with_context(|| format!("refusing to auto-merge timing record `{path}`"))?;
    let abs = repo.join(path);
    if let Some(parent) = abs.parent() {
        std::fs::create_dir_all(parent).ok();
    }
    crate::write_atomic(&abs, merged.as_bytes()).with_context(|| format!("write merged {path}"))?;
    Ok(format!(
        "timing record `{path}`: union of both sides ({added} entr{} added)",
        if added == 1 { "y" } else { "ies" }
    ))
}

// trace:BUG-dba5aefa4a8f4b11ae8f4609ac7dd19a-018 | ai:codex
#[cfg(feature = "native")]
pub(crate) fn store_merge_issue(repo: &Path) -> Result<Option<String>> {
    if matches!(repo.join(".git").symlink_metadata(), Err(e) if e.kind() == std::io::ErrorKind::NotFound)
    {
        return Ok(None);
    }
    let pending = merge_head_present(repo).context("could not determine store merge state")?;
    Ok(pending.then(|| format!(
        "An earlier store merge was interrupted. Save uncommitted store files first (aborting can discard staged changes), then run `git -C {} merge --abort`. With a clean store worktree, run `aida remote reconcile --execute`.",
        crate::work_binding::shell_quote(&repo.to_string_lossy())
    )))
}

#[cfg(feature = "native")]
fn merge_head_present(repo: &Path) -> Result<bool> {
    use std::os::unix::ffi::OsStrExt;
    let mut command = host_fetch_git_command(repo);
    for key in ["GIT_DIR", "GIT_WORK_TREE", "GIT_COMMON_DIR"] {
        command.env_remove(key);
    }
    command.args(["rev-parse", "--show-prefix", "--absolute-git-dir"]);
    let out = crate::store_hooks::probe_output(command)?;
    let stdout = out.stdout.strip_prefix(b"\n").unwrap_or_default();
    let path = Path::new(std::ffi::OsStr::from_bytes(
        stdout.strip_suffix(b"\n").unwrap_or(stdout),
    ));
    let stderr = String::from_utf8_lossy(&out.stderr);
    anyhow::ensure!(out.status.success() && path.is_absolute(), "{stderr}");
    match path.join("MERGE_HEAD").symlink_metadata() {
        Ok(metadata) if metadata.is_file() => Ok(true),
        Ok(_) => anyhow::bail!("MERGE_HEAD is not a regular file"),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e.into()),
    }
}

/// True when a merge is currently in progress in `repo` (MERGE_HEAD exists).
#[cfg(feature = "native")]
fn merge_in_progress(repo: &Path) -> bool {
    merge_head_present(repo).unwrap_or(false)
}

/// Union-MERGE `ref_` into the orphan store's HEAD, auto-reconciling
/// conflicting store artifacts — the merge-commit counterpart of
/// [`pull_rebase_auto_merge`], built for `aida remote reconcile` (BUG-714).
///
/// Why a merge and not a rebase: multi-hub divergence means BOTH tips are
/// already *published* (each hub holds one). A rebase rewrites one side's
/// published commits, so that hub could never fast-forward to the result. A
/// merge commit has both tips as parents — every hub fast-forwards to the
/// union and the divergence heals without force-pushing a shared branch.
///
/// Conflict handling mirrors the store pull leg, extended with the registry
/// files the rebase path deliberately bails on:
/// - `objects/**/*.yaml` → [`crate::conflict::merge_spec_three_way`]
/// - `oplog.yaml` → operation-log union by op id
/// - `registry/queues/*.yaml` → [`crate::conflict::merge_queue_three_way`]
///   (3-way entry union by requirement_id — BUG-725)
/// - `registry/blocks.yaml` → [`crate::node::union_block_registries`]
///   (disjoint-range union, max-`next`; range collisions abort)
/// - `registry/nodes.toml` → [`crate::node::union_node_registries`]
///   (3-way by node id; same-id-two-machines collisions abort)
/// - `timings/**.json` → the installed typed timing-record merger (event
///   union; BUG-2559)
///
/// SAFETY: any conflict outside those paths, or any structured merge failure,
/// aborts the merge (`git merge --abort`) and returns Err — the caller parks
/// and surfaces; we never force-resolve unknown files.
// trace:BUG-714 | ai:claude
///
/// The merge passes the hypothesis evidence boundary of [`pull_rebase`],
/// with `ref_` resolved to one commit before anything reads it.
#[cfg(feature = "native")]
pub fn merge_union_auto(repo: &Path, ref_: &str, message: &str) -> Result<StorePullOutcome> {
    // trace:BUG-2162 | ai:claude
    evidence::with_sync_lock(repo, || {
        let target = resolve_commit(repo, ref_)?;
        let gate = evidence::preflight(repo, &target)?;
        let outcome = merge_union_onto(repo, &target, message)?;
        if let Some(gate) = gate {
            gate.finalize(repo)?;
        }
        Ok(outcome)
    })
}

/// Fast-forward the store to `ref_` behind the hypothesis evidence boundary,
/// the reconcile path's counterpart of [`merge_union_auto`]. A lock the
/// combined graph establishes lands as a descendant commit of `ref_`.
// trace:BUG-2162 | ai:claude
#[cfg(feature = "native")]
pub fn fast_forward_store(repo: &Path, ref_: &str) -> Result<()> {
    evidence::with_sync_lock(repo, || {
        let target = resolve_commit(repo, ref_)?;
        let gate = evidence::preflight(repo, &target)?;
        let result = git(repo, &["merge", "--ff-only", "--end-of-options", &target])?;
        anyhow::ensure!(
            result.success,
            "fast-forward to {target} failed: {}",
            result.stderr
        );
        gate.map_or(Ok(()), |gate| gate.finalize(repo))
    })
}

fn resolve_commit(repo: &Path, ref_: &str) -> Result<String> {
    reject_option_like("ref", ref_)?;
    let resolved = git(
        repo,
        &[
            "rev-parse",
            "--verify",
            "--quiet",
            &format!("{ref_}^{{commit}}"),
        ],
    )?;
    anyhow::ensure!(resolved.success, "cannot resolve {ref_} to a commit");
    Ok(resolved.stdout)
}

#[cfg(feature = "native")]
fn merge_union_onto(repo: &Path, ref_: &str, message: &str) -> Result<StorePullOutcome> {
    // trace:BUG-1622 | ai:claude
    let result = git(
        repo,
        &["merge", "--no-ff", "-m", message, "--end-of-options", ref_],
    )?;
    if result.success {
        return Ok(StorePullOutcome::Clean);
    }

    // The merge may have paused on conflicts. If we're not actually
    // mid-merge, this was some other failure — surface it.
    if !merge_in_progress(repo) {
        anyhow::bail!("git merge failed: {}", result.stderr);
    }

    let conflicted = unmerged_paths(repo)?;
    for path in &conflicted {
        if !is_spec_object_path(path)
            && !is_oplog_path(path)
            && !is_queue_registry_path(path)
            && !is_registry_blocks_path(path)
            && !is_registry_nodes_path(path)
            && !is_schedule_ledger_path(path)
            && !is_timing_record_path(path)
        {
            return Err(abort_failed_store_operation(repo, "merge", anyhow::anyhow!(
                "conflict in non-mergeable path `{path}` — cannot auto-union; resolve it manually in the store worktree"
            )));
        }
    }

    let mut notes: Vec<String> = Vec::new();
    for path in &conflicted {
        let resolved = if is_oplog_path(path) {
            resolve_oplog_conflict(repo, path)
        } else if is_queue_registry_path(path) {
            resolve_queue_conflict(repo, path)
        } else if is_registry_blocks_path(path) {
            resolve_blocks_conflict(repo, path)
        } else if is_registry_nodes_path(path) {
            resolve_nodes_conflict(repo, path)
        } else if is_schedule_ledger_path(path) {
            resolve_schedule_ledger_conflict(repo, path)
        } else if is_timing_record_path(path) {
            // BUG-2559: two hosts auto-bump the same merge and both publish
            // its timing record; the hub reconcile unions them exactly as
            // the pull-rebase leg does (BUG-2550).
            // trace:BUG-2559 | ai:claude
            resolve_timing_record_conflict(repo, path)
        } else {
            resolve_spec_conflict(repo, path, false)
        };
        match resolved {
            Ok(note) => {
                stage_resolved_paths(repo, &[path])
                    .with_context(|| format!("git add {path} after auto-union"))?;
                notes.push(note);
            }
            Err(e) => {
                return Err(abort_failed_store_operation(
                    repo,
                    "merge",
                    anyhow::anyhow!("structured union of `{path}` failed: {e}"),
                ));
            }
        }
    }

    // trace:BUG-2490 | ai:codex — resolved objects still require schema validation.
    if let Err(error) = validate_store_index(repo) {
        return Err(abort_failed_store_operation(repo, "merge", error));
    }
    let commit = git(repo, &["-c", "core.editor=true", "commit", "--no-edit"])?;
    if !commit.success {
        return Err(abort_failed_store_operation(
            repo,
            "merge",
            anyhow::anyhow!("committing the union merge failed: {}", commit.stderr),
        ));
    }
    Ok(StorePullOutcome::AutoMerged { notes })
}

/// Resolve a conflicted `registry/blocks.yaml` by unioning the two sides'
/// block allocations (disjoint ranges preserved, same-block `next` = max).
/// A range collision is a hard error — the caller aborts the merge.
// trace:BUG-714 | ai:claude
#[cfg(feature = "native")]
fn resolve_blocks_conflict(repo: &Path, path: &str) -> Result<String> {
    use crate::node::{union_block_registries, BlockRegistry};

    let parse = |label: &str, yaml: Option<String>| -> Result<BlockRegistry> {
        match yaml {
            Some(y) => {
                serde_yaml::from_str(&y).with_context(|| format!("parse {label} stage of {path}"))
            }
            None => Ok(BlockRegistry::default()),
        }
    };
    let ours = parse("ours", git_show_stage(repo, 2, path)?)?;
    let theirs = parse("theirs", git_show_stage(repo, 3, path)?)?;

    let merged = union_block_registries(&ours, &theirs).map_err(|e| anyhow::anyhow!(e))?;

    let yaml = serde_yaml::to_string(&merged)
        .with_context(|| format!("serialize unioned block registry for {path}"))?;
    let abs = repo.join(path);
    if let Some(parent) = abs.parent() {
        std::fs::create_dir_all(parent).ok();
    }
    crate::write_atomic(&abs, yaml.as_bytes()).with_context(|| format!("write merged {path}"))?;
    Ok(format!(
        "auto-unioned block registry: {} block(s), ranges disjoint",
        merged.blocks.len()
    ))
}

/// Resolve a conflicted `registry/nodes.toml` by 3-way union of the node
/// rosters (hub-only registrations survive; one-sided edits win; a same-id
/// two-machine collision is a hard error).
// trace:BUG-714 | ai:claude
#[cfg(feature = "native")]
fn resolve_nodes_conflict(repo: &Path, path: &str) -> Result<String> {
    use crate::node::{union_node_registries, NodeRegistry};

    let parse = |label: &str, text: Option<String>| -> Result<NodeRegistry> {
        match text {
            Some(t) => toml::from_str(&t).with_context(|| format!("parse {label} stage of {path}")),
            None => Ok(NodeRegistry::default()),
        }
    };
    let base = parse("base", git_show_stage(repo, 1, path)?)?;
    let ours = parse("ours", git_show_stage(repo, 2, path)?)?;
    let theirs = parse("theirs", git_show_stage(repo, 3, path)?)?;

    let merged = union_node_registries(&base, &ours, &theirs).map_err(|e| anyhow::anyhow!(e))?;

    let toml_text = toml::to_string_pretty(&merged)
        .with_context(|| format!("serialize unioned node roster for {path}"))?;
    let abs = repo.join(path);
    if let Some(parent) = abs.parent() {
        std::fs::create_dir_all(parent).ok();
    }
    crate::write_atomic(&abs, toml_text.as_bytes())
        .with_context(|| format!("write merged {path}"))?;
    Ok(format!(
        "auto-unioned node roster: {} node(s)",
        merged.nodes.len()
    ))
}

/// Resolve a conflicted `schedule/<job>.yaml` (STORY-1226 per-job run
/// ledger) **last-writer-wins**: the side whose latest timestamp
/// (`last_run` / `due_since` / episode `fired_at` / `cleared_at`) is newer is
/// taken whole; a tie keeps ours. A ledger is a run record, not a union — two
/// clones that both ran the job simply agree the later run is the truth.
// trace:STORY-1226 | ai:claude
#[cfg(feature = "native")]
fn resolve_schedule_ledger_conflict(repo: &Path, path: &str) -> Result<String> {
    let ours = git_show_stage(repo, 2, path)?;
    let theirs = git_show_stage(repo, 3, path)?;
    let (winner, text) = merge_schedule_ledgers(ours.as_deref(), theirs.as_deref());
    let abs = repo.join(path);
    if let Some(parent) = abs.parent() {
        std::fs::create_dir_all(parent).ok();
    }
    crate::write_atomic(&abs, text.as_bytes()).with_context(|| format!("write merged {path}"))?;
    Ok(format!(
        "schedule ledger `{path}`: kept {winner} (last writer wins)"
    ))
}

/// The pure half of the schedule-ledger resolver: given both sides' YAML,
/// return (`"ours"` | `"theirs"`, winning text). Missing side → the other
/// wins; unparseable timestamps sort as "never"; tie → ours.
// trace:STORY-1226 | ai:claude
pub fn pick_last_writer(ours: Option<&str>, theirs: Option<&str>) -> (&'static str, String) {
    fn latest_stamp(yaml: &str) -> Option<chrono::DateTime<chrono::Utc>> {
        let v: serde_yaml::Value = serde_yaml::from_str(yaml).ok()?;
        let mut best: Option<chrono::DateTime<chrono::Utc>> = None;
        let mut consider = |node: Option<&serde_yaml::Value>| {
            if let Some(serde_yaml::Value::String(s)) = node {
                if let Ok(t) = chrono::DateTime::parse_from_rfc3339(s) {
                    let t = t.with_timezone(&chrono::Utc);
                    if best.is_none_or(|b| t > b) {
                        best = Some(t);
                    }
                }
            }
        };
        consider(v.get("last_run"));
        consider(v.get("due_since"));
        consider(v.get("cold_boot_at"));
        if let Some(ep) = v.get("episode") {
            consider(ep.get("first_true"));
            consider(ep.get("fired_at"));
            consider(ep.get("cleared_at"));
        }
        best
    }
    match (ours, theirs) {
        (None, None) => ("ours", String::new()),
        (Some(o), None) => ("ours", o.to_string()),
        (None, Some(t)) => ("theirs", t.to_string()),
        (Some(o), Some(t)) => {
            let so = latest_stamp(o);
            let st = latest_stamp(t);
            if st > so {
                ("theirs", t.to_string())
            } else {
                ("ours", o.to_string())
            }
        }
    }
}

/// Cap on a schedule ledger's `failure_trips`; the CLI's writer shares it.
// trace:TASK-4259 | ai:claude
pub const SCHEDULE_MAX_FAILURE_TRIPS: usize = 20;

/// [`pick_last_writer`] that keeps the loser's failure records: the union of
/// both `failure_trips` and its due failure (with its own `due_since`) unless
/// the winner ran since; a loser done after the winner became due clears it.
// trace:TASK-4259 | ai:claude
pub fn merge_schedule_ledgers(ours: Option<&str>, theirs: Option<&str>) -> (&'static str, String) {
    use serde_yaml::Value;
    let (winner, text) = pick_last_writer(ours, theirs);
    let loser = if winner == "ours" { theirs } else { ours };
    let parse = |s: Option<&str>| s.and_then(|s| serde_yaml::from_str::<Value>(s).ok());
    let (Some(mut w), Some(l)) = (parse(Some(&text)), parse(loser)) else {
        return (winner, text);
    };
    if !w.is_mapping() || !l.is_mapping() {
        return (winner, text);
    }
    let field = |v: &Value, k: &str| v.get(k).filter(|x| !x.is_null()).cloned();
    let at = |v: &Value, k: &str| {
        let s = field(v, k)?;
        let t = chrono::DateTime::parse_from_rfc3339(s.as_str()?).ok()?;
        Some(t.with_timezone(&chrono::Utc))
    };
    // Set `keys` on `w` from `from`, removing those `from` lacks.
    let take = |w: &mut Value, from: &Value, keys: &[&str]| {
        let m = w.as_mapping_mut().expect("checked mapping");
        for k in keys {
            match field(from, k) {
                Some(v) => m.insert(Value::from(*k), v),
                None => m.remove(*k),
            };
        }
    };
    let original = w.clone();
    const DUE: [&str; 3] = ["due_since", "due_reason", "due_failure"];
    // Union by trip_id (the winner's entry stays), oldest first, newest kept.
    let trips_of = |v: &Value| field(v, "failure_trips").and_then(|s| s.as_sequence().cloned());
    let mut trips = trips_of(&w).unwrap_or_default();
    for t in trips_of(&l).unwrap_or_default() {
        let id = field(&t, "trip_id");
        let dup = |x: &Value| x == &t || (id.is_some() && field(x, "trip_id") == id);
        if !trips.iter().any(dup) {
            trips.push(t);
        }
    }
    if !trips.is_empty() {
        trips.sort_by_key(|t| at(t, "at"));
        trips.drain(..trips.len().saturating_sub(SCHEDULE_MAX_FAILURE_TRIPS));
        w["failure_trips"] = Value::Sequence(trips);
    }
    let loser_done =
        field(&l, "result") == Some(Value::from("done")) && field(&l, "due_since").is_none();
    if let (Some(due), Some(ran), true) = (at(&w, "due_since"), at(&l, "last_run"), loser_done) {
        if ran >= due {
            take(&mut w, &Value::Null, &DUE);
            take(&mut w, &l, &["last_run", "last_by", "result"]);
        }
    }
    let loser_due = field(&l, "due_failure").and(at(&l, "due_since"));
    if let (None, Some(since)) = (field(&w, "due_failure"), loser_due) {
        if at(&w, "last_run").is_none_or(|ran| ran < since) {
            take(&mut w, &l, &DUE);
        }
    }
    if w == original {
        return (winner, text);
    }
    let merged = serde_yaml::to_string(&w).unwrap_or(text);
    (winner, merged)
}

/// Pull (merge) from remote.
///
/// **Prefer `pull_rebase` for the orphan-store flow.** Bare `git pull`
/// fails on divergent branches when the user has neither
/// `pull.rebase` nor `pull.ff` set in their git config (modern git
/// requires explicit reconciliation). `pull_rebase` is deterministic
/// regardless of config and matches the linear-history model the
/// aida-store branch is designed for. Kept for callers that
/// specifically want merge semantics.
/// trace:BUG-1-051 | ai:claude
#[deprecated(
    note = "use pull_rebase — bare `git pull` fails on divergent branches without pull.rebase config"
)]
pub fn pull(repo: &Path, remote: &str, branch: &str) -> Result<()> {
    // `--end-of-options` only ends `git pull`'s own option parsing: pull
    // hands the remote and branch to `git fetch` without the marker, so a
    // dash-led value such as `--upload-pack=<cmd>` would still be read as a
    // fetch option. Refuse it before git runs; the marker stays for pull's
    // own parser. trace:BUG-1622 trace:BUG-1624 | ai:claude
    reject_option_like("remote", remote)?;
    reject_option_like("branch", branch)?;
    // A bare pull would bypass the hypothesis evidence boundary.
    // trace:BUG-2162 | ai:claude
    anyhow::ensure!(
        !is_store_tree(repo),
        "refusing a bare git pull of the AIDA store {}; use pull_rebase, which checks hypothesis evidence",
        repo.display()
    );
    let result = remote_git(repo, remote, &["pull", "--end-of-options", remote, branch])?;
    if !result.success {
        anyhow::bail!("git pull failed: {}", result.stderr);
    }
    Ok(())
}

/// Get the current HEAD commit SHA (full 40-char form).
///
/// Uses the full SHA, not `--short`: this value is the cache-staleness key
/// (compared against the cache's recorded source HEAD). The abbreviated length
/// git picks for `--short` grows with the repo's object count, so a short SHA
/// can change length over a store's lifetime and read as falsely-stale, and two
/// short prefixes can (rarely) collide and read as falsely-fresh. The full SHA
/// is stable and collision-free. trace:TASK-712
pub fn head_sha(repo: &Path) -> Result<String> {
    let result = git(repo, &["rev-parse", "HEAD"])?;
    if !result.success {
        anyhow::bail!("git rev-parse HEAD failed: {}", result.stderr);
    }
    Ok(result.stdout)
}

/// First parent of commit `sha`, or `None` when `sha` is a root commit, is
/// empty, or cannot be resolved. The cache write paths use it to confirm the
/// post-write HEAD is exactly one commit on top of the pre-write HEAD (their
/// own commit) before stamping the cache fresh.
// trace:BUG-1951 | ai:claude
pub fn first_parent_sha(repo: &Path, sha: &str) -> Option<String> {
    if sha.is_empty() {
        return None;
    }
    let rev = format!("{sha}^1");
    let result = git(repo, &["rev-parse", "--verify", "--quiet", &rev]).ok()?;
    (result.success && !result.stdout.is_empty()).then_some(result.stdout)
}

// Use raw NUL-delimited paths. Git quotes unusual names in line-oriented
// output, and the normal git helper trims whitespace and decodes lossily.
// trace:BUG-3085 | ai:codex
fn rollback_paths(repo: &Path, args: &[&str]) -> Result<Vec<Vec<u8>>> {
    let out = host_git_command(repo).args(args).output()?;
    anyhow::ensure!(
        out.status.success(),
        "git {} failed before rollback: {}",
        args[0],
        String::from_utf8_lossy(&out.stderr)
    );
    Ok(out
        .stdout
        .split(|b| *b == 0)
        .filter(|p| !p.is_empty())
        .map(Vec::from)
        .collect())
}

fn check_rollback_edits(repo: &Path, sha: &str, parent: Option<&str>) -> Result<()> {
    let status = rollback_paths(
        repo,
        &[
            "status",
            "--porcelain=v1",
            "-z",
            "--no-renames",
            "--untracked-files=no",
        ],
    )?;
    let mut dirty = status
        .iter()
        .map(|entry| entry.get(3..).context("invalid git status before rollback"))
        .collect::<Result<Vec<_>>>()?;
    if let Some(parent) = parent {
        let changed = rollback_paths(
            repo,
            &[
                "diff",
                "--name-only",
                "-z",
                "--no-renames",
                "--no-ext-diff",
                parent,
                sha,
                "--",
            ],
        )?;
        let changed: std::collections::HashSet<_> = changed.iter().map(Vec::as_slice).collect();
        dirty.retain(|path| changed.contains(path));
    }
    if !dirty.is_empty() {
        let files = dirty
            .iter()
            .map(porcelain_quote)
            .collect::<Vec<_>>()
            .join(", ");
        let short = &sha[..sha.len().min(10)];
        let root = crate::work_binding::shell_quote(&repo.to_string_lossy());
        return Err(DirtyStoreRefusal(format!(
            "rollback failed without conflict: the edits to {files} and local commit {short} are both still there. Run `git -C {root} status`"
        )).into());
    }
    Ok(())
}

/// Roll back a store writer's local commit `expected_sha` after its push was
/// rejected, under the store write lock.
///
/// If `HEAD` still matches, refuse overlapping edits and reset `--keep` to the parent.
/// If another local writer committed on top of `expected_sha` while this caller
/// was pushing unlocked (`HEAD != expected_sha`), drops `expected_sha` via
/// `git rebase --onto <expected_sha>~1 <expected_sha>` so the peer's commit is
/// preserved. Pending tracked edits refuse the rebase. If that
/// rebase conflicts, aborts it and leaves `HEAD` untouched (`Ok(false)`).
/// Non-conflict reset or rebase errors surface as `Err`.
// trace:TASK-1930 | ai:agy
// trace:TASK-1981 | ai:agy
pub fn rollback_commit_if_head_matches(repo: &Path, expected_sha: &str) -> Result<bool> {
    if expected_sha.is_empty() {
        return Ok(false);
    }
    crate::db::with_store_write_lock(repo, || {
        let current = head_sha(repo)?;
        let parent = format!("{expected_sha}~1");
        if current == expected_sha {
            check_rollback_edits(repo, expected_sha, Some(&parent))?;
            let out = git(repo, &["reset", "--keep", &parent])?;
            if !out.success {
                anyhow::bail!(
                    "git reset --keep {parent} failed while rolling back {expected_sha}: {}",
                    out.stderr
                );
            }
            return Ok(true);
        }
        if is_ancestor(repo, expected_sha, &current).unwrap_or(false) {
            check_rollback_edits(repo, expected_sha, None)?;
            let rebased = git(repo, &["rebase", "--onto", &parent, expected_sha])?;
            if rebased.success {
                // Preserve the existing bool contract: true means HEAD matched.
                // trace:TASK-1981 | ai:codex
                return Ok(false);
            }
            if rebase_in_progress(repo) {
                // Rebase state also survives signing and other replay failures.
                // Only unmerged index entries establish a merge conflict.
                // trace:TASK-1981 | ai:codex
                let conflicts = git(repo, &["ls-files", "--unmerged"]).with_context(|| {
                    format!(
                        "checking conflicts after failed rollback: {}",
                        rebased.stderr
                    )
                })?;
                let aborted = git(repo, &["rebase", "--abort"])
                    .with_context(|| format!("aborting failed rollback: {}", rebased.stderr))?;
                if !aborted.success {
                    anyhow::bail!(
                        "rollback rebase failed: {}; abort also failed: {}",
                        rebased.stderr,
                        aborted.stderr
                    );
                }
                if !conflicts.success {
                    anyhow::bail!(
                        "rollback rebase failed: {}; conflict check failed: {}",
                        rebased.stderr,
                        conflicts.stderr
                    );
                }
                if !conflicts.stdout.is_empty() {
                    return Ok(false);
                }
            }
            anyhow::bail!(
                "git rebase --onto {parent} {expected_sha} failed without conflict while rolling back {expected_sha}: {}",
                rebased.stderr
            );
        }
        Ok(false)
    })
}

/// The kind of change a diff reports for a single object file. Renames are
/// decomposed into Deleted+Added (we pass `--no-renames`), which is exactly the
/// cache mutation we want: drop the old spec_id's row, add the new one.
// trace:BUG-636 | ai:claude
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ObjectChange {
    Added,
    Modified,
    Deleted,
}

/// Whether `ancestor` is reachable from (an ancestor commit of) `descendant`.
///
/// Used by the incremental cache update to decide whether the recorded cache
/// HEAD is on the linear/merge history leading to the new HEAD (a normal
/// fast-forward / merge advance — incremental is safe) versus a force-push /
/// rebase of the orphan branch that rewrote history (the recorded HEAD is no
/// longer reachable — the `from..to` diff would be meaningless, so the caller
/// must full-rebuild). A commit is its own ancestor, so identical SHAs return
/// true. Empty SHAs (no recorded HEAD / non-git fixture) return false → the
/// caller falls back to a full rebuild. A bad object or any git error maps to
/// false for the same fail-safe reason.
// trace:BUG-636 | ai:claude
pub fn is_ancestor(repo: &Path, ancestor: &str, descendant: &str) -> Result<bool> {
    is_ancestor_with_timeout(repo, ancestor, descendant, std::time::Duration::ZERO)
}

// Test seam: models a parent descheduled between spawning the check and
// polling it, the BUG-2127 race.
#[cfg(test)]
thread_local! {
    pub(crate) static ANCESTOR_CHECK_SPAWN_DELAY: std::cell::Cell<std::time::Duration> =
        const { std::cell::Cell::new(std::time::Duration::ZERO) };
}

/// Like `is_ancestor`, but aborts if the operation takes longer than `timeout`.
/// A zero timeout means wait indefinitely.
pub fn is_ancestor_with_timeout(
    repo: &Path,
    ancestor: &str,
    descendant: &str,
    timeout: std::time::Duration,
) -> Result<bool> {
    if ancestor.is_empty() || descendant.is_empty() {
        return Ok(false);
    }
    let args = &[
        "merge-base",
        "--is-ancestor",
        "--end-of-options",
        ancestor,
        descendant,
    ];
    if timeout.is_zero() {
        let result = git(repo, args)?;
        return Ok(result.success);
    }

    let start = std::time::Instant::now(); // trace:BUG-2601 | ai:codex
    let mut child = host_git_command(repo) // trace:BUG-1929 | ai:claude
        .env("AIDA_STORE_WRITE_GUARD", env!("CARGO_PKG_VERSION"))
        .args(args)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .with_context(|| format!("Failed to run: git {}", args.join(" ")))?;
    #[cfg(test)]
    std::thread::sleep(ANCESTOR_CHECK_SPAWN_DELAY.with(std::cell::Cell::get));

    // The deadline is checked before each poll, so a budget the spawn alone
    // used up is a timeout. Polling first let a parent descheduled on a
    // loaded host find a finished child and report a 1 ns budget as met.
    // trace:BUG-2127 | ai:claude
    loop {
        if start.elapsed() >= timeout {
            let _ = child.kill();
            let _ = child.wait();
            return Err(anyhow::anyhow!("git merge-base --is-ancestor timed out"));
        }
        if let Some(status) = child.try_wait()? {
            return Ok(status.success());
        }
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
}

/// Cache ancestry is an optimization: bound the history walk by time rather
/// than commit count, so an idle cache can still refresh incrementally.
/// Missing objects, rewritten history and exhausted budgets decline to rebuild.
// trace:BUG-2599 BUG-2601 | ai:codex
pub(crate) fn is_recent_cache_ancestor(
    repo: &Path,
    ancestor: &str,
    descendant: &str,
    timeout: std::time::Duration,
) -> Result<bool> {
    // The generic helper treats zero as unlimited; cache callers must not.
    if timeout.is_zero() {
        return Ok(false);
    }
    Ok(is_ancestor_with_timeout(repo, ancestor, descendant, timeout).unwrap_or(false))
}

/// The root commits (commits with no parent) reachable from `rev`, sorted.
///
/// A store can carry more than one root after syncs join unrelated
/// histories, so identity is the whole sorted set, not a single SHA.
// trace:TASK-1507 | ai:claude
pub fn root_commits(repo: &Path, rev: &str) -> Result<Vec<String>> {
    let result = git(repo, &["rev-list", "--max-parents=0", rev])?;
    if !result.success {
        anyhow::bail!("git rev-list --max-parents=0 failed: {}", result.stderr);
    }
    let mut roots: Vec<String> = result
        .stdout
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .map(String::from)
        .collect();
    roots.sort();
    Ok(roots)
}

/// Number of commits in a revision range such as `A..B`.
// trace:TASK-1507 | ai:claude
pub fn rev_list_count(repo: &Path, range: &str) -> Result<usize> {
    let result = git(repo, &["rev-list", "--count", range])?;
    if !result.success {
        anyhow::bail!("git rev-list --count {range} failed: {}", result.stderr);
    }
    result
        .stdout
        .trim()
        .parse::<usize>()
        .with_context(|| format!("unexpected rev-list --count output: {}", result.stdout))
}

/// List the spec-object YAML files that changed between `from` and `to`,
/// restricted to the `objects/` tree, as `(change, repo-relative path)` pairs.
///
/// Uses `git diff --no-renames --name-status from to -- objects` so a rename is
/// reported as a Deleted+Added pair (the right cache mutation, since the spec_id
/// — and thus the cache row identity — lives in the filename). Status letters:
/// `A`→Added, `M`/`T`→Modified, `D`→Deleted; `C` (copy, only with `--find-copies`
/// which we do not pass) is treated as Added if it ever appears. Only paths under
/// an `objects/` directory ending in `.yaml` are returned — `metadata.yaml` and
/// `oplog.yaml` (store root) are correctly excluded.
// trace:BUG-636 | ai:claude
pub fn changed_object_files(
    repo: &Path,
    from: &str,
    to: &str,
) -> Result<Vec<(ObjectChange, PathBuf)>> {
    let result = git(
        repo,
        &[
            "diff",
            "--no-renames",
            "--name-status",
            // trace:BUG-1622 | ai:claude
            "--end-of-options",
            from,
            to,
            "--",
            "objects",
        ],
    )?;
    if !result.success {
        anyhow::bail!(
            "git diff --name-status {}..{} failed: {}",
            from,
            to,
            result.stderr
        );
    }
    let mut changes = Vec::new();
    for line in result.stdout.lines() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        // Format: "<STATUS>\t<path>" (single-letter status with --no-renames).
        let mut parts = line.splitn(2, '\t');
        let status = parts.next().unwrap_or("").trim();
        let path = match parts.next() {
            Some(p) => p.trim(),
            None => continue,
        };
        if !is_spec_object_path(path) {
            continue;
        }
        let kind = match status.chars().next() {
            Some('A') | Some('C') => ObjectChange::Added,
            Some('M') | Some('T') => ObjectChange::Modified,
            Some('D') => ObjectChange::Deleted,
            // Unknown/unexpected (e.g. 'U' unmerged): caller treats an Err as a
            // full-rebuild fallback, but here we just skip the line rather than
            // mis-classify. An unexpected status is rare on the store branch.
            _ => continue,
        };
        changes.push((kind, PathBuf::from(path)));
    }
    Ok(changes)
}

/// The branch `HEAD` is attached to, for a writer that will publish to it.
/// Unlike [`current_branch`], which prints the literal `HEAD` on a detached
/// checkout (a store left mid-rebase), this fails closed: publishing to that
/// name would create a bogus `refs/heads/HEAD` on the shared remote. An unborn
/// but attached branch (a fresh store before its first commit) is accepted.
// trace:TASK-1981 | ai:claude
pub fn attached_branch(repo: &Path) -> Result<String> {
    let result = git(repo, &["symbolic-ref", "--quiet", "--short", "HEAD"])?;
    if !result.success || result.stdout.is_empty() {
        anyhow::bail!(
            "refusing to publish {}: HEAD is detached (is a rebase in progress?); \
             check out the store branch and retry",
            repo.display()
        );
    }
    Ok(result.stdout)
}

/// Get the current branch name.
pub fn current_branch(repo: &Path) -> Result<String> {
    let result = git(repo, &["rev-parse", "--abbrev-ref", "HEAD"])?;
    if !result.success {
        anyhow::bail!("git branch detection failed: {}", result.stderr);
    }
    Ok(result.stdout)
}

/// Check if the working tree has uncommitted changes.
pub fn has_changes(repo: &Path) -> Result<bool> {
    // BUG-1929 E1: never recurse into a (planted) submodule.
    // trace:BUG-1929 | ai:claude
    let result = git(repo, &["status", "--porcelain", "--ignore-submodules=all"])?;
    Ok(!result.stdout.is_empty())
}

/// [`has_changes`] for a store writer deciding whether to stage, commit or
/// publish: a `git status` that fails (unreadable index, corrupt repository)
/// is an error carrying git's stderr, never "clean". [`has_changes`] keeps
/// its tolerant contract for its other callers.
// trace:TASK-1717 | ai:claude
pub fn has_changes_checked(repo: &Path) -> Result<bool> {
    // BUG-1929 E1: the status never recurses into a submodule (hardened in
    // `git`), and a store holding an embedded repository is an error before
    // any answer. `--ignore-submodules=all` hides a staged gitlink, so the
    // refusal checks the index and tree itself. Status goes first so an
    // unreadable store still reports as a status failure.
    // trace:BUG-1929 | ai:claude
    let result = git_with_env(
        repo,
        &["status", "--porcelain", "--ignore-submodules=all"],
        &[("GIT_OPTIONAL_LOCKS", "0")],
    )?;
    anyhow::ensure!(
        result.success,
        "git status failed in {}: {}",
        repo.display(),
        result.stderr.trim()
    );
    refuse_embedded_repos(repo)?;
    Ok(!result.stdout.is_empty())
}

// ---------------------------------------------------------------------------
// Index-lock precheck + autostash recovery (BUG-691)
// ---------------------------------------------------------------------------
//
// `aida pull`'s code leg shells out to `git pull --ff-only`. When the user has
// git's built-in autostash enabled (the project recommends the global
// `rebase.autoStash=true` / `merge.autoStash=true`), a fast-forward over a
// dirty tree makes git create an autostash, do the update, then re-apply the
// stash. If another git process holds `.git/index.lock` at the moment git
// tries the reset/checkout, git dies with "could not reset --hard" AFTER it
// created the autostash and BEFORE it re-applied it — silently stranding the
// user's uncommitted work in the stash list. These helpers let the pull path
// (1) refuse before anything is stashed when the index is already locked, and
// (2) restore a stranded autostash after a failed code leg.
// trace:BUG-691 | ai:claude

/// Whether `.git/index.lock` currently exists for `repo`.
///
/// Resolved via `git rev-parse --git-path index.lock` so it points at the
/// correct per-worktree git dir (a linked worktree's index.lock lives under
/// `.git/worktrees/<name>/`, not the top-level `.git/`). Any git error is
/// treated as "not locked" — the precheck is an optimization, never a hard
/// gate on its own; `git pull` itself remains the source of truth.
// trace:BUG-691 | ai:claude
pub fn index_lock_present(repo: &Path) -> bool {
    index_lock_path(repo).is_some_and(|path| path.exists())
}

/// Resolve the actual per-worktree index lock path for `repo`.
///
/// A linked worktree's lock is not `<worktree>/.git/index.lock`; git stores it
/// under the common dir (`.git/worktrees/<name>/index.lock`). Resolving through
/// git keeps cleanup aimed at the same file git itself will try to create.
// trace:BUG-1164 | ai:codex
pub fn index_lock_path(repo: &Path) -> Option<PathBuf> {
    let result = match git(repo, &["rev-parse", "--git-path", "index.lock"]) {
        Ok(r) if r.success => r,
        _ => return None,
    };
    let rel = result.stdout.trim();
    if rel.is_empty() {
        return None;
    }
    let path = Path::new(rel);
    Some(if path.is_absolute() {
        path.to_path_buf()
    } else {
        repo.join(path)
    })
}

/// Wait briefly for a transiently-held `.git/index.lock` to clear.
///
/// Polls `index_lock_present` up to `attempts` times, sleeping `interval_ms`
/// between checks. Returns `true` as soon as the lock is absent (or was never
/// present), `false` if it is still held after all attempts — in which case the
/// caller should refuse the operation BEFORE anything gets stashed, so no work
/// can be stranded. The total wait is deliberately short (sub-second by
/// default) so a genuinely stuck lock surfaces quickly rather than hanging.
// trace:BUG-691 | ai:claude
pub fn wait_for_index_lock_clear(repo: &Path, attempts: u32, interval_ms: u64) -> bool {
    let attempts = attempts.max(1);
    for i in 0..attempts {
        if !index_lock_present(repo) {
            return true;
        }
        if i + 1 < attempts {
            std::thread::sleep(std::time::Duration::from_millis(interval_ms));
        }
    }
    !index_lock_present(repo)
}

/// Wait for a transient git index lock, then clear it if no live git process
/// appears to own this store worktree.
///
/// Git's index lock file does not carry an owner PID, so this is intentionally
/// conservative: we give active writers a short grace period, then probe the
/// process table for live `git` commands whose cwd or argv points at `repo` or
/// the resolved lock path. Only when no owner is visible do we remove the lock.
// trace:BUG-1164 | ai:codex
pub fn ensure_index_lock_clear_for_write(
    repo: &Path,
    attempts: u32,
    interval_ms: u64,
) -> Result<bool> {
    let Some(lock_path) = index_lock_path(repo) else {
        return Ok(true);
    };
    let attempts = attempts.max(1);
    for i in 0..attempts {
        if !lock_path.exists() {
            return Ok(true);
        }
        if i + 1 < attempts {
            std::thread::sleep(Duration::from_millis(interval_ms));
        }
    }
    if !lock_path.exists() {
        return Ok(true);
    }
    if git_process_likely_owns_index_lock(repo, &lock_path) {
        return Ok(false);
    }
    let mtime = std::fs::metadata(&lock_path)
        .and_then(|m| m.modified())
        .ok();
    match std::fs::remove_file(&lock_path) {
        Ok(()) => {
            // Say what was removed, so a recovered write is never silent.
            // trace:BUG-HOME-041 | ai:claude
            let warning = stale_index_lock_warning(mtime);
            eprintln!("aida: {warning}");
            #[cfg(test)]
            LAST_INDEX_LOCK_WARNING.with(|last| *last.borrow_mut() = Some(warning));
            Ok(true)
        }
        Err(e) if !lock_path.exists() => Ok(true),
        Err(e) => Err(e).with_context(|| {
            format!(
                "remove stale git index lock {} for {}",
                lock_path.display(),
                repo.display()
            )
        }),
    }
}

/// The notice printed when a stale store `index.lock` is removed.
// trace:BUG-HOME-041 | ai:claude
fn stale_index_lock_warning(mtime: Option<std::time::SystemTime>) -> String {
    let from = mtime
        .map(|t| {
            chrono::DateTime::<chrono::Utc>::from(t)
                .to_rfc3339_opts(chrono::SecondsFormat::Secs, true)
        })
        .unwrap_or_else(|| "an unknown time".to_string());
    format!("removed stale store index.lock from {from}")
}

#[cfg(test)]
thread_local! {
    static LAST_INDEX_LOCK_WARNING: std::cell::RefCell<Option<String>> =
        const { std::cell::RefCell::new(None) };
}

#[cfg(feature = "native")]
fn git_process_likely_owns_index_lock(repo: &Path, lock_path: &Path) -> bool {
    use sysinfo::{ProcessRefreshKind, RefreshKind, System};

    let repo = repo.canonicalize().unwrap_or_else(|_| repo.to_path_buf());
    let lock_path = lock_path
        .canonicalize()
        .unwrap_or_else(|_| lock_path.to_path_buf());
    let repo_s = repo.to_string_lossy();
    let lock_s = lock_path.to_string_lossy();
    let Some(store_name) = repo.file_name().and_then(|s| s.to_str()) else {
        return false;
    };

    let sys = System::new_with_specifics(
        RefreshKind::new().with_processes(
            ProcessRefreshKind::new()
                .with_cwd(sysinfo::UpdateKind::Always)
                .with_cmd(sysinfo::UpdateKind::Always),
        ),
    );
    for proc in sys.processes().values() {
        if proc.thread_kind().is_some() {
            continue;
        }
        let name = proc.name().to_ascii_lowercase();
        let cmd = proc.cmd().join(" ");
        if !name.contains("git") && !cmd.contains("git") {
            continue;
        }
        if proc.cwd().is_some_and(|cwd| {
            let cwd = cwd.canonicalize().unwrap_or_else(|_| cwd.to_path_buf());
            cwd == repo || cwd.starts_with(&repo)
        }) {
            return true;
        }
        if cmd.contains(repo_s.as_ref())
            || cmd.contains(lock_s.as_ref())
            || cmd.contains(store_name)
        {
            return true;
        }
    }
    false
}

#[cfg(not(feature = "native"))]
fn git_process_likely_owns_index_lock(_repo: &Path, _lock_path: &Path) -> bool {
    true
}

/// The commit SHA at the top of the stash stack (`refs/stash`), if any.
///
/// `None` when there is no stash. Used to snapshot the stash state immediately
/// before a pull so a stranded autostash can be detected afterwards by the top
/// of the stack having moved.
// trace:BUG-691 | ai:claude
pub fn stash_top_sha(repo: &Path) -> Option<String> {
    let result = git(repo, &["rev-parse", "-q", "--verify", "refs/stash"]).ok()?;
    if result.success && !result.stdout.trim().is_empty() {
        Some(result.stdout.trim().to_string())
    } else {
        None
    }
}

/// Outcome of attempting to restore an autostash stranded by a failed pull.
// trace:BUG-691 | ai:claude
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AutostashRestore {
    /// No stranded autostash was found — nothing to do.
    Nothing,
    /// A stranded autostash was found and successfully re-applied to the
    /// working tree; carries the stash commit SHA that was restored.
    Restored(String),
    /// A stranded autostash was found but could NOT be restored automatically
    /// (e.g. the index lock is still held, or applying it conflicts). Carries
    /// the stash commit SHA so the caller can name it in the error and point
    /// the user at the manual recovery step.
    Stranded { sha: String, reason: String },
}

/// Detect and restore an autostash that a failed `git pull` (or merge) left
/// behind, so the working tree is returned to its pre-pull state instead of
/// having the user's uncommitted work silently parked in the stash list.
///
/// `pre_stash_top` is the `stash_top_sha` value captured immediately BEFORE the
/// pull ran. A restore is attempted only when git's autostash mechanism left a
/// leftover:
///  - a `MERGE_AUTOSTASH` ref (git's in-progress merge-autostash holding pen), or
///  - a NEW entry on top of `refs/stash` whose subject mentions "autostash"
///    (the conflict/failed-apply path pushes the autostash onto the stack).
///
/// Restoring pops/applies that entry back onto the working tree. This is
/// deliberately conservative: it never touches a pre-existing stash, and if the
/// re-apply fails it leaves the stash in place and reports `Stranded` rather
/// than risk losing the work. Best-effort — any git error maps to `Nothing`
/// (the pull's own error is what the caller surfaces).
// trace:BUG-691 | ai:claude
pub fn restore_stranded_autostash(repo: &Path, pre_stash_top: Option<&str>) -> AutostashRestore {
    // external-prose-classifier: git_ops::restore_stranded_autostash
    // (1) merge-in-progress autostash holding pen. Git records the autostash
    // here while a merge is underway and normally consumes it on finish; a hard
    // die (e.g. index.lock during the reset) can leave it behind.
    if let Ok(r) = git(repo, &["rev-parse", "-q", "--verify", "MERGE_AUTOSTASH"]) {
        if r.success && !r.stdout.trim().is_empty() {
            let sha = r.stdout.trim().to_string();
            let applied = git(repo, &["stash", "apply", "--index", &sha])
                .map(|a| a.success)
                .unwrap_or(false)
                || git(repo, &["stash", "apply", &sha])
                    .map(|a| a.success)
                    .unwrap_or(false);
            if applied {
                // Drop the holding-pen ref now that its contents are back in
                // the working tree, so the next merge starts clean.
                let _ = git(repo, &["update-ref", "-d", "MERGE_AUTOSTASH"]);
                return AutostashRestore::Restored(sha);
            }
            return AutostashRestore::Stranded {
                sha,
                reason: "could not re-apply MERGE_AUTOSTASH (index may still be locked, \
                         or re-applying conflicts)"
                    .to_string(),
            };
        }
    }

    // (2) a new entry pushed onto refs/stash by the autostash machinery.
    let top = match stash_top_sha(repo) {
        Some(t) => t,
        None => return AutostashRestore::Nothing,
    };
    if Some(top.as_str()) == pre_stash_top {
        // The stack top is unchanged from before the pull — nothing new was
        // stranded; do not touch the user's pre-existing stash.
        return AutostashRestore::Nothing;
    }
    // A new top appeared. Only treat it as ours if it looks like an autostash,
    // so a concurrent manual `git stash` is never silently popped.
    let subject = git(repo, &["log", "-1", "--format=%s", &top])
        .map(|r| r.stdout)
        .unwrap_or_default();
    if !subject.to_lowercase().contains("autostash") {
        return AutostashRestore::Nothing;
    }
    // Pop the top (our autostash). On success the work is back in the tree and
    // the entry is dropped; on failure leave it in place and report Stranded.
    match git(repo, &["stash", "pop"]) {
        Ok(r) if r.success => AutostashRestore::Restored(top),
        _ => AutostashRestore::Stranded {
            sha: top,
            reason: "could not pop the autostash (index may still be locked, \
                     or applying it conflicts)"
                .to_string(),
        },
    }
}

// ---------------------------------------------------------------------------
// Orphan Branch + Worktree
// ---------------------------------------------------------------------------

// trace:BUG-2749 | ai:codex
fn retire_missing_registration(repo: &Path, path: &Path) -> Result<()> {
    use crate::worktree_registration::{inspect_missing_registration, RegistrationClearOutcome};
    let path = repo.canonicalize()?.join(path);
    let outcome = inspect_missing_registration(repo, &path, None, false, false, || {}, || {});
    anyhow::ensure!(
        outcome != RegistrationClearOutcome::Declined,
        "retained worktree registration for {}: restore the checkout and inspect its index before retrying",
        path.display()
    );
    Ok(())
}

/// Create an orphan branch and worktree for the AIDA store.
///
/// This is the recommended approach for single-repo projects:
/// - Creates an orphan branch (no shared history with main)
/// - Checks it out as a worktree at the given path
/// - The worktree directory should be added to .gitignore
///
/// Returns the worktree path on success.
pub fn create_store_worktree(
    repo_root: &Path,
    worktree_dir: &str,
    branch_name: &str,
) -> Result<std::path::PathBuf> {
    let worktree_path = repo_root.join(worktree_dir);

    // Check if worktree already exists
    if worktree_path.exists() {
        // Verify it's actually a worktree
        let result = git(repo_root, &["worktree", "list"])?;
        if result.stdout.contains(worktree_dir) {
            // Self-heal: ensure the lowered gc.auto is set even on a store
            // attached before TASK-1033. Best-effort + idempotent.
            apply_store_gc_auto_from_env(&worktree_path);
            return Ok(worktree_path); // already set up
        }
        anyhow::bail!(
            "Directory {} already exists but is not a git worktree",
            worktree_path.display()
        );
    }

    retire_missing_registration(repo_root, Path::new(worktree_dir))?;

    // Check if the orphan branch already exists (e.g., after clone)
    let branch_exists = git(repo_root, &["rev-parse", "--verify", branch_name])
        .map(|r| r.success)
        .unwrap_or(false);

    if branch_exists {
        // Branch exists (e.g., from a clone) — just add the worktree
        let result = git_config_writer(repo_root, &["worktree", "add", worktree_dir, branch_name])?;
        if !result.success {
            anyhow::bail!("Failed to add worktree: {}", result.stderr);
        }
    } else {
        // Create orphan branch via worktree
        // git worktree add --orphan was added in git 2.42+
        // For compatibility, create it manually
        let result = git_config_writer(repo_root, &["worktree", "add", "--detach", worktree_dir])?;
        if !result.success {
            anyhow::bail!("Failed to create worktree: {}", result.stderr);
        }

        // Create the orphan branch in the worktree
        let result = git(&worktree_path, &["checkout", "--orphan", branch_name])?;
        if !result.success {
            anyhow::bail!("Failed to create orphan branch: {}", result.stderr);
        }

        // Clear the index (orphan branch starts with main's files staged)
        git(&worktree_path, &["rm", "-rf", "--cached", "."])?;
        // Clean working tree
        let _ = git(&worktree_path, &["clean", "-fd"]);
    }

    // TASK-1033: lower the store's `gc.auto` so git auto-repacks the shared
    // object store long before its 6700-loose-object default — a heavy drive
    // accumulates thousands of loose objects (well below 6700) that slow every
    // targeted store commit ~4x until a manual `git gc`. Best-effort: a failed
    // config-set never breaks store creation.
    apply_store_gc_auto_from_env(&worktree_path);

    Ok(worktree_path)
}

/// Remove a store worktree and optionally delete the branch.
///
/// This is the one destructive entry for committed canonical mail, so it
/// refuses while a canonical publication admitted under `repo_root`'s anchor
/// is still live, or while the store's `mailbox/` holds untracked or
/// uncommitted files: those bytes exist nowhere else. Both checks and the
/// removal run under the store write lock, which every canonical mailbox
/// write holds, so no publication lands between the check and the removal.
// trace:STORY-1843 | ai:claude
pub fn remove_store_worktree(repo_root: &Path, worktree_dir: &str) -> Result<()> {
    let worktree_path = repo_root.join(worktree_dir);
    if !worktree_path.exists() {
        return Ok(());
    }
    let _store = crate::db::acquire_store_write_lock(&worktree_path)?;
    let live = crate::mailbox_lifecycle::live_canonical_publications(repo_root)
        .context("cannot read the mail publication records; the store worktree was kept")?;
    if live > 0 {
        anyhow::bail!(
            "refusing to remove the store worktree {}: {live} mailbox publication(s) are still writing to it; retry once they finish",
            worktree_path.display()
        );
    }
    let unsaved = canonical_mailbox_unsaved(&worktree_path)?;
    if !unsaved.is_empty() {
        anyhow::bail!(
            "refusing to remove the store worktree {}: its mailbox holds mail that is not committed ({}); commit it with `aida mailbox sync` or `aida push`, then retry",
            worktree_path.display(),
            unsaved.join(", ")
        );
    }
    git(repo_root, &["worktree", "remove", "--force", worktree_dir])?;
    Ok(())
}

/// Paths under the store's canonical `mailbox/` that are untracked or differ
/// from the committed tree (ignored files included). A status Git cannot
/// produce is an error, never an empty list.
// trace:STORY-1843 | ai:claude
fn canonical_mailbox_unsaved(store_root: &Path) -> Result<Vec<String>> {
    let status = git(
        store_root,
        &[
            "status",
            "--porcelain=v1",
            "--untracked-files=all",
            "--ignored=matching",
            "--",
            "mailbox",
        ],
    )?;
    if !status.success {
        anyhow::bail!(
            "cannot read the store mailbox status; the store worktree was kept: {}",
            status.stderr.trim()
        );
    }
    Ok(status
        .stdout
        .lines()
        // `XY path`; the output may arrive with its leading space trimmed.
        .filter_map(|line| line.trim_start().split_once(char::is_whitespace))
        .map(|(_, path)| path.trim_start().to_string())
        .collect())
}

/// Check if a worktree exists for the given directory.
pub fn has_worktree(repo_root: &Path, worktree_dir: &str) -> bool {
    let result = git(repo_root, &["worktree", "list"]).ok();
    result
        .map(|r| r.stdout.contains(worktree_dir))
        .unwrap_or(false)
}

/// Parse `git worktree list --porcelain` stdout into the registered worktree
/// paths (the main checkout is the first record). Pure so the porcelain
/// handling is testable without git.
// trace:TASK-1009 | ai:claude
pub fn parse_worktree_list_porcelain(porcelain: &str) -> Vec<PathBuf> {
    porcelain
        .lines()
        .filter_map(|l| l.strip_prefix("worktree "))
        .map(|p| PathBuf::from(p.trim()))
        .collect()
}

/// Every worktree registered against `repo_root`, main checkout included, in
/// git's own order. Empty when the porcelain can't be read (never fatal —
/// callers treat "no worktrees discovered" as nothing to do).
// trace:TASK-1009 | ai:claude
pub fn list_worktree_paths(repo_root: &Path) -> Vec<PathBuf> {
    git(repo_root, &["worktree", "list", "--porcelain"])
        .ok()
        .filter(|r| r.success)
        .map(|r| parse_worktree_list_porcelain(&r.stdout))
        .unwrap_or_default()
}

// ── Worktree warm-pool primitives (STORY-714) ───────────────────────────────
//
// The warm-pool keeps a set of long-lived sibling worktrees and recycles them
// (reset-not-delete) instead of the destroy-and-recreate model. These are the
// git verbs the pool registry (`worktree_pool.rs`) drives; keeping them here
// means the pool never reshells `git worktree` itself and the `--detach` add /
// classified remove live next to AIDA's other managed-worktree primitives.

/// Publish an invocation-private worktree without replacing or nesting into a
/// destination created concurrently. Repair the admin back-pointer after the
/// atomic filesystem rename; callers retain their receipt even on repair error.
// trace:BUG-2188 | ai:codex
pub fn publish_worktree_noreplace(
    repo_root: &Path,
    stage: &Path,
    destination: &Path,
) -> Result<()> {
    use std::os::unix::ffi::OsStrExt;
    let marker = std::fs::read(stage.join(".git"))?;
    let from = std::ffi::CString::new(stage.as_os_str().as_bytes())?;
    let to = std::ffi::CString::new(destination.as_os_str().as_bytes())?;
    // SAFETY: both C strings remain alive, are NUL terminated, and AT_FDCWD
    // resolves their paths. RENAME_NOREPLACE never replaces an existing entry.
    let result = unsafe {
        libc::renameat2(
            libc::AT_FDCWD,
            from.as_ptr(),
            libc::AT_FDCWD,
            to.as_ptr(),
            libc::RENAME_NOREPLACE,
        )
    };
    if result != 0 {
        let error = std::io::Error::last_os_error();
        // NFS and older OpenZFS reject RENAME_NOREPLACE (EINVAL); kernels
        // without renameat2 report ENOSYS. trace:BUG-2188 | ai:claude
        if matches!(
            error.raw_os_error(),
            Some(libc::EINVAL) | Some(libc::ENOSYS)
        ) {
            publish_dir_reserved(stage, destination).with_context(|| {
                format!(
                    "publish worktree at {} without replacing an existing path \
                     (this filesystem does not support RENAME_NOREPLACE: {error})",
                    destination.display()
                )
            })?;
        } else {
            return Err(error).with_context(|| {
                format!(
                    "publish worktree at {} without replacing an existing path",
                    destination.display()
                )
            });
        }
    }
    anyhow::ensure!(
        std::fs::symlink_metadata(destination.join(".git"))?
            .file_type()
            .is_file()
            && std::fs::read(destination.join(".git"))? == marker,
        "published worktree identity changed; inspect `git worktree list --porcelain`"
    );
    let repaired = git(
        repo_root,
        &["worktree", "repair", "--", &destination.to_string_lossy()],
    )?;
    anyhow::ensure!(
        repaired.success,
        "worktree published at {} but admin repair failed: {}; run `git worktree repair -- '{}'`",
        destination.display(),
        repaired.stderr,
        destination.display()
    );
    Ok(())
}

/// No-replace publication for filesystems without `RENAME_NOREPLACE`. The
/// exclusive `mkdir` reserves the destination (it fails if anything exists
/// there), and a directory rename only replaces an EMPTY directory: a writer
/// that fills the reservation meanwhile makes the rename fail (ENOTEMPTY),
/// never get replaced or nested into. A failed rename releases only a
/// still-empty reservation.
// trace:BUG-2188 | ai:claude
fn publish_dir_reserved(stage: &Path, destination: &Path) -> Result<()> {
    std::fs::create_dir(destination)
        .with_context(|| format!("reserve {}", destination.display()))?;
    if let Err(error) = std::fs::rename(stage, destination) {
        let _ = std::fs::remove_dir(destination);
        return Err(error).with_context(|| {
            format!(
                "move {} onto reserved {}",
                stage.display(),
                destination.display()
            )
        });
    }
    Ok(())
}

#[cfg(test)]
mod bug2188_publish_fallback_tests {
    use super::*;

    // trace:BUG-2188 | ai:claude
    #[test]
    fn reserved_publish_moves_into_an_absent_destination() {
        let tmp = tempfile::tempdir().unwrap();
        let stage = tmp.path().join("stage");
        std::fs::create_dir(&stage).unwrap();
        std::fs::write(stage.join(".git"), "gitdir: x\n").unwrap();
        let destination = tmp.path().join("published");
        publish_dir_reserved(&stage, &destination).unwrap();
        assert!(!stage.exists());
        assert_eq!(
            std::fs::read_to_string(destination.join(".git")).unwrap(),
            "gitdir: x\n"
        );
    }

    // trace:BUG-2188 | ai:claude
    #[test]
    fn reserved_publish_never_replaces_or_nests_into_an_existing_path() {
        let tmp = tempfile::tempdir().unwrap();
        let stage = tmp.path().join("stage");
        std::fs::create_dir(&stage).unwrap();
        std::fs::write(stage.join(".git"), "gitdir: x\n").unwrap();
        for existing_is_dir in [true, false] {
            let destination = tmp.path().join(format!("taken-{existing_is_dir}"));
            if existing_is_dir {
                std::fs::create_dir(&destination).unwrap();
                std::fs::write(destination.join("keep"), "kept").unwrap();
            } else {
                std::fs::write(&destination, "kept").unwrap();
            }
            assert!(publish_dir_reserved(&stage, &destination).is_err());
            assert!(stage.join(".git").exists(), "stage stays put");
            if existing_is_dir {
                assert_eq!(std::fs::read_dir(&destination).unwrap().count(), 1);
                assert_eq!(
                    std::fs::read_to_string(destination.join("keep")).unwrap(),
                    "kept"
                );
            } else {
                assert_eq!(std::fs::read_to_string(&destination).unwrap(), "kept");
            }
        }
    }
}

/// Add a new worktree at `path` with a **detached HEAD** pointing at `ref_`.
/// The pool always hands out detached trees — the worker creates its own
/// branch — so a reused tree never stacks one spec's branch on another's
/// (the structural dissolution of BUG-553).
// trace:STORY-714 trace:BUG-553 | ai:claude
// Partial Git failures are allocations too. A unique staging name pins the
// expected admin directory before add; a failed hook cannot leave a pool orphan.
// trace:BUG-2188 | ai:codex
pub fn add_detached_worktree(repo_root: &Path, path: &Path, ref_: &str) -> Result<()> {
    anyhow::ensure!(
        matches!(std::fs::symlink_metadata(path), Err(ref e) if e.kind() == std::io::ErrorKind::NotFound),
        "pool worktree path {} already exists or is unreadable",
        path.display()
    );
    let name = format!("aida-pool-allocation-{}", uuid::Uuid::new_v4());
    let stage = path
        .parent()
        .context("pool worktree has no parent")?
        .join(&name);
    let common = git(
        repo_root,
        &["rev-parse", "--path-format=absolute", "--git-common-dir"],
    )?;
    anyhow::ensure!(
        common.success,
        "cannot resolve pool worktree administration directory"
    );
    let admin = PathBuf::from(common.stdout.trim())
        .join("worktrees")
        .join(&name);
    anyhow::ensure!(
        !admin.exists() && !stage.exists(),
        "pool allocation identity already exists"
    );
    let pointer_matches = |tree: &Path| -> bool {
        let marker = tree.join(".git");
        if !std::fs::symlink_metadata(&marker).is_ok_and(|m| m.file_type().is_file()) {
            return false;
        }
        std::fs::read_to_string(marker)
            .ok()
            .and_then(|text| {
                let pointer = PathBuf::from(text.trim().strip_prefix("gitdir: ")?);
                (if pointer.is_absolute() {
                    pointer
                } else {
                    tree.join(pointer)
                })
                .canonicalize()
                .ok()
            })
            .as_deref()
            == Some(admin.as_path())
    };
    let result = (|| -> Result<()> {
        let add = git(
            repo_root,
            &[
                "worktree",
                "add",
                "--detach",
                "--",
                &stage.to_string_lossy(),
                ref_,
            ],
        )?;
        anyhow::ensure!(
            add.success,
            "failed to add pool worktree at {}: {}",
            path.display(),
            add.stderr
        );
        anyhow::ensure!(
            pointer_matches(&stage),
            "pool allocation admin identity changed"
        );
        publish_worktree_noreplace(repo_root, &stage, path)?;
        Ok(())
    })();
    if let Err(error) = result {
        for candidate in [&stage, &path.to_path_buf()] {
            if pointer_matches(candidate) {
                if let Err(in_use) = crate::worktree_holders::check_worktree_removal(candidate) {
                    eprintln!(
                        "pool allocation kept {}: {}; inspect `git worktree list --porcelain`",
                        candidate.display(),
                        in_use.summary()
                    );
                } else {
                    let removed = git(
                        repo_root,
                        &[
                            "worktree",
                            "remove",
                            "--force",
                            "--",
                            &candidate.to_string_lossy(),
                        ],
                    );
                    if !matches!(removed, Ok(ref r) if r.success) {
                        eprintln!("pool allocation cleanup failed for {}; inspect `git worktree list --porcelain`", candidate.display());
                    }
                }
            }
        }
        return Err(error);
    }
    warn_worktree_container_gitdir(repo_root, path);
    Ok(())
}

/// Initialize recursive submodules in a newly-created or newly-claimed AIDA
/// worktree when the repo carries `.gitmodules`. Sync first so URL changes in
/// `.gitmodules` reach `.git/config` before update clones/fetches submodules.
/// When disabled, print the exact recovery commands before the caller reports
/// success so the checkout is not mistaken for build-ready.
// trace:BUG-899 trace:BUG-916 | ai:codex
pub fn init_submodules_or_warn(worktree_path: &Path, enabled: bool) -> Result<()> {
    if !worktree_path.join(".gitmodules").is_file() {
        return Ok(());
    }

    let command = submodule_init_command(worktree_path);
    if !enabled {
        eprintln!("warning: .gitmodules detected; submodules were not initialized. Run: {command}");
        return Ok(());
    }

    let sync = git(worktree_path, &["submodule", "sync", "--recursive"])?;
    if !sync.success {
        anyhow::bail!(
            "failed to sync submodule URLs in {}: {}\nRun: {}",
            worktree_path.display(),
            sync.stderr,
            command
        );
    }
    let update = git(
        worktree_path,
        &["submodule", "update", "--init", "--recursive"],
    )?;
    if !update.success {
        anyhow::bail!(
            "failed to initialize submodules in {}: {}\nRun: {}",
            worktree_path.display(),
            update.stderr,
            command
        );
    }
    Ok(())
}

/// Repo-local files/directories that imply container tooling may run commands
/// from an AIDA-created worktree. In a linked worktree, `.git` is a file whose
/// `gitdir:` points back to the main checkout's shared git metadata; container
/// wrappers must mount that target path too or git discovery fails inside the
/// container.
// trace:BUG-915 | ai:codex
pub fn container_tooling_markers(repo_root: &Path) -> Vec<String> {
    let candidates = [
        ("Dockerfile", false),
        ("docker", true),
        ("devcontainer.json", false),
        (".devcontainer/devcontainer.json", false),
        ("docker-compose.yml", false),
        ("docker-compose.yaml", false),
        ("compose.yml", false),
        ("compose.yaml", false),
        (".aida/docker-compose.yml", false),
        (".aida/docker-compose.yaml", false),
        ("docker/docker-compose.yml", false),
        ("docker/docker-compose.yaml", false),
        ("docker/compose.yml", false),
        ("docker/compose.yaml", false),
    ];
    candidates
        .iter()
        .filter_map(|(rel, dir)| {
            let path = repo_root.join(rel);
            let hit = if *dir { path.is_dir() } else { path.is_file() };
            hit.then(|| (*rel).to_string())
        })
        .collect()
}

/// Parse a linked worktree's `.git` file and return the gitdir path containers
/// must be able to see. A real `.git/` directory (main checkout) returns None.
// trace:BUG-915 | ai:codex
pub fn worktree_gitdir_path(worktree_path: &Path) -> Option<PathBuf> {
    let git_file = worktree_path.join(".git");
    if !git_file.is_file() {
        return None;
    }
    let body = crate::read_atomic(&git_file).ok()?;
    let raw = body
        .lines()
        .find_map(|line| line.trim().strip_prefix("gitdir:"))?
        .trim();
    if raw.is_empty() {
        return None;
    }
    let path = PathBuf::from(raw);
    // A gitdir file always writes POSIX (forward-slash) paths, so a leading
    // `/` marks an absolute path even on Windows — where `is_absolute()` is
    // false without a drive letter and would otherwise graft the worktree's
    // drive onto a container-mounted host path (e.g. `/host/...` → `C:/host/
    // ...`). Windows-relative gitdir paths start with `..`/a name, never `/`.
    // trace:BUG-915 | ai:claude
    if path.is_absolute() || raw.starts_with('/') {
        Some(path)
    } else {
        Some(worktree_path.join(path))
    }
}

/// Print the one-shot portability note after creating an AIDA worktree in a
/// repo that appears to use container wrappers. Best-effort by design: guidance
/// must never break worktree creation.
// trace:BUG-915 | ai:codex
pub fn warn_worktree_container_gitdir(repo_root: &Path, worktree_path: &Path) {
    let markers = container_tooling_markers(repo_root);
    if markers.is_empty() {
        return;
    }
    let Some(gitdir) = worktree_gitdir_path(worktree_path) else {
        return;
    };
    eprintln!(
        "warning: container tooling detected ({}); this linked worktree's .git file points at {}. Mount that gitdir path into dev containers so git commands work inside the worktree.",
        markers.join(", "),
        gitdir.display()
    );
}

// trace:BUG-899 trace:BUG-916 | ai:codex
pub fn submodule_init_command(worktree_path: &Path) -> String {
    format!(
        "git -C {} submodule sync --recursive && git -C {} submodule update --init --recursive",
        worktree_path.display(),
        worktree_path.display()
    )
}

/// Reset a worktree to a clean **detached-HEAD** checkout of `ref_`: force a
/// detached checkout, hard-reset, and clean untracked files. This is the
/// shared "acquire / return" cleanup — running it on every acquire makes the
/// base-reset unconditional (no caller can forget it), dissolving BUG-553.
/// Gitignored paths (`target/`, `.aida/cache.db`, …) survive `clean -fd`, so
/// the compiled cache that makes the pool *warm* is preserved.
// trace:STORY-714 trace:BUG-553 | ai:claude
pub fn reset_worktree_to(worktree_path: &Path, ref_: &str) -> Result<()> {
    // `checkout` and `reset` lack `--end-of-options` support on git 2.43:
    // refuse a dash-led ref and pin it with a trailing `--`. // trace:BUG-1622 | ai:claude
    if ref_.trim_start().starts_with('-') {
        anyhow::bail!("refusing to reset onto `{ref_}`: a ref cannot start with `-`");
    }
    let co = git(
        worktree_path,
        &["checkout", "--detach", "--force", ref_, "--"],
    )?;
    if !co.success {
        anyhow::bail!(
            "failed to detach worktree {} onto {}: {}",
            worktree_path.display(),
            ref_,
            co.stderr
        );
    }
    let reset = git(worktree_path, &["reset", "--hard", ref_, "--"])?;
    if !reset.success {
        anyhow::bail!(
            "failed to hard-reset worktree {}: {}",
            worktree_path.display(),
            reset.stderr
        );
    }
    // `clean -fd` removes untracked dirs/files but honors .gitignore, so the
    // warm `target/` is kept. We deliberately do NOT pass -x.
    let _ = git(worktree_path, &["clean", "-fd"]);
    Ok(())
}

/// Preserve a dirty worktree's uncommitted work as a salvage patch under
/// `salvage_dir` BEFORE a destructive reset/clean discards it — the
/// commit-failure-preserve-for-repair leg of unattended-drive robustness
/// (BUG-660). A pooled worktree must reset to a clean base to be reusable, but
/// it must never SILENTLY lose work on the way there: if the tree is dirty, its
/// tracked diff (`HEAD` + staged) and a manifest of untracked files are written
/// to `salvage_dir/<label>-<timestamp>.patch`, which `git apply` can replay for
/// repair. A clean tree writes nothing and returns `None`. Best-effort by
/// contract — the caller treats a failure here as non-fatal, but the common
/// path captures the work.
// trace:BUG-660 | ai:claude
pub fn preserve_dirty_worktree(
    worktree_path: &Path,
    salvage_dir: &Path,
    label: &str,
) -> Result<Option<PathBuf>> {
    // A git error here is a salvage error, not "clean": treating it as clean
    // would return Ok(None) and let the caller reset unsaved work.
    // trace:BUG-1947 | ai:claude
    if worktree_status_porcelain(worktree_path)?.is_empty() {
        return Ok(None);
    }
    // BUG-1985: a patch of the superproject cannot hold edits inside a
    // submodule, so a salvage that would leave them behind refuses and the
    // tree is kept. trace:BUG-1985 | ai:claude
    let inner = submodules_with_uncommitted_edits(worktree_path)?;
    if !inner.is_empty() {
        anyhow::bail!(
            "{} has uncommitted edits inside a submodule, which a salvage patch cannot \
             hold; commit or save them in the submodule first: {}",
            worktree_path.display(),
            inner.join(", ")
        );
    }
    // Raw (untrimmed) diff capture — the shared `git()` helper trims, which we
    // avoid here to keep the patch byte-faithful for `git apply`.
    // A git failure is an error, never an empty section: a patch silently
    // missing the diff would let the caller reset the tree believing the
    // work was saved. trace:BUG-1947 | ai:claude
    // trace:BUG-1985 | ai:claude
    let raw = |args: &[&str]| -> Result<String> {
        let out = host_git_command(worktree_path)
            .args(args)
            .output()
            .with_context(|| format!("run git {}", args.join(" ")))?;
        if !out.status.success() {
            anyhow::bail!(
                "git {} failed in {}: {}",
                args.join(" "),
                worktree_path.display(),
                String::from_utf8_lossy(&out.stderr).trim()
            );
        }
        Ok(String::from_utf8_lossy(&out.stdout).to_string())
    };
    let mut body = String::new();
    body.push_str(&format!(
        "# AIDA salvage patch (BUG-660)\n# worktree: {}\n# label: {}\n\n",
        worktree_path.display(),
        label
    ));
    body.push_str(&raw(&["diff", "--binary", "HEAD"])?);
    body.push_str(&raw(&["diff", "--binary", "--cached"])?);
    let untracked = raw(&["ls-files", "--others", "--exclude-standard"])?;
    if !untracked.trim().is_empty() {
        body.push_str("\n# Untracked files present at salvage time:\n");
        for line in untracked.lines() {
            body.push_str("#   ");
            body.push_str(line);
            body.push('\n');
        }
    }

    std::fs::create_dir_all(salvage_dir)
        .with_context(|| format!("create salvage dir {}", salvage_dir.display()))?;
    let stamp = now_compact_stamp();
    let safe_label = sanitize_salvage_label(label);
    let path = salvage_dir.join(format!("{safe_label}-{stamp}.patch"));
    // TASK-331: git_ops.rs is a known-concurrent path — use the atomic writer
    // rather than a bare `fs::write` so a salvage never tears under contention.
    crate::write_atomic(&path, body.as_bytes())
        .with_context(|| format!("write salvage patch {}", path.display()))?;
    Ok(Some(path))
}

/// A filesystem-safe, hyphen-collapsed label for a salvage patch filename.
fn sanitize_salvage_label(label: &str) -> String {
    let mut out: String = label
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '-'
            }
        })
        .collect();
    while out.contains("--") {
        out = out.replace("--", "-");
    }
    let trimmed = out.trim_matches('-').to_string();
    if trimmed.is_empty() {
        "worktree".to_string()
    } else {
        trimmed
    }
}

/// A compact UTC timestamp (`YYYYMMDDTHHMMSSZ`) for salvage-patch filenames.
/// Avoids a chrono dependency in this module by formatting the unix epoch.
fn now_compact_stamp() -> String {
    let secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    // Just the epoch seconds — monotonic enough to disambiguate consecutive
    // salvages and trivially sortable. (Human-readable time lives in the
    // patch header's worktree/label lines.)
    secs.to_string()
}

/// Origin's default branch: the target of `refs/remotes/origin/HEAD` minus
/// its `origin/` prefix, so a slash-containing name (`release/x`) keeps every
/// segment. `None` when origin/HEAD is unset. The main guard hook resolves
/// the branch the same way (`${default_branch#origin/}`).
// trace:TASK-2163 | ai:claude
pub fn origin_default_branch(repo_root: &Path) -> Option<String> {
    let r = git(
        repo_root,
        &[
            "symbolic-ref",
            "--quiet",
            "--short",
            "refs/remotes/origin/HEAD",
        ],
    )
    .ok()?;
    if !r.success {
        return None;
    }
    let name = r.stdout.strip_prefix("origin/").unwrap_or(&r.stdout);
    (!name.is_empty()).then(|| name.to_string())
}

/// The repo's default branch name (`main` / `master`), detected from
/// `origin/HEAD` when set ([`origin_default_branch`]), else by which local
/// branch exists, else `"main"`.
// trace:STORY-714 trace:TASK-2163 | ai:claude
pub fn default_branch_name(repo_root: &Path) -> String {
    if let Some(name) = origin_default_branch(repo_root) {
        return name;
    }
    for cand in ["main", "master"] {
        let exists = git(repo_root, &["rev-parse", "--verify", "--quiet", cand])
            .map(|x| x.success)
            .unwrap_or(false);
        if exists {
            return cand.to_string();
        }
    }
    "main".to_string()
}

/// Resolve the ref a pool worktree should reset to on acquire/return: the
/// **furthest-ahead default ref**. Compares local `<default>` against
/// `origin/<default>` and picks the one strictly ahead; on divergence, a tie,
/// or origin-ahead it prefers `origin/<default>` (the shared base). A fresh
/// clone has only `origin/<default>`; right after a local merge, local is
/// ahead and wins. Errors only when neither ref resolves.
// trace:STORY-714 trace:BUG-553 | ai:claude
pub fn furthest_ahead_default_ref(repo_root: &Path) -> Result<String> {
    let default = default_branch_name(repo_root);
    let local = default.clone();
    let origin = format!("origin/{default}");

    let local_exists = git(repo_root, &["rev-parse", "--verify", "--quiet", &local])
        .map(|r| r.success)
        .unwrap_or(false);
    let origin_exists = git(repo_root, &["rev-parse", "--verify", "--quiet", &origin])
        .map(|r| r.success)
        .unwrap_or(false);

    match (local_exists, origin_exists) {
        (true, true) => {
            let origin_anc_local = is_ancestor(repo_root, &origin, &local).unwrap_or(false);
            let local_anc_origin = is_ancestor(repo_root, &local, &origin).unwrap_or(false);
            // local strictly ahead of origin → reset onto local; otherwise the
            // shared origin ref is the safe base.
            if origin_anc_local && !local_anc_origin {
                Ok(local)
            } else {
                Ok(origin)
            }
        }
        (true, false) => Ok(local),
        (false, true) => Ok(origin),
        (false, false) => {
            anyhow::bail!(
                "no default branch ({local} / {origin}) found to reset pool worktree onto"
            )
        }
    }
}

/// The submodules of `worktree_path` with tracked or untracked changes inside
/// them. In a code tree a contained session may have written they come from
/// `contained_safety_scan`, which never lets git recurse; elsewhere from
/// `git status --porcelain=v2` submodule state `S?M?` or `S??U`.
// trace:BUG-1985 | ai:claude
pub fn submodules_with_uncommitted_edits(worktree_path: &Path) -> Result<Vec<String>> {
    if contained_code_tree(worktree_path) {
        return contained_safety_scan(worktree_path).map(|(_, edited)| edited);
    }
    let r = git(
        worktree_path,
        &["status", "--porcelain=v2", "--ignore-submodules=none"],
    )?;
    anyhow::ensure!(
        r.success,
        "git status failed in {}: {}",
        worktree_path.display(),
        r.stderr
    );
    Ok(submodule_paths_with_edits(&r.stdout))
}

/// A code (not store) tree a contained session may have written.
// trace:BUG-1985 | ai:claude
fn contained_code_tree(tree: &Path) -> bool {
    !is_store_tree(tree) && is_contained_writable_tree(tree)
}

/// How deep [`submodule_has_changes`] follows nested submodules before it
/// refuses (fails closed).
// trace:BUG-1985 | ai:claude
const MAX_SUBMODULE_DEPTH: usize = 8;

/// The safety-check status of a contained-writable code tree, without ever
/// letting git recurse into a submodule (BUG-1985 review round 2). Git's own
/// recursion would read each submodule's work-tree `.gitmodules`, which the
/// session can write, so a nested `ignore = none` would make it enter a
/// planted repository. Instead:
///
/// - policy B ([`validated_gitlinks`]) runs over the toplevel index;
/// - the toplevel `git status --porcelain --ignore-submodules=dirty` reports
///   tracked, untracked and moved-gitlink changes but never enters a
///   submodule;
/// - each validated, checked-out submodule is inspected by
///   [`submodule_has_changes`] with the git directory validated here, so a
///   `.git` swapped in after the check is never read, and a submodule with no
///   `.git` is skipped (there is no work tree to inspect).
///
/// Returns the porcelain (with a ` M <path>` line for a submodule whose
/// inside changed) and the paths of those submodules. Any refusal or git
/// failure is an error, so callers keep the tree.
// trace:BUG-1985 | ai:claude
fn contained_safety_scan(tree: &Path) -> Result<(String, Vec<String>)> {
    let (top, links) = contained_top_gitlinks(tree)?;
    // TASK-2146: pin the quoting `porcelain_quote` assumes, so the added
    // submodule line matches git's whatever the user's `core.quotePath`.
    // trace:TASK-1952 | trace:TASK-2146 | ai:claude
    let out = host_git_command(&top)
        .args(["-c", "core.quotePath=true"])
        .args(["-c", "status.showUntrackedFiles=normal"])
        .arg("--no-optional-locks")
        .args(["status", "--porcelain", "--ignore-submodules=dirty"])
        .output()
        .context("run git status")?;
    anyhow::ensure!(
        out.status.success(),
        "git status failed in {}: {}",
        top.display(),
        String::from_utf8_lossy(&out.stderr).trim()
    );
    let mut porcelain = String::from_utf8_lossy(&out.stdout).into_owned();
    let mut edited = Vec::new();
    for link in links {
        let Some(git_dir) = &link.git_dir else {
            continue;
        };
        if submodule_has_changes(&top.join(&link.path), git_dir, 1)? {
            note_edited_submodule(&mut porcelain, &link.path);
            edited.push(link.path);
        }
    }
    Ok((porcelain, edited))
}

/// Add a ` M <path>` line for the edited submodule at `path` unless the
/// porcelain already lists it. TASK-1943: porcelain v1 C-quotes a path that
/// holds special or non-ASCII bytes (`core.quotePath`), so lines are compared
/// unquoted and the added line is quoted the way git would quote it.
// trace:TASK-1952 | trace:TASK-1943 | ai:claude
fn note_edited_submodule(porcelain: &mut String, path: &str) {
    if !porcelain
        .lines()
        .any(|l| l.get(3..).map(porcelain_unquote).as_deref() == Some(path))
    {
        porcelain.push_str(&format!(" M {}\n", porcelain_quote(path)));
    }
}

/// A porcelain v1 path field with git's C-style quoting removed.
// trace:TASK-1952 | trace:TASK-1943 | ai:claude
fn porcelain_unquote(field: &str) -> String {
    let Some(inner) = field
        .strip_prefix('"')
        .and_then(|rest| rest.strip_suffix('"'))
    else {
        return field.to_string();
    };
    let bytes = inner.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        let b = bytes[i];
        if b != b'\\' || i + 1 >= bytes.len() {
            out.push(b);
            i += 1;
            continue;
        }
        let e = bytes[i + 1];
        let simple = match e {
            b'a' => Some(7),
            b'b' => Some(8),
            b'f' => Some(12),
            b'n' => Some(b'\n'),
            b'r' => Some(b'\r'),
            b't' => Some(b'\t'),
            b'v' => Some(11),
            b'"' | b'\\' => Some(e),
            _ => None,
        };
        if let Some(c) = simple {
            out.push(c);
            i += 2;
        } else if i + 3 < bytes.len()
            && bytes[i + 1..i + 4]
                .iter()
                .all(|d| (b'0'..=b'7').contains(d))
        {
            let v = bytes[i + 1..i + 4]
                .iter()
                .fold(0u32, |acc, d| acc * 8 + u32::from(d - b'0'));
            out.push(u8::try_from(v).unwrap_or(b'?'));
            i += 4;
        } else {
            out.push(b);
            i += 1;
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// `path` (raw bytes) quoted as porcelain v1 prints it under the default
/// `core.quotePath=true`: bare unless it holds a space, a control byte, `"`,
/// `\\` or a non-ASCII byte, so a trailing space or a non-UTF-8 name reads
/// unambiguously.
// trace:TASK-1952 | trace:TASK-1943 | ai:claude
// trace:TASK-3882 | ai:claude
pub fn porcelain_quote(path: impl AsRef<[u8]>) -> String {
    let path = path.as_ref();
    let needs = |b: u8| b < 0x20 || b == 0x7f || b == b'"' || b == b'\\' || b >= 0x80;
    if !path.iter().any(|&b| b == b' ' || needs(b)) {
        // Every byte is printable ASCII here.
        return String::from_utf8_lossy(path).into_owned();
    }
    let mut out = String::from("\"");
    for &b in path {
        match b {
            7 => out.push_str("\\a"),
            8 => out.push_str("\\b"),
            b'\t' => out.push_str("\\t"),
            b'\n' => out.push_str("\\n"),
            11 => out.push_str("\\v"),
            12 => out.push_str("\\f"),
            b'\r' => out.push_str("\\r"),
            b'"' => out.push_str("\\\""),
            b'\\' => out.push_str("\\\\"),
            b if needs(b) => out.push_str(&format!("\\{b:03o}")),
            b => out.push(char::from(b)),
        }
    }
    out.push('"');
    out
}

/// Does the submodule work tree `work_tree`, whose validated git directory is
/// `git_dir`, hold uncommitted changes, its own nested submodules included?
/// Policy B runs over the submodule's own index first (its nested gitlinks
/// must point under `<git_dir>/modules/`), every git call names `git_dir`
/// explicitly (the `.git` pointer is never re-read), and git never recurses.
// trace:BUG-1985 | ai:claude
fn submodule_has_changes(work_tree: &Path, git_dir: &Path, depth: usize) -> Result<bool> {
    anyhow::ensure!(
        depth <= MAX_SUBMODULE_DEPTH,
        "refusing to inspect {}: submodules nest deeper than {MAX_SUBMODULE_DEPTH} levels",
        work_tree.display()
    );
    let modules = git_dir.join("modules");
    let owned = |target: &Path| target.starts_with(&modules) && target != modules;
    let nested = validated_gitlinks(work_tree, Some(git_dir), &owned)?;
    let out = host_git_command(work_tree)
        .arg(format!("--git-dir={}", git_dir.display()))
        .arg(format!("--work-tree={}", work_tree.display()))
        .arg("--no-optional-locks")
        .args(["status", "--porcelain", "--ignore-submodules=dirty"])
        .output()
        .context("run git status in a submodule")?;
    anyhow::ensure!(
        out.status.success(),
        "git status failed in submodule {}: {}",
        work_tree.display(),
        String::from_utf8_lossy(&out.stderr).trim()
    );
    if !out.stdout.iter().all(u8::is_ascii_whitespace) {
        return Ok(true);
    }
    for link in nested {
        let Some(inner) = &link.git_dir else {
            continue;
        };
        if submodule_has_changes(&work_tree.join(&link.path), inner, depth + 1)? {
            return Ok(true);
        }
    }
    Ok(false)
}

/// The submodule paths in `git status --porcelain=v2` output whose
/// submodule state is `S?M?` or `S??U` (see
/// [`submodules_with_uncommitted_edits`]).
// trace:BUG-1985 | ai:claude
fn submodule_paths_with_edits(porcelain_v2: &str) -> Vec<String> {
    porcelain_v2
        .lines()
        .filter_map(|line| {
            // Ordinary (`1`) entries have 9 fields, renames (`2`) 10 and
            // unmerged (`u`, F6) 11; the last one is the path, which may hold
            // spaces. trace:BUG-1985 | ai:claude
            let count = match line.split(' ').next()? {
                "1" => 9,
                "2" => 10,
                "u" => 11,
                _ => return None,
            };
            let fields: Vec<&str> = line.splitn(count, ' ').collect();
            let state = fields.get(2)?.as_bytes();
            let changed =
                state.len() == 4 && state[0] == b'S' && (state[2] == b'M' || state[3] == b'U');
            let path = fields.last()?.split('\t').next()?;
            changed.then(|| path.to_string())
        })
        .collect()
}

/// `git status --porcelain` for a worktree, failing when git fails, unlike
/// [`worktree_is_dirty`], which answers only dirty or clean. Callers about
/// to reset or delete a tree use this so a probe error keeps the tree.
/// Lines starting `??` are untracked files.
// trace:BUG-1947 | ai:claude
pub fn worktree_status_porcelain(worktree_path: &Path) -> Result<String> {
    // BUG-1985: in a tree a contained session may have written, a planted
    // gitlink is an error (the tree is kept) and git never recurses into a
    // submodule; each validated submodule is inspected separately, so its
    // uncommitted edits still count. trace:BUG-1985 | ai:claude
    if contained_code_tree(worktree_path) {
        return contained_safety_scan(worktree_path)
            .map(|(porcelain, _)| porcelain.trim().to_string());
    }
    let r = git(
        worktree_path,
        &["status", "--porcelain", "--ignore-submodules=none"],
    )?;
    if !r.success {
        anyhow::bail!(
            "git status failed in {}: {}",
            worktree_path.display(),
            r.stderr
        );
    }
    Ok(r.stdout)
}

/// [`worktree_status_porcelain`] as untrimmed porcelain v1 lines (each keeps
/// its two status columns), for callers that parse or show them. Errors
/// exactly when [`worktree_status_porcelain`] does.
// trace:BUG-1985 | ai:claude
pub fn worktree_status_porcelain_lines(worktree_path: &Path) -> Result<Vec<String>> {
    let raw = if contained_code_tree(worktree_path) {
        contained_safety_scan(worktree_path)?.0
    } else {
        // Pin quoting so a `core.quotePath=false` user setting cannot let
        // distinct non-UTF-8 names collapse in the lossy text conversion.
        // trace:TASK-3882 | ai:claude
        let out = host_git_command(worktree_path)
            .args(["-c", "core.quotePath=true", "--no-optional-locks"])
            .args(["-c", "status.showUntrackedFiles=normal"])
            .args(["status", "--porcelain", "--ignore-submodules=none"])
            .output()
            .context("run git status")?;
        anyhow::ensure!(
            out.status.success(),
            "git status failed in {}: {}",
            worktree_path.display(),
            String::from_utf8_lossy(&out.stderr).trim()
        );
        String::from_utf8_lossy(&out.stdout).into_owned()
    };
    Ok(raw
        .lines()
        .filter(|l| !l.trim().is_empty())
        .map(str::to_string)
        .collect())
}

/// Dirty paths for a refusal message only, never a safety decision: every
/// untracked file is listed on its own (`--untracked-files=all`), read as raw
/// NUL-separated porcelain v2 and rendered as porcelain v1 lines with each
/// path quoted exactly once by [`porcelain_quote`], whatever
/// `core.quotePath` says. Submodules are never entered; the safety readers
/// above report them.
// trace:TASK-3882 | ai:claude
pub fn refusal_status_lines(worktree_path: &Path) -> Result<Vec<String>> {
    let out = host_git_command(worktree_path)
        .arg("--no-optional-locks")
        .args(["status", "--porcelain=v2", "-z", "--untracked-files=all"])
        .arg("--ignore-submodules=all")
        .output()
        .context("run git status")?;
    anyhow::ensure!(
        out.status.success(),
        "git status failed in {}",
        worktree_path.display()
    );
    Ok(porcelain_v2_z_lines(&out.stdout, true, |_| false))
}

/// `git status --porcelain=v2 -z` records as one line each, every path quoted
/// once by [`porcelain_quote`] from its raw bytes: as porcelain v1 (`XY path`,
/// `XY from -> to`) when `v1`, else as v2 lines (a rename is `... to\tfrom`;
/// a quoted path never holds a raw tab). Untracked records `skip` accepts
/// (given the raw `? <path>` record, when it is UTF-8) are dropped.
// trace:TASK-3882 | ai:claude
pub fn porcelain_v2_z_lines(raw: &[u8], v1: bool, skip: impl Fn(&str) -> bool) -> Vec<String> {
    let mut records = raw.split(|b| *b == 0).filter(|r| !r.is_empty());
    let mut lines = Vec::new();
    while let Some(record) = records.next() {
        let fields = match record.first() {
            Some(b'?') if std::str::from_utf8(record).is_ok_and(&skip) => continue,
            Some(b'?' | b'!') => 1,
            Some(b'1') => 8,
            Some(b'2') => 9,
            Some(b'u') => 10,
            _ => 0,
        };
        let path = (fields > 0)
            .then(|| record.splitn(fields + 1, |b| *b == b' ').nth(fields))
            .flatten();
        let Some(path) = path else {
            lines.push(String::from_utf8_lossy(record).into_owned());
            continue;
        };
        let prefix = String::from_utf8_lossy(&record[..record.len() - path.len()]);
        let from = (record[0] == b'2').then(|| porcelain_quote(records.next().unwrap_or_default()));
        let path = porcelain_quote(path);
        lines.push(if v1 {
            let xy = match record[0] {
                b'?' => "??".to_string(),
                b'!' => "!!".to_string(),
                _ => prefix.split(' ').nth(1).unwrap_or("").replace('.', " "),
            };
            match from {
                Some(from) => format!("{xy} {from} -> {path}"),
                None => format!("{xy} {path}"),
            }
        } else {
            match from {
                Some(from) => format!("{prefix}{path}\t{from}"),
                None => format!("{prefix}{path}"),
            }
        });
    }
    lines
}

/// True when a worktree has uncommitted changes (tracked or untracked,
/// gitignored paths excluded). Used to classify a tree as dirty before a
/// reset/return/destroy so unlanded work is never silently discarded. A tree
/// holding a planted gitlink ([`refuse_untrusted_gitlinks`]) counts as
/// dirty, so it is kept for a person to inspect; uncommitted edits inside a
/// host-owned submodule count too. A status that fails (or cannot run) over
/// an existing tree counts as dirty as well (F4): unreadable is never clean.
// trace:STORY-714 | ai:claude
// trace:BUG-1985 | ai:claude
pub fn worktree_is_dirty(worktree_path: &Path) -> bool {
    if !worktree_path.exists() {
        return false;
    }
    worktree_status_porcelain(worktree_path)
        .map(|porcelain| !porcelain.trim().is_empty())
        .unwrap_or(true)
}

/// [`worktree_is_dirty`] for a non-destructive probe (`aida ps`): it never
/// inspects inside a submodule, so a live session cannot race a recursion it
/// can trigger on every probe. A moved gitlink still reads as dirty, a
/// planted gitlink or a failed status reads as dirty, and edits inside a
/// submodule are not seen (nothing is removed on this answer).
// trace:BUG-1985 | ai:claude
pub fn worktree_is_dirty_shallow(worktree_path: &Path) -> bool {
    if !worktree_path.exists() {
        return false;
    }
    if refuse_untrusted_gitlinks(worktree_path).is_err() {
        return true;
    }
    host_git_command(worktree_path)
        .args(["status", "--porcelain", "--ignore-submodules=dirty"])
        .output()
        .map(|o| !o.status.success() || !o.stdout.iter().all(u8::is_ascii_whitespace))
        .unwrap_or(true)
}

/// Result of [`worktree_dirty_state`]: a release decision must tell "clean"
/// from "could not tell", so a git failure carries its cause.
// trace:BUG-2780 | ai:claude
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WorktreeDirtyState {
    Clean,
    Dirty,
    Unknown(String),
}

/// Tri-state form of [`worktree_is_dirty_shallow`] for an existing directory
/// `worktree_path`. It is `Unknown` when git fails, when the gitlink check
/// fails, or when the directory is not its own worktree root (git would have
/// found a parent repository, whose status says nothing about this tree).
// trace:BUG-2780 | ai:claude
pub fn worktree_dirty_state(worktree_path: &Path) -> WorktreeDirtyState {
    if let Err(error) = refuse_untrusted_gitlinks(worktree_path) {
        return WorktreeDirtyState::Unknown(format!("its gitlinks cannot be trusted: {error}"));
    }
    let run = |args: &[&str]| match host_git_command(worktree_path).args(args).output() {
        Err(error) => Err(format!("git {} did not run: {error}", args[0])),
        Ok(out) if !out.status.success() => Err(format!(
            "git {} failed: {}",
            args[0],
            String::from_utf8_lossy(&out.stderr).trim()
        )),
        Ok(out) => Ok(String::from_utf8_lossy(&out.stdout).into_owned()),
    };
    let top = match run(&["rev-parse", "--path-format=absolute", "--show-toplevel"]) {
        Ok(top) => PathBuf::from(top.trim()),
        Err(cause) => return WorktreeDirtyState::Unknown(cause),
    };
    match (top.canonicalize(), worktree_path.canonicalize()) {
        (Ok(top), Ok(here)) if top == here => {}
        _ => {
            return WorktreeDirtyState::Unknown(format!(
                "it is not a git worktree root (git found {})",
                top.display()
            ))
        }
    }
    match run(&["status", "--porcelain", "--ignore-submodules=dirty"]) {
        Ok(out) if out.trim().is_empty() => WorktreeDirtyState::Clean,
        Ok(_) => WorktreeDirtyState::Dirty,
        Err(cause) => WorktreeDirtyState::Unknown(cause),
    }
}

/// True when the worktree's current HEAD is already an ancestor of `base_ref`
/// — its commits have landed, so the tree is safe to reset or destroy.
// trace:STORY-714 | ai:claude
pub fn worktree_head_is_merged(worktree_path: &Path, base_ref: &str) -> bool {
    is_ancestor(worktree_path, "HEAD", base_ref).unwrap_or(false)
}

/// The worktree's current HEAD SHA, or None if it can't be resolved.
// trace:STORY-714 | ai:claude
pub fn worktree_head_sha(worktree_path: &Path) -> Option<String> {
    git(worktree_path, &["rev-parse", "HEAD"])
        .ok()
        .filter(|r| r.success)
        .map(|r| r.stdout)
}

/// Remove a worktree by absolute path. `force` adds `--force` (discards a
/// dirty tree). The pool's `destroy` path calls this only after classifying
/// and salvaging; `return` never calls it (the directory persists).
///
/// The worktree's mail source is retired first; a refused retirement fails
/// the removal and keeps the tree (STORY-1843 C2).
// trace:STORY-714 trace:TASK-0396 trace:STORY-1843 | ai:claude
pub fn remove_worktree_at(repo_root: &Path, worktree_path: &Path, force: bool) -> Result<()> {
    crate::mailbox_lifecycle::guard::remove_worktree_retained(
        repo_root,
        worktree_path,
        force,
        "worktree removal",
    )
}

/// `git worktree remove` with no mail retirement. Only the retention guard
/// calls it, after it retired the source.
// trace:STORY-1843 | ai:claude
pub fn remove_worktree_unguarded(
    repo_root: &Path,
    worktree_path: &Path,
    force: bool,
) -> Result<()> {
    let target = repo_root.join(worktree_path);
    crate::primary_checkout::refuse_primary_checkout(&target, repo_root)?;
    if !target.try_exists()? {
        return retire_missing_registration(repo_root, worktree_path);
    }
    let path_str = worktree_path.to_string_lossy();
    // trace:BUG-2760 | ai:codex
    let untracked = "status.showUntrackedFiles=normal";
    let mut args = vec!["-c", untracked, "worktree", "remove"];
    // `--` below keeps a dash-led path a path. trace:BUG-1622 | ai:claude
    if force {
        args.push("--force");
    }
    args.push("--");
    args.push(&path_str);
    let result = git(repo_root, &args)?;
    if !result.success {
        anyhow::bail!(
            "failed to remove worktree {}: {}",
            worktree_path.display(),
            result.stderr
        );
    }
    // trace:TASK-1543: do not run repo-wide `git worktree prune` here;
    // `git worktree remove` already removed this worktree, and a prune would
    // clear another session's temporarily unavailable worktree registration.
    Ok(())
}

/// Check if the remote is reachable (can we push/pull?).
pub fn is_remote_reachable(repo: &Path, remote: &str) -> bool {
    remote_git(repo, remote, &["ls-remote", "--exit-code", remote])
        .map(|r| r.success)
        .unwrap_or(false)
}

/// True when the repo has the given remote configured. Doesn't check
/// reachability — that's `is_remote_reachable`. Useful for "should we
/// even attempt a push?" decisions where unreachable-but-configured is
/// still a useful signal. trace:BUG-23 | ai:claude
/// The configured URL of `remote`, or None when it isn't configured.
///
/// Same probe as [`has_remote`], but keeps the value — callers pre-filling
/// metadata want the URL, not just its existence.
// trace:STORY-781 | ai:claude
pub fn remote_url(repo: &Path, remote: &str) -> Option<String> {
    // trace:BUG-1622 | ai:claude
    let r = git(repo, &["remote", "get-url", "--end-of-options", remote]).ok()?;
    if !r.success {
        return None;
    }
    let url = r.stdout.trim().to_string();
    Some(url).filter(|s| !s.is_empty())
}

pub fn has_remote(repo: &Path, remote: &str) -> bool {
    // trace:BUG-1622 | ai:claude
    git(repo, &["remote", "get-url", "--end-of-options", remote])
        .map(|r| r.success)
        .unwrap_or(false)
}

/// [`has_remote`] that tells "git answered: no such remote" (`Ok(false)`)
/// apart from "git could not answer" (`Err`): a spawn failure, a refusal
/// (host git never runs in a seat clone, BUG-2169), or any other error. A
/// caller that would take a local-only path on `false` must not take it on a
/// lookup failure.
// trace:TASK-2350 | ai:claude
pub fn probe_remote(repo: &Path, remote: &str) -> Result<bool> {
    let r = git_with_env(
        repo,
        &["remote", "get-url", "--end-of-options", remote],
        &[("LC_ALL", "C"), ("LANGUAGE", "C")],
    )?;
    if r.success {
        return Ok(true);
    }
    if r.stderr.contains("No such remote") {
        return Ok(false);
    }
    anyhow::bail!(
        "`git remote get-url {remote}` failed in {}: {}",
        repo.display(),
        r.stderr.trim()
    )
}

/// True when the remote has NO branch heads yet — i.e. a brand-new/empty
/// remote, the "push-to-create" state. Implemented via `git ls-remote --heads
/// <remote>`: an empty stdout (with a successful exit) means no heads. Returns
/// false on any git error (offline, unreachable) so callers treat
/// "can't tell" as "not known-empty" and don't take empty-origin-only paths.
/// trace:TASK-844 | ai:claude
pub fn remote_has_no_heads(repo: &Path, remote: &str) -> bool {
    // trace:BUG-1622 | ai:claude
    match remote_git(
        repo,
        remote,
        &["ls-remote", "--heads", "--end-of-options", remote],
    ) {
        Ok(r) if r.success => r.stdout.trim().is_empty(),
        _ => false,
    }
}

/// Check whether `<remote>/<branch>` exists on the remote, without fetching.
/// Returns false on any git error (offline, unreachable remote, etc.) so
/// callers can treat absence and unreachability the same.
/// trace:EPIC-1-052 Phase 4 | ai:claude
pub fn remote_branch_exists(repo: &Path, remote: &str, branch: &str) -> bool {
    remote_git(
        repo,
        remote,
        &[
            "ls-remote",
            "--exit-code",
            // trace:BUG-1622 | ai:claude
            "--end-of-options",
            remote,
            &format!("refs/heads/{}", branch),
        ],
    )
    .map(|r| r.success)
    .unwrap_or(false)
}

/// A branch absence used to skip a pull must be confirmed by a successful
/// remote query. Offline and unreadable remotes remain errors.
// trace:BUG-2490 | ai:codex
pub fn probe_remote_branch(repo: &Path, remote: &str, branch: &str) -> Result<bool> {
    Ok(remote_branch_head_sha_checked(repo, remote, branch)?.is_some())
}

/// A single fallible query distinguishes an absent branch from a failed probe.
// trace:BUG-2565 | ai:codex
pub fn remote_branch_head_sha_checked(
    repo: &Path,
    remote: &str,
    branch: &str,
) -> Result<Option<String>> {
    let result = remote_git(
        repo,
        remote,
        &[
            "ls-remote",
            "--heads",
            "--end-of-options",
            remote,
            &format!("refs/heads/{branch}"),
        ],
    )?;
    anyhow::ensure!(
        result.success,
        "cannot inspect remote branch {remote}/{branch}: {}",
        result.stderr.trim()
    );
    // ls-remote also matches suffixes at slash boundaries. trace:BUG-3115 | ai:codex
    let expected = format!("refs/heads/{branch}");
    let mut head = None;
    for row in result.stdout.lines() {
        let (sha, reference) = row.split_once('\t').unwrap_or_default();
        anyhow::ensure!(
            (sha.len() == 40 || sha.len() == 64)
                && sha.bytes().all(|b| b.is_ascii_hexdigit())
                && reference.starts_with("refs/heads/")
                && reference.len() > "refs/heads/".len()
                && !reference.bytes().any(|byte| byte <= b' '),
            "invalid remote branch response for {remote}/{branch}"
        );
        if reference == expected {
            anyhow::ensure!(
                head.is_none(),
                "invalid remote branch response for {remote}/{branch}"
            );
            head = Some(sha.to_owned());
        }
    }
    Ok(head)
}

/// Resolve `<remote>/<branch>`'s head SHA via a single `git ls-remote` query,
/// WITHOUT fetching any objects. One cheap network round-trip (refs only, no
/// object transfer) — the building block for "is my local store already current
/// with the remote?" decisions that can skip a full `pull --rebase`.
///
/// Returns `Some(sha)` on success, `None` on any git error (offline,
/// unreachable remote, branch absent) so callers can treat "can't tell" as
/// "fall back to the heavier path".
// trace:TASK-857 | ai:claude
pub fn remote_branch_head_sha(repo: &Path, remote: &str, branch: &str) -> Option<String> {
    remote_branch_head_sha_checked(repo, remote, branch)
        .ok()
        .flatten()
}

/// List the git remotes configured for this repo (`git remote`), one name
/// per line in git's own order. Returns an empty Vec on any git error so
/// callers treat "can't tell" as "no remotes". Excludes nothing — the caller
/// decides which remotes (e.g. an `all` fan-out pseudo-remote) to skip.
// trace:TASK-1095 | ai:claude
pub fn list_remotes(repo: &Path) -> Vec<String> {
    match git(repo, &["remote"]) {
        Ok(r) if r.success => r
            .stdout
            .lines()
            .map(str::trim)
            .filter(|l| !l.is_empty())
            .map(str::to_string)
            .collect(),
        _ => Vec::new(),
    }
}

/// Count how far `left` is ahead of and behind `right` via
/// `git rev-list --left-right --count <left>...<right>`. Returns
/// `(ahead, behind)` where `ahead` = commits reachable from `left` but not
/// `right`, and `behind` = the reverse. Both refs must resolve locally
/// (e.g. `main` and `origin/main`, or two remote-tracking refs); returns
/// `None` if either is missing or git errors, so a caller can degrade to a
/// SHA-equality check.
// trace:TASK-1095 | ai:claude
pub fn ahead_behind(repo: &Path, left: &str, right: &str) -> Option<(u32, u32)> {
    let r = git(
        repo,
        &[
            "rev-list",
            "--left-right",
            "--count",
            // trace:BUG-1622 | ai:claude
            "--end-of-options",
            &format!("{left}...{right}"),
        ],
    )
    .ok()?;
    if !r.success {
        return None;
    }
    let mut it = r.stdout.split_whitespace();
    let ahead = it.next()?.parse::<u32>().ok()?;
    let behind = it.next()?.parse::<u32>().ok()?;
    Some((ahead, behind))
}

/// Fetch a single branch from a remote into a local tracking branch.
/// Equivalent to `git fetch <remote> <branch>:<branch>` — creates the
/// local branch if missing, fast-forwards otherwise.
/// trace:EPIC-1-052 Phase 4 | ai:claude
pub fn fetch_branch_into_local(repo: &Path, remote: &str, branch: &str) -> Result<()> {
    let refspec = format!("{}:{}", branch, branch);
    // `--end-of-options` keeps a dash-led remote or branch from reading as
    // an option. trace:BUG-1622 | ai:claude
    let result = remote_git(
        repo,
        remote,
        &["fetch", "--end-of-options", remote, &refspec],
    )?;
    if !result.success {
        anyhow::bail!("git fetch {} {} failed: {}", remote, refspec, result.stderr);
    }
    Ok(())
}

/// True when a local branch with this exact name exists.
/// trace:BUG-559 | ai:claude
pub fn local_branch_exists(repo: &Path, branch: &str) -> bool {
    git(
        repo,
        &[
            "rev-parse",
            "--verify",
            "--quiet",
            &format!("refs/heads/{branch}"),
        ],
    )
    .map(|r| r.success)
    .unwrap_or(false)
}

/// Check out an existing branch (`git checkout <branch>`). Fails if the branch
/// doesn't exist or the working tree can't be switched.
/// trace:BUG-559 | ai:claude
pub fn checkout_branch(repo: &Path, branch: &str) -> Result<()> {
    // A dash-led branch would read as an option. trace:BUG-1622 | ai:claude
    if branch.trim_start().starts_with('-') {
        anyhow::bail!("refusing to check out `{branch}`: a branch name cannot start with `-`");
    }
    // `git checkout` has no `--end-of-options` support on git 2.43; the
    // trailing `--` pins the name as a branch rather than a pathspec.
    let result = git(repo, &["checkout", branch, "--"])?;
    if !result.success {
        anyhow::bail!("git checkout {} failed: {}", branch, result.stderr);
    }
    Ok(())
}

/// Detach HEAD at the current commit (`git checkout --detach`). Frees whatever
/// branch was checked out so a fetch can write into that branch ref. Used by
/// the fresh-clone auto-attach recovery when `aida-store` is the checked-out
/// branch (the GitLab default-branch quirk) and no code branch is available to
/// switch to. trace:BUG-559 | ai:claude
pub fn detach_head(repo: &Path) -> Result<()> {
    let result = git(repo, &["checkout", "--detach"])?;
    if !result.success {
        anyhow::bail!("git checkout --detach failed: {}", result.stderr);
    }
    Ok(())
}

// ── Store git-object self-maintenance (TASK-1033) ───────────────────────────
//
// A heavy drive (dozens of `aida edit` store commits, PR merges, worktree
// create/teardown) accumulates thousands of loose objects in the SHARED object
// store. That bloat sat BELOW git's `gc.auto` default (6700) so git never
// auto-repacked — yet it slowed every targeted store commit (BUG-634's
// sub-second path) to ~4s. A single `git gc` cut it back. The fix is to make
// AIDA self-maintain the store's git: lower `gc.auto` so git repacks far
// sooner, and run a cheap `git gc --auto` at existing sync chokepoints.
// trace:TASK-1033 | ai:claude
//
// BUG-663 follow-up: lowering `gc.auto` to 500 made git's implicit `gc --auto`
// inside `git commit` fire ~13x more often, and on the 15k-commit store each
// repack is multi-second — running INLINE on the write path it spiked
// `aida add`/`edit` to 6-16s (telemetry). The threshold stays (bloat
// prevention); the fix is to also set `gc.autoDetach = true` on the store so
// the repack forks to the background and the write returns immediately.
// trace:BUG-663 | ai:claude

/// The lowered `gc.auto` threshold AIDA sets on the orphan-store repo so git
/// auto-repacks the shared object store long before its 6700-loose-object
/// default — keeping targeted store commits sub-second after a heavy drive.
/// Override with `AIDA_STORE_GC_AUTO`.
pub const STORE_GC_AUTO_DEFAULT: u32 = 500;

/// Resolve the `gc.auto` threshold to set on the store from an optional
/// override (the `AIDA_STORE_GC_AUTO` value). Pure — unit-testable without git.
///
/// - unset / empty -> the [`STORE_GC_AUTO_DEFAULT`].
/// - `off` / `disabled` / `none` / `0` -> `None` (leave git's default; disables
///   AIDA's self-maintenance).
/// - a positive integer -> that threshold.
/// - anything unparseable -> the default (never silently disable on garbage).
// trace:TASK-1033 | ai:claude
pub fn resolve_store_gc_auto(override_val: Option<&str>) -> Option<u32> {
    let Some(raw) = override_val.map(str::trim).filter(|s| !s.is_empty()) else {
        return Some(STORE_GC_AUTO_DEFAULT);
    };
    if raw.eq_ignore_ascii_case("off")
        || raw.eq_ignore_ascii_case("disabled")
        || raw.eq_ignore_ascii_case("none")
    {
        return None;
    }
    match raw.parse::<u32>() {
        Ok(0) => None,                         // explicit 0 = git's "disable auto-gc"
        Ok(n) => Some(n),                      // honour an explicit threshold
        Err(_) => Some(STORE_GC_AUTO_DEFAULT), // ignore garbage, stay self-maintaining
    }
}

/// Set `gc.auto = <threshold>` AND `gc.autoDetach = true` on the store repo
/// (writes the shared common config a linked worktree points at). The two
/// always travel together: lowering `gc.auto` (TASK-1033) makes git's implicit
/// `gc --auto` inside `git commit` fire ~13x more often, and on a 15k-commit
/// store each repack is multi-second — so without autoDetach the repack runs
/// INLINE on the write path and spikes `aida add`/`edit` to 6-16s when a write
/// crosses the loose-object line (BUG-663). With `gc.autoDetach = true` (git's
/// default since 2.0, but set explicitly so the store carries it regardless of
/// the user's global config), git forks the repack and `git commit` returns
/// immediately — the write never blocks on gc. Best-effort + idempotent:
/// re-setting the same values is a no-op, and a failed `git config` is
/// swallowed (returns `false`) — a maintenance knob must never break the store.
// trace:TASK-1033 trace:BUG-663 | ai:claude
pub fn configure_store_gc_auto(repo: &Path, threshold: u32) -> bool {
    // trace:BUG-2211 | ai:claude
    let auto_ok = git_config_writer(repo, &["config", "gc.auto", &threshold.to_string()])
        .map(|r| r.success)
        .unwrap_or(false);
    let detach_ok = git_config_writer(repo, &["config", "gc.autoDetach", "true"])
        .map(|r| r.success)
        .unwrap_or(false);
    auto_ok && detach_ok
}

/// Apply AIDA's lowered `gc.auto` to the store repo, honouring the
/// `AIDA_STORE_GC_AUTO` override. Best-effort + idempotent — safe to call on
/// every worktree attach and sync.
// trace:TASK-1033 | ai:claude
pub fn apply_store_gc_auto_from_env(repo: &Path) {
    let override_val = std::env::var("AIDA_STORE_GC_AUTO").ok();
    if let Some(threshold) = resolve_store_gc_auto(override_val.as_deref()) {
        // trace:TASK-1981 | ai:agy
        let _ =
            crate::db::with_store_write_lock(repo, || Ok(configure_store_gc_auto(repo, threshold)));
    }
}

const KEEP_WORKTREES: &str = "gc.worktreePruneExpire=never";

/// Run `git gc --auto` on the store repo — a cheap no-op unless the (lowered)
/// `gc.auto` threshold is exceeded, in which case git repacks loose objects.
/// Best-effort: failures are swallowed.
// trace:TASK-1033 | ai:claude
pub fn gc_auto(repo: &Path) -> bool {
    // Maintenance uses Git's own locks and must not occupy AIDA's writer
    // window. An explicit GC observes Git's configured gc.auto.
    // trace:TASK-1981 | ai:codex
    run_automatic_store_gc(repo, false).unwrap_or(false)
}

// trace:BUG-2870 | ai:codex
fn run_automatic_store_gc(repo: &Path, configure: bool) -> Result<bool> {
    let env = crate::exec_context::Environment::capture();
    if crate::db::any_store_write_lock_held()
        || resolve_store_gc_auto(env.var("AIDA_STORE_GC_AUTO").ok()).is_none()
    {
        return Ok(false);
    }
    #[cfg(feature = "native")]
    let lock = try_store_repack_lock()?.context("store repack lock is busy")?;
    #[cfg(feature = "native")]
    let guard = Some(&lock);
    #[cfg(not(feature = "native"))]
    let guard = None;
    let dir = crate::store_hooks::git_common_dir(repo).context("missing common Git directory")?;
    let path = dir.join(STORE_GC_ATTEMPT);
    if configure {
        apply_store_gc_auto_from_env(repo);
    }
    let now = chrono::Utc::now();
    if read_store_gc_attempt(&path).is_some_and(|attempt| {
        attempt.at <= now && now - attempt.at < chrono::TimeDelta::minutes(30)
    }) {
        return Ok(false);
    }
    let mut attempt = StoreGcAttempt {
        counts: count_objects(repo),
        at: chrono::Utc::now(),
        failed: false,
    };
    crate::fs_atomic::write_atomic(&path, serde_json::to_vec(&attempt)?)?;
    attempt.failed = !store_gc(repo, "--auto", guard)?.success;
    if attempt.failed {
        crate::fs_atomic::write_atomic(&path, serde_json::to_vec(&attempt)?)?;
    }
    Ok(!attempt.failed)
}

/// Apply the store's automatic GC settings and run bounded, best-effort GC
/// after sync releases the writer lock.
// trace:BUG-2686 | ai:codex
pub fn opportunistic_store_gc(repo: &Path) {
    let _ = run_automatic_store_gc(repo, true);
}

#[derive(serde::Serialize, serde::Deserialize)]
pub struct StoreGcAttempt {
    pub at: chrono::DateTime<chrono::Utc>,
    pub failed: bool,
    pub counts: Option<StoreObjectCounts>,
}

const STORE_GC_ATTEMPT: &str = "aida-store-gc-attempt.json";
#[cfg(unix)]
fn read_store_gc_attempt(path: &Path) -> Option<StoreGcAttempt> {
    use std::io::Read;
    use std::os::unix::fs::OpenOptionsExt;
    let file = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
        .ok()?;
    let meta = file.metadata().ok()?;
    if !meta.is_file() || meta.len() > 1024 {
        return None;
    }
    let mut bytes = Vec::new();
    file.take(1025).read_to_end(&mut bytes).ok()?;
    if bytes.len() > 1024 {
        return None;
    }
    serde_json::from_slice(&bytes).ok()
}

#[cfg(not(unix))]
fn read_store_gc_attempt(_: &Path) -> Option<StoreGcAttempt> {
    None
}

pub fn last_store_gc_attempt(repo: &Path) -> Option<StoreGcAttempt> {
    read_store_gc_attempt(&crate::store_hooks::git_common_dir(repo)?.join(STORE_GC_ATTEMPT))
}

/// Loose + packed object counts for a repo, parsed from `git count-objects -v`.
/// Works regardless of worktree layout (the linked store worktree shares the
/// common object dir).
// trace:STORY-733 | ai:claude
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct StoreObjectCounts {
    /// Loose (unpacked) objects — the `count:` field.
    pub loose: usize,
    /// Number of pack files — the `packs:` field.
    pub packs: usize,
    /// Objects already inside packs — the `in-pack:` field.
    pub in_pack: usize,
}

/// Read `git count-objects -v` and parse the loose/pack/in-pack counts. Returns
/// `None` if git is unavailable or the command fails.
// trace:STORY-733 | ai:claude
pub fn count_objects(repo: &Path) -> Option<StoreObjectCounts> {
    let out = git(repo, &["count-objects", "-v"]).ok()?;
    if !out.success {
        return None;
    }
    let field = |key: &str| -> Option<usize> {
        out.stdout.lines().find_map(|l| {
            l.strip_prefix(key)
                .map(str::trim)
                .and_then(|v| v.parse::<usize>().ok())
        })
    };
    Some(StoreObjectCounts {
        loose: field("count:").unwrap_or(0),
        packs: field("packs:").unwrap_or(0),
        in_pack: field("in-pack:").unwrap_or(0),
    })
}

/// Run a deep `git gc --aggressive` on the store repo — consolidates the full
/// commit history and any accumulated packs into efficient packs. Expensive
/// (recomputes deltas), so this is the on-demand / occasional path, not the
/// per-write one. Safe + non-destructive: rewrites nothing, so `aida history`
/// is unaffected. Returns the [`GitResult`] (caller decides how loud to be).
// trace:STORY-733 | ai:claude
pub fn gc_aggressive(repo: &Path) -> Result<GitResult> {
    // trace:TASK-1981 | ai:codex
    anyhow::ensure!(
        !crate::db::any_store_write_lock_held(),
        "store GC must run outside the store writer transaction"
    );
    store_gc(repo, "--aggressive", None)
}

// trace:BUG-2686 | ai:codex
#[cfg(feature = "native")]
pub fn try_store_repack_lock() -> Result<Option<std::fs::File>> {
    use fs2::FileExt;

    let state = crate::home::home_dir()
        .filter(|path| path.is_absolute())
        .context("cannot resolve absolute host home for store GC")?
        .join(".aida");
    std::fs::create_dir_all(&state)?;
    let lock = std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(false)
        .open(state.join("store-repack.lock"))?;
    match lock.try_lock_exclusive() {
        Ok(()) => Ok(Some(lock)),
        Err(err) if crate::file_lock::is_lock_contended(&err) => Ok(None),
        Err(err) => Err(err.into()),
    }
}

fn store_gc(repo: &Path, mode: &str, _auto_lock: Option<&std::fs::File>) -> Result<GitResult> {
    let environment = crate::exec_context::Environment::capture();
    let path = repo
        .parent()
        .context("store has no project root")?
        .join(".aida/config.toml");
    let config: StoreGcProject = match std::fs::read_to_string(&path) {
        Ok(text) => toml::from_str(&text).with_context(|| format!("invalid {}", path.display()))?,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => StoreGcProject::default(),
        Err(err) => return Err(err).with_context(|| format!("reading {}", path.display())),
    };
    let (window, threads) = config.store.gc.effective_limits(&environment);
    let bytes = repo_pack_limit(repo, "pack.windowMemory", u64::from(window) << 20)?;
    let window = if bytes % (1 << 20) == 0 {
        format!("{}m", bytes >> 20)
    } else {
        bytes.to_string()
    };
    let threads = repo_pack_limit(repo, "pack.threads", u64::from(threads))?;
    #[allow(unused_mut)]
    let mut command = host_git_command(repo);
    #[cfg(target_os = "linux")]
    crate::launch_policy::configure_store_gc_child(&mut command, _auto_lock);
    run_git_result(
        command,
        &[
            "-c",
            KEEP_WORKTREES,
            "-c",
            "pack.window=10",
            "-c",
            "pack.depth=50",
            "-c",
            "gc.aggressiveWindow=10",
            "-c",
            "gc.aggressiveDepth=50",
            "-c",
            &format!("pack.windowMemory={window}"),
            "-c",
            &format!("pack.threads={threads}"),
            "gc",
            mode,
        ],
        &[],
    )
}

#[derive(Default, serde::Deserialize)]
struct StoreGcProject {
    #[serde(default)]
    store: StoreGcTable,
}

#[derive(Default, serde::Deserialize)]
struct StoreGcTable {
    #[serde(default)]
    gc: StoreGcSettings,
}

#[derive(Default, serde::Deserialize)]
struct StoreGcSettings {
    window_memory_mib: Option<std::num::NonZeroU32>,
    threads: Option<std::num::NonZeroU32>,
}

// Worktree configuration may lower these host ceilings. Git applies the
// window memory limit per packing thread.
// trace:TASK-3698 | ai:codex
const STORE_GC_MAX_WINDOW_MIB: u32 = 512;
const STORE_GC_MAX_THREADS: u32 = 2;

impl StoreGcSettings {
    fn effective_limits(&self, environment: &crate::exec_context::Environment) -> (u32, u32) {
        let window = self
            .window_memory_mib
            .map_or(STORE_GC_MAX_WINDOW_MIB, |value| {
                value.get().min(STORE_GC_MAX_WINDOW_MIB)
            });
        let threads = self.threads.map_or(STORE_GC_MAX_THREADS, |value| {
            value.get().min(STORE_GC_MAX_THREADS)
        });
        (
            store_gc_limit(environment, "AIDA_STORE_GC_WINDOW_MIB", window),
            store_gc_limit(environment, "AIDA_STORE_GC_THREADS", threads),
        )
    }
}

fn repo_pack_limit(repo: &Path, key: &str, limit: u64) -> Result<u64> {
    let result = git(repo, &["config", "--int", "--get", key])?;
    if result.code == Some(1) {
        return Ok(limit);
    }
    anyhow::ensure!(result.success, "reading {key}: {}", result.stderr);
    let value: u64 = result
        .stdout
        .parse()
        .with_context(|| format!("invalid {key}"))?;
    // Git uses zero for unlimited memory or automatic thread selection.
    Ok(if value == 0 { limit } else { limit.min(value) })
}

#[cfg(test)]
mod store_gc_tests;

fn store_gc_limit(environment: &crate::exec_context::Environment, key: &str, ceiling: u32) -> u32 {
    environment
        .var(key)
        .ok()
        .and_then(|value| value.trim().parse().ok())
        .filter(|&value| (1..=ceiling).contains(&value))
        .unwrap_or(ceiling)
}

/// Outcome of squashing the orphan store branch to a single snapshot commit.
// trace:STORY-733 | ai:claude
#[derive(Debug, Clone)]
pub struct SquashOutcome {
    /// The branch ref that preserves the full pre-squash history (the
    /// recovery / `aida history` horizon). Force-pushable for cross-clone
    /// recovery; deletable once the truncation is accepted everywhere.
    pub backup_ref: String,
    /// HEAD before the rewrite (tip of `backup_ref`).
    pub old_head: String,
    /// The new single root snapshot commit the branch now points at.
    pub snapshot_sha: String,
}

/// Squash an orphan store branch to a single snapshot commit. **DESTRUCTIVE**
/// to local history — the caller MUST have explicit confirmation before calling
/// this, and is responsible for the coordinated force-push (this NEVER pushes).
///
/// Order is safety-critical: the backup ref is created and verified to point at
/// the current HEAD *before* any history rewrite. If the backup cannot be
/// created (e.g. the ref name already exists), this bails with HEAD untouched —
/// so a failure can never leave the store rewritten without a recovery handle.
///
/// The snapshot commit carries the current tree verbatim (no working-tree
/// change), so the cache and every YAML are byte-identical after the squash;
/// only the commit *history* collapses. The pre-squash history stays reachable
/// via `backup_ref`, which is the preserved horizon for `aida history events`
/// and the recovery point if the force-push needs to be undone.
// trace:STORY-733 | ai:claude
pub fn squash_orphan_to_snapshot(
    repo: &Path,
    message: &str,
    backup_ref: &str,
) -> Result<SquashOutcome> {
    // trace:TASK-1930 | ai:agy
    crate::db::with_store_write_lock(repo, || {
        let head = git(repo, &["rev-parse", "HEAD"])?;
        if !head.success {
            anyhow::bail!("cannot resolve store HEAD: {}", head.stderr);
        }
        let old_head = head.stdout.clone();

        // ── Guard: create + verify the backup BEFORE any rewrite ──
        let backup = git(repo, &["branch", backup_ref, &old_head])?;
        if !backup.success {
            anyhow::bail!(
                "refusing to squash: could not create backup ref '{}' ({}) — \
                 no history was rewritten",
                backup_ref,
                backup.stderr
            );
        }
        let verify = git(repo, &["rev-parse", &format!("refs/heads/{backup_ref}")])?;
        if !verify.success || verify.stdout != old_head {
            anyhow::bail!(
                "refusing to squash: backup ref '{}' did not record HEAD — \
                 no history was rewritten",
                backup_ref
            );
        }

        // ── Build a fresh root commit carrying the current tree ──
        let tree = git(repo, &["rev-parse", "HEAD^{tree}"])?;
        if !tree.success {
            anyhow::bail!("cannot resolve store tree: {}", tree.stderr);
        }
        let snapshot = git(repo, &["commit-tree", &tree.stdout, "-m", message])?;
        if !snapshot.success {
            anyhow::bail!("commit-tree failed: {}", snapshot.stderr);
        }
        let snapshot_sha = snapshot.stdout.clone();

        // Move the checked-out branch to the snapshot, keeping tree + index intact.
        let reset = git(repo, &["reset", "--soft", &snapshot_sha])?;
        if !reset.success {
            anyhow::bail!("reset --soft to snapshot failed: {}", reset.stderr);
        }

        Ok(SquashOutcome {
            backup_ref: backup_ref.to_string(),
            old_head,
            snapshot_sha,
        })
    })
}

/// Get a git config value (checks local, then global).
pub fn git_config_get(key: &str) -> Result<String> {
    let output = Command::new("git").args(["config", key]).output()?;
    if output.status.success() {
        Ok(String::from_utf8_lossy(&output.stdout).trim().to_string())
    } else {
        anyhow::bail!("git config {} not set", key)
    }
}

/// Configure user name and email for commits (repo-local, not global).
pub fn configure_user(repo: &Path, name: &str, email: &str) -> Result<()> {
    git(repo, &["config", "user.name", name])?;
    git(repo, &["config", "user.email", email])?;
    Ok(())
}

// ---------------------------------------------------------------------------
// Node Registration CAS Loop
// ---------------------------------------------------------------------------

/// Maximum retries for the CAS push loop.
const MAX_CAS_RETRIES: u32 = 10;

/// Register a new node in the aida registry via git CAS push loop.
///
/// This is the core distributed identity mechanism:
/// 1. Pull latest from remote
/// 2. Read node_counter, claim the next ID
/// 3. Write updated counter + registry entry
/// 4. Commit and push
/// 5. If push rejected (someone else registered first), pull and retry
///
/// Returns the assigned node_id on success.
pub fn register_node(aida_repo: &Path, user_id: u32, hostname: &str) -> Result<String> {
    register_node_with_email(aida_repo, user_id, hostname, None)
}

/// BUG-715: opt-in machine-identity redaction. A work machine that must not
/// leak its corporate email/hostname into the (public-mirrored) store sets
/// `[node] public_email` / `public_hostname` in `~/.aida/config.toml`. Node
/// registration and block allocation then persist the public alias instead of
/// the raw system identity, so the recurring "raw employer content in the
/// store" leak (see BUG-715) never lands. Returns the `(hostname, email)` to
/// write — the public values when configured; the hostname falls back to raw,
/// but the email falls back to a non-identifying placeholder (never the raw
/// system email) so it is safe-by-default without an explicit opt-in (BUG-724).
// trace:BUG-715 trace:BUG-724 | ai:claude
pub fn redacted_identity(raw_hostname: &str, raw_email: Option<&str>) -> (String, Option<String>) {
    let (public_hostname, public_email) = read_public_identity();
    apply_identity_redaction(
        raw_hostname,
        raw_email,
        public_hostname.as_deref(),
        public_email.as_deref(),
    )
}

/// Pure core of [`redacted_identity`]: substitute the configured public values
/// when present, else pass the raw values through. Kept pure so the
/// substitution contract is unit-testable without touching `~/.aida`.
// trace:BUG-715 | ai:claude
pub fn apply_identity_redaction(
    raw_hostname: &str,
    raw_email: Option<&str>,
    public_hostname: Option<&str>,
    public_email: Option<&str>,
) -> (String, Option<String>) {
    let hostname = public_hostname.unwrap_or(raw_hostname).to_string();
    // BUG-724: safe-by-default. The raw git email is written ONLY when the
    // operator explicitly opts in to publishing it via `[node] public_email`.
    // When a raw email exists but no public alias is set, write a non-identifying
    // placeholder — never the raw system email — so a work box cannot leak a
    // corporate address into a (public) store just because redaction was never
    // turned on. No email stays no email (nothing invented).
    let email = match (public_email, raw_email) {
        (Some(public), _) => Some(public.to_string()),
        (None, Some(_raw)) => Some(REDACTED_EMAIL_PLACEHOLDER.to_string()),
        (None, None) => None,
    };
    (hostname, email)
}

/// The non-identifying email written when `[node] public_email` is not set —
/// the safe-by-default value so raw system emails never reach the store unless
/// the operator explicitly opts in.
// trace:BUG-724 | ai:claude
pub const REDACTED_EMAIL_PLACEHOLDER: &str = "redacted@node.invalid";

/// Read `[node] public_hostname` / `public_email` from the machine-global
/// `~/.aida/config.toml` (honoring `AIDA_TEST_HOME` for tests). Returns
/// `(None, None)` when the file/keys are absent — redaction is strictly
/// opt-in. Home resolution delegates to [`crate::home::home_dir`], which
/// checks the environment before its platform-specific fallback.
// trace:BUG-715 | ai:claude
fn read_public_identity() -> (Option<String>, Option<String>) {
    // trace:TASK-1513 | ai:claude
    let home = std::env::var_os("AIDA_TEST_HOME")
        .filter(|v| !v.is_empty())
        .map(std::path::PathBuf::from)
        .or_else(crate::home::home_dir);
    let Some(home) = home else {
        return (None, None);
    };
    let path = home.join(".aida").join("config.toml");
    // TASK-346: read_atomic (not bare fs::read_to_string) on a concurrent config
    // path — retries the Windows transient-open race. Enforced by the
    // fs_atomic guard test. trace:BUG-715 | ai:claude
    let Ok(text) = crate::read_atomic(&path) else {
        return (None, None);
    };
    let Ok(value) = text.parse::<toml::Value>() else {
        return (None, None);
    };
    let node = value.get("node");
    let get = |key: &str| {
        node.and_then(|n| n.get(key))
            .and_then(|v| v.as_str())
            .map(str::to_string)
            .filter(|s| !s.is_empty())
    };
    (get("public_hostname"), get("public_email"))
}

/// Public read of the configured redaction identity — `[node] public_hostname`
/// / `public_email` from `~/.aida/config.toml`. `(None, None)` when redaction is
/// not configured (it is strictly opt-in). Lets the `store-scrub` doctor check
/// and the `store scrub-preview` command see the same alias the write path uses.
// trace:TASK-1122 | ai:claude
pub fn public_identity() -> (Option<String>, Option<String>) {
    read_public_identity()
}

/// TASK-1122 store-scrub detection core: given the raw system identity, the
/// configured public alias, and a blob of store text, return the raw values
/// that LEAKED — i.e. appear verbatim in the store even though a public alias is
/// configured to replace them (a leak that landed before redaction was turned
/// on). Pure, so it is unit-testable without touching the store or `~/.aida`. A
/// raw value with no configured alias, or one equal to its alias, is never a
/// leak.
// trace:TASK-1122 | ai:claude
pub fn detect_identity_leaks(
    store_text: &str,
    raw_hostname: Option<&str>,
    raw_email: Option<&str>,
    public_hostname: Option<&str>,
    public_email: Option<&str>,
) -> Vec<String> {
    let mut leaks = Vec::new();
    let mut check = |raw: Option<&str>, public: Option<&str>, label: &str| {
        if let (Some(raw), Some(public)) = (raw, public) {
            if !raw.is_empty() && raw != public && store_text.contains(raw) {
                leaks.push(format!(
                    "{label} `{raw}` (configured to redact to `{public}`)"
                ));
            }
        }
    };
    check(raw_hostname, public_hostname, "hostname");
    check(raw_email, public_email, "email");
    leaks
}

/// Register a node and capture the user's email at registration time.
/// trace:EPIC-1-052 | ai:claude
pub fn register_node_with_email(
    aida_repo: &Path,
    user_id: u32,
    hostname: &str,
    email: Option<String>,
) -> Result<String> {
    register_node_full(aida_repo, None, user_id, hostname, email)
}

/// Identity captured at node registration time for the STORY-652 friendly
/// name + owner fields. `user` is the registering shell's `current_user_id()`
/// string (threaded down from aida-cli rather than read from the environment
/// here, so aida-core stays free of CLI identity resolution); `name` is the
/// caller-provided friendly name, or None to let the registry compute the
/// `<host>-<user>-<seq>` default. trace:STORY-652 | ai:claude
#[derive(Debug, Clone, Default)]
pub struct NodeIdentity {
    /// Caller-provided friendly node name (None → computed default).
    pub name: Option<String>,
    /// The owner's `current_user_id()` string captured at registration.
    pub user: Option<String>,
}

/// Probe whether a candidate node id is in use, and if so return the next
/// free id formed by suffixing the requested base with `2`, `3`, … This is
/// the read half of STORY-42's auto-suffix UX: callers (e.g., `aida node
/// acquire --id JM`) should call this first and then either accept the
/// suggestion or prompt the user before invoking [`register_node_full`].
///
/// Pulls the latest registry state from `origin` first when the remote is
/// reachable; falls back to the local state otherwise. The returned
/// suggestion is best-effort — between this probe and the CAS push another
/// node may grab the suggested id, in which case `register_node_full` will
/// fail and the caller can retry.
/// trace:STORY-42 | ai:claude
pub fn suggest_free_node_id(aida_repo: &Path, requested: &str) -> Result<NodeIdProbe> {
    use crate::node::{BlockRegistry, NodeRegistry};

    let registry_dir = aida_repo.join("registry");
    let registry_path = registry_dir.join("nodes.toml");
    let blocks_path = registry_dir.join("blocks.yaml");

    crate::db::with_store_write_lock(aida_repo, || {
        if let Ok(branch) = current_branch(aida_repo) {
            // Offline stays best-effort; a refused sync stops the probe.
            // trace:BUG-2017 | ai:claude
            if let Err(e) = pull_rebase(aida_repo, "origin", &branch) {
                if is_sync_refusal(&e) || is_dirty_store_refusal(&e) {
                    return Err(e);
                }
            }
        }

        let registry = NodeRegistry::load(&registry_path).unwrap_or_default();
        let blocks_in_use: std::collections::HashSet<String> = if blocks_path.exists() {
            BlockRegistry::load(&blocks_path)
                .map(|br| br.blocks.iter().map(|b| b.node_id.clone()).collect())
                .unwrap_or_default()
        } else {
            std::collections::HashSet::new()
        };

        // A node label (current or retired) also occupies the id, so the
        // auto-suffix never suggests one registration would then refuse.
        // trace:STORY-B6B1278890774EF993D2EBC327862470-078 | ai:claude
        let labels = crate::node_alias::NodeAliasMap::load(aida_repo);
        let in_use = |id: &str| {
            registry.is_registered(id)
                || blocks_in_use.contains(id)
                || labels.node_for_label(id).is_some()
        };

        if !in_use(requested) {
            return Ok(NodeIdProbe::Free);
        }
        for n in 2..u32::MAX {
            let candidate = format!("{}{}", requested, n);
            if !in_use(&candidate) {
                return Ok(NodeIdProbe::Taken {
                    suggested: candidate,
                });
            }
        }
        anyhow::bail!("could not find a free suffix for node id '{}'", requested)
    })
}

/// Result of [`suggest_free_node_id`]. trace:STORY-42 | ai:claude
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NodeIdProbe {
    /// The requested id is free — caller can register it directly.
    Free,
    /// The requested id is taken; `suggested` is the lowest-numbered
    /// `<requested><N>` that is currently free.
    Taken { suggested: String },
}

/// Register a node, optionally at a specific id.
///
/// When `requested_id` is Some(id), the CAS loop verifies the id is free;
/// if not, the call fails. When `None`, the next sequential numeric id is
/// claimed (or pre-EPIC-9 legacy ids skipped).
///
/// Node IDs became `String` in EPIC-9 / STORY-41.
/// trace:EPIC-1-052 | ai:claude
/// trace:STORY-41 | ai:claude
pub fn register_node_full(
    aida_repo: &Path,
    requested_id: Option<String>,
    user_id: u32,
    hostname: &str,
    email: Option<String>,
) -> Result<String> {
    register_node_full_identity(
        aida_repo,
        requested_id,
        user_id,
        hostname,
        email,
        NodeIdentity::default(),
    )
}

/// As [`register_node_full`] but also stamps the STORY-652 friendly `name` and
/// owner `user` string onto both the shared registry entry (nodes.toml) and the
/// local `.aida/node.toml`. trace:STORY-652 | ai:claude
pub fn register_node_full_identity(
    aida_repo: &Path,
    requested_id: Option<String>,
    user_id: u32,
    hostname: &str,
    email: Option<String>,
    identity: NodeIdentity,
) -> Result<String> {
    // trace:BUG-2017 | ai:codex — unsupported global bootstrap refuses before CAS/network.
    crate::allocation_authority::require_global(aida_repo)?;

    use crate::node::{default_node_name, BlockRegistry, NodeConfig, NodeRegistry};

    // BUG-715: redact the machine identity BEFORE it is written to nodes.toml /
    // used in the registration commit, so a work machine with `[node]
    // public_*` set never persists its raw corporate email/hostname into the
    // (public-mirrored) store. No-op unless the opt-in config is present.
    // trace:BUG-715 | ai:claude
    let (hostname_owned, email) = redacted_identity(hostname, email.as_deref());
    let hostname = hostname_owned.as_str();

    let registry_dir = aida_repo.join("registry");
    std::fs::create_dir_all(&registry_dir)?;

    let registry_path = registry_dir.join("nodes.toml");
    let blocks_path = registry_dir.join("blocks.yaml");
    let branch = current_branch(aida_repo).unwrap_or_else(|_| "main".to_string());

    // BUG-40: solo users with no origin still want their preferred node id.
    // The CAS push loop is only needed for race-resolution against other
    // clones — when there's no remote, claim locally and let the next
    // `aida push` upload the registration commit. Decided once up front so
    // every retry path agrees on the policy.
    let local_only = !has_remote(aida_repo, "origin");

    for attempt in 0..MAX_CAS_RETRIES {
        // trace:TASK-1930 | ai:agy
        let (node_id, node_name, committed_sha) = crate::db::with_store_write_lock(
            aida_repo,
            || -> Result<(String, String, Option<String>)> {
                // Step 1: Pull latest (skip on first attempt if no remote)
                if attempt > 0 && !local_only {
                    // trace:BUG-2490 | ai:codex — preserve pending changes before publication retry.
                    if let Err(e) = pull_rebase_store_retry(aida_repo, "origin", &branch) {
                        eprintln!("Warning: pull failed (attempt {}): {}", attempt, e);
                        anyhow::bail!(
                        "Cannot complete node registration: store pull failed after {} attempts. Error: {}",
                        attempt, e
                    );
                    }
                }

                // Step 2: Load registry and pick the id to claim. A node id is
                // "in use" if it appears in nodes.toml OR if it owns any entry in
                // blocks.yaml — the latter catches legacy clones that operated
                // with implicit (pre-EPIC-1-052) node ids and never registered.
                let mut registry = NodeRegistry::load(&registry_path).unwrap_or_default();
                let blocks_in_use: std::collections::HashSet<String> = if blocks_path.exists() {
                    BlockRegistry::load(&blocks_path)
                        .map(|br| br.blocks.iter().map(|b| b.node_id.clone()).collect())
                        .unwrap_or_default()
                } else {
                    std::collections::HashSet::new()
                };
                let id_in_use = |id: &str| registry.is_registered(id) || blocks_in_use.contains(id);

                let node_id: String = match requested_id.clone() {
                    Some(id) => {
                        if id_in_use(&id) {
                            anyhow::bail!(
                                "Node id {} is already taken (in nodes.toml or blocks.yaml) — \
                             pick a different id",
                                id
                            );
                        }
                        id
                    }
                    None => {
                        // Walk numeric next-id space, skipping any id that's
                        // already implied by blocks.yaml (legacy clones).
                        let mut next = registry.next_node_id();
                        while blocks_in_use.contains(&next) {
                            let n: u32 = next.parse().unwrap_or(0);
                            next = (n + 1).to_string();
                        }
                        next
                    }
                };
                // A node id equal to a node label would make TYPE-<id>-NNN name
                // two nodes. trace:STORY-B6B1278890774EF993D2EBC327862470-078 | ai:claude
                crate::node_alias::refuse_node_id_colliding_with_label(aida_repo, &node_id)?;

                // Step 3: Register the node, capturing clone_path for hijack-mark-
                // in-place support (STORY-43). The clone path is the parent of the
                // .aida-store worktree (i.e., the project root). trace:STORY-41
                let clone_path = aida_repo.parent().and_then(|p| p.canonicalize().ok());
                // STORY-652: compute the friendly name once so both nodes.toml and the
                // local node.toml agree. Owner string prefers the threaded `user`,
                // falling back to the email local-part / integer for the name slug.
                let owner_for_name = identity.user.clone().unwrap_or_else(|| {
                    email
                        .as_deref()
                        .and_then(|e| e.split_once('@').map(|(l, _)| l.to_string()))
                        .unwrap_or_else(|| user_id.to_string())
                });
                let node_name = identity
                    .name
                    .clone()
                    .filter(|n| !n.is_empty())
                    .unwrap_or_else(|| default_node_name(hostname, &owner_for_name, &node_id));
                registry.register_specific_full_named(
                    node_id.clone(),
                    user_id,
                    hostname.to_string(),
                    email.clone(),
                    clone_path,
                    Some(node_name.clone()),
                    identity.user.clone(),
                );
                registry.save(&registry_path)?;

                // Step 4: Stage, commit
                add(aida_repo, &["registry/nodes.toml"])?;

                let msg = format!(
                    "chore(registry): register node {} for user {} ({})",
                    node_id, user_id, hostname
                );
                let sha = commit_own_paths(aida_repo, &msg, &["registry/nodes.toml"])?;
                Ok((node_id, node_name, sha))
            },
        )?;

        // Step 5: Push — if rejected, pull and retry. When there's no
        // origin remote (solo first clone), skip the push entirely:
        // the registration commit lives on the local orphan branch and
        // will be uploaded when the user later adds a remote and runs
        // `aida push`. trace:BUG-40 | ai:claude
        if let Some(sha) = committed_sha.filter(|_| !local_only) {
            match push_exact(aida_repo, "origin", &sha, &branch) {
                Ok(true) => {}
                Ok(false) => {
                    // Take back our stale registration before retrying. Preserve pending edits.
                    // trace:BUG-1-069 | ai:claude
                    // trace:TASK-1981 | ai:agy
                    rollback_commit_if_head_matches(aida_repo, &sha)?;
                    eprintln!(
                        "Node registration: push rejected (attempt {}), retrying...",
                        attempt + 1
                    );
                    continue;
                }
                Err(e) => anyhow::bail!("Node registration failed: {}", e),
            }
        }
        let config = NodeConfig {
            node_id: node_id.clone(),
            user_id,
            hostname: hostname.to_string(),
            email: email.clone(),
            name: Some(node_name.clone()),
            user: identity.user.clone(),
            registered_at: chrono::Utc::now(),
        };
        let node_config_path = aida_repo.join(".aida").join("node.toml");
        config.save(&node_config_path)?;
        return Ok(node_id);
    }

    anyhow::bail!(
        "Node registration failed after {} attempts — too much contention on the registry",
        MAX_CAS_RETRIES
    );
}

/// Backfill a node entry into the shared registry WITHOUT touching the local
/// clone's identity. Unlike [`register_node_full`], this never writes
/// `.aida/node.toml` and never allocates blocks — the entry being backfilled
/// describes some *other* (typically legacy) clone, not the one running the
/// command. Used by `aida node acquire --remote-only` to formalize a clone
/// that has been operating with an implicit pre-EPIC-1-052 node id, from a
/// sibling clone, without hijacking the running clone's own identity.
///
/// `id`, `hostname`, and `email` are all required and explicit — none are
/// inferred from the local environment, since the entry is not about the
/// local clone. The same CAS push loop as [`register_node_full`] applies so
/// concurrent backfills serialize through git. Returns the registered id.
/// trace:FR-265 | ai:claude
pub fn register_node_remote_only(
    aida_repo: &Path,
    id: String,
    user_id: u32,
    hostname: &str,
    email: String,
) -> Result<String> {
    // trace:BUG-2017 | ai:codex — unsupported global bootstrap refuses before CAS/network.
    crate::allocation_authority::require_global(aida_repo)?;

    use crate::node::NodeRegistry;

    let registry_dir = aida_repo.join("registry");
    std::fs::create_dir_all(&registry_dir)?;

    let registry_path = registry_dir.join("nodes.toml");
    let branch = current_branch(aida_repo).unwrap_or_else(|_| "main".to_string());

    let local_only = !has_remote(aida_repo, "origin");

    for attempt in 0..MAX_CAS_RETRIES {
        // trace:TASK-1930 | ai:agy
        let committed_sha = crate::db::with_store_write_lock(aida_repo, || {
            // Step 1: Pull latest (skip on first attempt if no remote)
            if attempt > 0 && !local_only {
                // trace:BUG-2490 | ai:codex — preserve pending changes before publication retry.
                if let Err(e) = pull_rebase_store_retry(aida_repo, "origin", &branch) {
                    eprintln!("Warning: pull failed (attempt {}): {}", attempt, e);
                    anyhow::bail!(
                        "Cannot complete remote-only node backfill: store pull failed after {} attempts. Error: {}",
                        attempt, e
                    );
                }
            }

            // Step 2: Load registry and verify the requested id isn't already in
            // nodes.toml. A block-only id (legacy clone with blocks but no
            // registry entry) is the legitimate backfill *target*, so unlike the
            // normal acquire path we do NOT treat block ownership as a collision.
            let mut registry = NodeRegistry::load(&registry_path).unwrap_or_default();
            if registry.is_registered(&id) {
                anyhow::bail!(
                    "Node id {} is already in registry/nodes.toml — nothing to backfill",
                    id
                );
            }
            // trace:STORY-B6B1278890774EF993D2EBC327862470-078 | ai:claude
            crate::node_alias::refuse_node_id_colliding_with_label(aida_repo, &id)?;

            // Step 3: Register the entry. clone_path is None: we don't know the
            // legacy clone's path from here, and recording the local clone's path
            // would be wrong (the entry isn't about this clone).
            registry.register_specific_full(
                id.clone(),
                user_id,
                hostname.to_string(),
                Some(email.clone()),
                None,
            );
            registry.save(&registry_path)?;

            // Step 4: Stage, commit
            add(aida_repo, &["registry/nodes.toml"])?;
            let msg = format!(
                "chore(registry): backfill node {} for user {} ({}) [remote-only]",
                id, user_id, hostname
            );
            commit_own_paths(aida_repo, &msg, &["registry/nodes.toml"])
        })?;

        // Step 5: Push (skip when there's no remote — the commit lives on the
        // local orphan branch and uploads on the next `aida push`). Crucially,
        // NO local node.toml is ever written on any path — the running clone
        // keeps its own identity. trace:FR-265 | ai:claude
        let Some(committed_sha) = committed_sha.filter(|_| !local_only) else {
            return Ok(id);
        };
        match push_exact(aida_repo, "origin", &committed_sha, &branch) {
            Ok(true) => return Ok(id),
            Ok(false) => {
                // trace:TASK-1981 | ai:agy
                rollback_commit_if_head_matches(aida_repo, &committed_sha)?;
                eprintln!(
                    "Remote-only node backfill: push rejected (attempt {}), retrying...",
                    attempt + 1
                );
                continue;
            }
            Err(e) => anyhow::bail!("Remote-only node backfill failed: {}", e),
        }
    }

    anyhow::bail!(
        "Remote-only node backfill failed after {} attempts — too much contention on the registry",
        MAX_CAS_RETRIES
    );
}

/// Which identity field on a node registry entry a backfill writes.
// trace:STORY-654 | ai:claude
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NodeIdentityField {
    /// The owner `$USER` string (`current_user_id`) — the person key the team
    /// roster joins on.
    Owner,
    /// The friendly node name (`<host>-<user>-<seq>`).
    Name,
}

/// Backfill a single identity field (owner `user` or friendly `name`) onto an
/// existing node entry in the shared registry (`registry/nodes.toml`), then
/// push — mirroring the [`register_node_full`] CAS push-wins loop. When `id`
/// matches the running clone's `.aida/node.toml`, the same field is updated on
/// the local node config too, so the legacy clone becomes identity-coherent.
///
/// Errors clearly if `id` is absent from the registry. Solo (no `origin`)
/// writes locally and lets the next `aida push` upload.
// trace:STORY-654 | ai:claude
pub fn set_node_identity_field(
    aida_repo: &Path,
    id: &str,
    field: NodeIdentityField,
    value: &str,
) -> Result<()> {
    // trace:BUG-2017 | ai:codex — refuse global registry mutation before CAS/network.
    crate::allocation_authority::require_global(aida_repo)?;

    use crate::node::{NodeConfig, NodeRegistry};

    let registry_path = aida_repo.join("registry").join("nodes.toml");
    let branch = current_branch(aida_repo).unwrap_or_else(|_| "main".to_string());
    let local_only = !has_remote(aida_repo, "origin");

    // Apply the local node.toml update once, after the registry write succeeds.
    // Returns Ok(true) when the running clone's node.toml was the target.
    let apply_local = |id: &str| -> Result<bool> {
        let node_config_path = aida_repo.join(".aida").join("node.toml");
        if !node_config_path.exists() {
            return Ok(false);
        }
        let mut config = NodeConfig::load(&node_config_path)?;
        if config.node_id != id {
            return Ok(false);
        }
        match field {
            NodeIdentityField::Owner => config.user = Some(value.to_string()),
            NodeIdentityField::Name => config.name = Some(value.to_string()),
        }
        config.save(&node_config_path)?;
        Ok(true)
    };

    for attempt in 0..MAX_CAS_RETRIES {
        // trace:TASK-1930 | ai:agy
        let committed_sha = crate::db::with_store_write_lock(
            aida_repo,
            || -> Result<Option<String>> {
                // Step 1: pull latest (skip first attempt / solo).
                if attempt > 0 && !local_only {
                    // trace:BUG-2490 | ai:codex — preserve pending changes before publication retry.
                    if let Err(e) = pull_rebase_store_retry(aida_repo, "origin", &branch) {
                        anyhow::bail!(
                            "Cannot update node identity: store pull failed after {} attempts. Error: {}",
                            attempt,
                            e
                        );
                    }
                }

                // Step 2: load → find the entry (error if absent) → set the field.
                let mut registry = NodeRegistry::load(&registry_path).unwrap_or_default();
                let entry = registry
                    .nodes
                    .iter_mut()
                    .find(|n| n.id.as_str() == id)
                    .ok_or_else(|| {
                        anyhow::anyhow!(
                            "Node id {} is not in the shared registry (registry/nodes.toml) — \
                             nothing to update. Run `aida node list` to see registered nodes.",
                            id
                        )
                    })?;
                match field {
                    NodeIdentityField::Owner => entry.user = Some(value.to_string()),
                    NodeIdentityField::Name => entry.name = Some(value.to_string()),
                }
                registry.save(&registry_path)?;

                // Step 3: stage + commit. On a no-op commit (Ok(false)), return
                // None without capturing head_sha so we never push or arm the
                // rollback against another writer's commit.
                add(aida_repo, &["registry/nodes.toml"])?;
                let field_label = match field {
                    NodeIdentityField::Owner => "owner",
                    NodeIdentityField::Name => "name",
                };
                let msg = format!(
                    "chore(registry): set node {} {} = {}",
                    id, field_label, value
                );
                commit_own_paths(aida_repo, &msg, &["registry/nodes.toml"])
            },
        )?;
        let Some(committed_sha) = committed_sha else {
            apply_local(id)?;
            return Ok(());
        };

        // Step 4: push (or stop here when solo).
        if local_only {
            apply_local(id)?;
            return Ok(());
        }
        match push_exact(aida_repo, "origin", &committed_sha, &branch) {
            Ok(true) => {
                apply_local(id)?;
                return Ok(());
            }
            Ok(false) => {
                // Take back the identity update before retrying. Preserve pending edits.
                // trace:BUG-1-069 | ai:claude
                // trace:TASK-1981 | ai:agy
                rollback_commit_if_head_matches(aida_repo, &committed_sha)?;
                eprintln!(
                    "Node identity update: push rejected (attempt {}), retrying...",
                    attempt + 1
                );
                continue;
            }
            Err(e) => anyhow::bail!("Node identity update failed: {}", e),
        }
    }

    anyhow::bail!(
        "Node identity update failed after {} attempts — too much contention on the registry",
        MAX_CAS_RETRIES
    );
}

/// Outcome of [`hijack_node`]. Tells the CLI whether a stale-clone marker
/// was successfully dropped or whether we just re-attributed silently
/// (because the old clone is unreachable from this machine).
/// trace:STORY-43 | ai:claude
#[derive(Debug, Clone)]
pub enum HijackOutcome {
    /// Old clone was reachable; HIJACKED.toml was written into its
    /// `.aida-store/.aida/`. The path returned is the marker file location.
    MarkedInPlace { marker_path: PathBuf },
    /// Old clone could not be reached (different host, missing path, no
    /// clone_path recorded). The registry entry was overwritten in place,
    /// so the new clone owns the id; the old clone, if it ever runs `aida`
    /// again, will load a stale node.toml but won't see a marker.
    Reattributed { reason: String },
}

/// Re-claim node `target_id` for the current clone. The registry entry's
/// hostname/email/clone_path/registered are updated in place; if the
/// previous clone is reachable from this machine (same hostname AND its
/// recorded clone_path still exists), we drop a `HIJACKED.toml` into its
/// `.aida-store/.aida/` so the user sees a warning the next time they run
/// `aida` there. The CAS push loop applies — concurrent hijack attempts on
/// different clones serialize through git.
///
/// Returns the [`HijackOutcome`] describing which branch was taken.
/// trace:STORY-43 | ai:claude
pub fn hijack_node(
    aida_repo: &Path,
    target_id: &str,
    user_id: u32,
    hostname: &str,
    email: Option<String>,
) -> Result<HijackOutcome> {
    // trace:BUG-2017 | ai:codex — refuse global registry mutation before CAS/network.
    crate::allocation_authority::require_global(aida_repo)?;

    use crate::node::{HijackMarker, NodeConfig, NodeRegistry};

    let registry_path = aida_repo.join("registry").join("nodes.toml");
    let branch = current_branch(aida_repo).unwrap_or_else(|_| "main".to_string());
    let clone_path = aida_repo.parent().and_then(|p| p.canonicalize().ok());

    for attempt in 0..MAX_CAS_RETRIES {
        // trace:TASK-1930 | ai:agy
        let (outcome, recomputed_name, recomputed_user, committed_sha) =
            crate::db::with_store_write_lock(
                aida_repo,
                || -> Result<(HijackOutcome, String, Option<String>, Option<String>)> {
                    if attempt > 0 {
                        // trace:BUG-2490 | ai:codex — preserve pending changes before publication retry.
                        pull_rebase_store_retry(aida_repo, "origin", &branch)?;
                    }

                    let mut registry = NodeRegistry::load(&registry_path).unwrap_or_default();
                    let entry_idx = registry
                        .nodes
                        .iter()
                        .position(|n| n.id == target_id)
                        .ok_or_else(|| {
                            anyhow::anyhow!(
                                "Node id '{}' is not registered — nothing to hijack",
                                target_id
                            )
                        })?;

                    // Decide reachability before mutating the registry. "Reachable"
                    // means same hostname, the clone_path is recorded and exists on
                    // disk, and email matches (proxy for same user). When email is
                    // None on either side, fall back to hostname+path.
                    let old_entry = registry.nodes[entry_idx].clone();
                    let same_host = old_entry.hostname == hostname;
                    let same_user = match (old_entry.email.as_deref(), email.as_deref()) {
                        (Some(a), Some(b)) => a == b,
                        _ => true,
                    };
                    let path_exists = old_entry
                        .clone_path
                        .as_ref()
                        .map(|p| p.exists() && *p != aida_repo.parent().unwrap_or(p))
                        .unwrap_or(false);

                    let outcome = if same_host && same_user && path_exists {
                        // Reachable — write HIJACKED.toml in the old clone.
                        let old_clone = old_entry.clone_path.clone().unwrap();
                        let marker = HijackMarker {
                            node_id: target_id.to_string(),
                            new_owner_hostname: hostname.to_string(),
                            new_owner_email: email.clone(),
                            new_owner_clone_path: clone_path.clone(),
                            hijacked_at: chrono::Utc::now(),
                        };
                        let marker_path =
                            HijackMarker::path_in_store(&old_clone.join(".aida-store"));
                        // Best-effort: if the old store path doesn't exist (the clone
                        // was deleted but its parent dir lingered), fall through to
                        // Reattributed instead of failing the whole hijack.
                        if marker_path.parent().map(|p| p.exists()).unwrap_or(false)
                            || std::fs::create_dir_all(marker_path.parent().unwrap()).is_ok()
                        {
                            marker.save(&marker_path)?;
                            HijackOutcome::MarkedInPlace { marker_path }
                        } else {
                            HijackOutcome::Reattributed {
                                reason: format!(
                                    "old clone path {} no longer has a writable .aida-store/.aida/",
                                    old_clone.display()
                                ),
                            }
                        }
                    } else {
                        let reason = if !same_host {
                            format!(
                                "old clone was on different host ({} vs {})",
                                old_entry.hostname, hostname
                            )
                        } else if !same_user {
                            "old clone was owned by a different user".to_string()
                        } else if old_entry.clone_path.is_none() {
                            "old clone path was not recorded (pre-EPIC-9 entry)".to_string()
                        } else {
                            format!(
                                "old clone path {} no longer exists",
                                old_entry
                                    .clone_path
                                    .as_ref()
                                    .map(|p| p.display().to_string())
                                    .unwrap_or_default()
                            )
                        };
                        HijackOutcome::Reattributed { reason }
                    };

                    // Update the registry entry to point at this clone.
                    let entry = &mut registry.nodes[entry_idx];
                    entry.hostname = hostname.to_string();
                    entry.email = email.clone();
                    entry.clone_path = clone_path.clone();
                    entry.registered = chrono::Utc::now();
                    // STORY-652: the node now belongs to a new clone — recompute the
                    // friendly name from the new host/owner so the roster reflects the
                    // new owner rather than the prior clone's name. trace:STORY-652
                    let recomputed_name = entry.display_name();
                    entry.name = Some(recomputed_name.clone());
                    let recomputed_user = entry.user.clone();
                    registry.save(&registry_path)?;

                    // Stage + commit.
                    add(aida_repo, &["registry/nodes.toml"])?;
                    let msg = format!(
                        "chore(registry): hijack node {} for user {} ({})",
                        target_id, user_id, hostname
                    );
                    let sha = commit_own_paths(aida_repo, &msg, &["registry/nodes.toml"])?;
                    Ok((outcome, recomputed_name, recomputed_user, sha))
                },
            )?;

        let pushed = match &committed_sha {
            Some(sha) => push_exact(aida_repo, "origin", sha, &branch),
            None => Ok(true),
        };
        match pushed {
            Ok(true) => {
                // Save local NodeConfig so this clone now claims the id.
                let config = NodeConfig {
                    node_id: target_id.to_string(),
                    user_id,
                    hostname: hostname.to_string(),
                    email: email.clone(),
                    name: Some(recomputed_name.clone()),
                    user: recomputed_user.clone(),
                    registered_at: chrono::Utc::now(),
                };
                let node_config_path = aida_repo.join(".aida").join("node.toml");
                config.save(&node_config_path)?;
                // Clear our own HIJACKED.toml (if present) — we're the
                // legitimate owner again and the warning would be stale.
                let local_marker = HijackMarker::path_in_store(aida_repo);
                let _ = std::fs::remove_file(&local_marker);
                return Ok(outcome);
            }
            Ok(false) => {
                // CAS rejected — drop the marker we just wrote (if any),
                // take back the commit, and retry. Without rolling back the marker we
                // could leave a stale HIJACKED.toml when another node won
                // the race and we failed.
                if let HijackOutcome::MarkedInPlace { marker_path } = &outcome {
                    let _ = std::fs::remove_file(marker_path);
                }
                // trace:TASK-1981 | ai:agy
                if let Some(sha) = committed_sha {
                    rollback_commit_if_head_matches(aida_repo, &sha)?;
                }
                continue;
            }
            Err(e) => anyhow::bail!("Hijack push failed: {}", e),
        }
    }

    anyhow::bail!(
        "Hijack failed after {} attempts — too much contention",
        MAX_CAS_RETRIES
    )
}

/// Remove a node entry from the shared registry via the CAS push loop.
///
/// Note: this does NOT revoke any agreed-IDs already issued by the node,
/// nor does it free up the node id for reuse — the registry is append-only
/// in spirit, but we allow tombstone removal for housekeeping (e.g., a
/// machine that's been decommissioned). Issued IDs remain valid because
/// they live in the object store, not in the registry.
/// trace:EPIC-1-052 | ai:claude
pub fn unregister_node(aida_repo: &Path, node_id: &str) -> Result<bool> {
    // trace:BUG-2017 | ai:codex — refuse global registry mutation before CAS/network.
    crate::allocation_authority::require_global(aida_repo)?;

    use crate::node::NodeRegistry;

    let registry_path = aida_repo.join("registry").join("nodes.toml");
    let branch = current_branch(aida_repo).unwrap_or_else(|_| "main".to_string());

    for attempt in 0..MAX_CAS_RETRIES {
        // trace:TASK-1930 | ai:agy
        let committed_sha =
            crate::db::with_store_write_lock(aida_repo, || -> Result<Option<Option<String>>> {
                if attempt > 0 {
                    // trace:BUG-2490 | ai:codex — preserve pending changes before publication retry.
                    pull_rebase_store_retry(aida_repo, "origin", &branch)?;
                }

                let mut registry = NodeRegistry::load(&registry_path).unwrap_or_default();
                if !registry.remove(node_id) {
                    return Ok(None);
                }
                registry.save(&registry_path)?;
                add(aida_repo, &["registry/nodes.toml"])?;
                Ok(Some(commit_own_paths(
                    aida_repo,
                    &format!("chore(registry): unregister node {}", node_id),
                    &["registry/nodes.toml"],
                )?))
            })?;
        let Some(committed_sha) = committed_sha else {
            return Ok(false);
        };
        let Some(committed_sha) = committed_sha else {
            return Ok(true);
        };

        match push_exact(aida_repo, "origin", &committed_sha, &branch) {
            Ok(true) => return Ok(true),
            Ok(false) => {
                // Take back the unregister commit before retrying. Preserve pending edits.
                // trace:BUG-1-069 | ai:claude
                // trace:TASK-1981 | ai:agy
                rollback_commit_if_head_matches(aida_repo, &committed_sha)?;
                continue;
            }
            Err(e) => anyhow::bail!("Node unregister failed: {}", e),
        }
    }

    anyhow::bail!(
        "Node unregister failed after {} attempts — too much contention",
        MAX_CAS_RETRIES
    );
}

/// Commit and push all pending object changes in the aida repo.
/// This is the "sync" operation — called when the user wants to share changes.
/// Run the merge gate: assign agreed IDs to all objects that don't have one.
///
/// This is the two-tier ID mechanism: node-namespaced IDs (FR-7-048) get
/// short agreed IDs (FR-423) assigned at merge time via CAS counter.
///
/// Returns the number of agreed IDs assigned.
/// True when `spec_id` is in the short global form `<TYPE>-<SEQ>` (one hyphen,
/// trailing digits). False for node-aware ids like `FR-1-053` or anything
/// malformed. Used to keep merge-gate idempotent against stores that have
/// already had their legacy ids retired (FR-1-071).
/// trace:FR-1-071 | ai:claude
pub fn is_global_id_format(spec_id: &str) -> bool {
    let parts: Vec<&str> = spec_id.split('-').collect();
    parts.len() == 2 && !parts[0].is_empty() && parts[1].chars().all(|c| c.is_ascii_digit())
}

/// Every short id the store already answers to, upper-cased: each object's
/// file name (its native spec_id — reserved even when the YAML fails to
/// parse), its `spec_id` field, and its `agreed_id`. The merge-gate never
/// assigns an agreed_id in this set.
// trace:BUG-1535 trace:BUG-82 | ai:claude
pub fn collect_taken_short_ids(
    files: &[(String, std::path::PathBuf)],
) -> std::collections::HashSet<String> {
    collect_taken_short_ids_with_read_status(files).0
}

fn collect_taken_short_ids_with_read_status(
    files: &[(String, std::path::PathBuf)],
) -> (std::collections::HashSet<String>, bool) {
    let mut all_read = true;
    let mut taken = std::collections::HashSet::new();
    for (stem, path) in files {
        let stem = stem.trim();
        if !stem.is_empty() {
            // trace:BUG-B6B1278890774EF993D2EBC327862470-046 | ai:claude —
            // numeric identity keys: a padded twin reserves the number.
            taken.insert(crate::id_identity::id_key(stem));
        }
        let Ok(existing) = crate::object_store::read_object_from_path(path) else {
            all_read = false;
            continue;
        };
        for id in [existing.spec_id.as_deref(), existing.agreed_id.as_deref()]
            .into_iter()
            .flatten()
        {
            let id = id.trim();
            if !id.is_empty() {
                taken.insert(crate::id_identity::id_key(id));
            }
        }
    }
    (taken, all_read)
}

/// Hooks git can run while an AIDA command holds the store write lock:
/// commit, rebase, merge and ref-update hooks. Push hooks are excluded:
/// every store push runs after the lock is released.
// trace:TASK-1717 | ai:claude
const IN_TRANSACTION_HOOKS: &[&str] = &[
    "pre-commit",
    "prepare-commit-msg",
    "commit-msg",
    "post-commit",
    "pre-rebase",
    "post-rewrite",
    "post-checkout",
    "post-merge",
    "pre-merge-commit",
    "reference-transaction",
    "pre-auto-gc",
];

/// Refuse, before a store-writer transaction changes anything, a hook
/// profile that can call back into an `aida` store writer. Git runs these
/// hooks while the transaction holds the store write lock, and the lock does
/// not pass to child processes, so a hook that runs `aida edit` (or anything
/// else that takes the lock) would wait for its own parent until timeout.
///
/// Supported installed profile (`classify_hook`), keyed by the git
/// hook name to the template `aida init` installs under that name:
/// - the template bytes themselves (a copy, or a symlink to the template:
///   metadata and reads follow links);
/// - the copy `aida init`/`aida scaffold apply` writes, i.e. the template
///   with the two `# AIDA Generated: v… | checksum:…` / `# To customize…`
///   lines after the shebang, under any header version (the header confers
///   nothing; only the executable body is compared);
/// - custom hooks whose only `aida` uses are `aida internal ...` (dispatched
///   before any store is opened) or a `command -v`/`which`/`type` probe whose
///   result is not run; quoted echo/printf prose and assigned paths are data.
///
/// Version-drift policy: a hook carrying the generated header whose body is
/// not this build's template for that name (older or newer scaffold, or
/// edited after install) is refused before any effect, all such hooks in
/// one message, with guidance to run `aida scaffold upgrade --only
/// git-hooks` ([`refresh_stale_aida_hooks`]); this check never overwrites
/// it or runs it as supported. A
/// shipped template installed under a different hook name is not a shipped
/// hook (`aida-track-commits.sh` as post-commit runs store writers).
///
/// A hook that sources `.aida/commit-config` (the shipped commit-msg does)
/// needs that file to be plain `NAME=value` assignments: anything else is
/// executable shell this check cannot classify. Non-executable hooks are
/// skipped (git ignores them). Residual limits, by design (no shell parser,
/// hooks are never executed to classify them): `$(command -v aida) edit`
/// is caught, but quoting tricks, sourced scripts, `run-parts` and hook
/// managers are not; an undetected reentry degrades to the store lock
/// timeout with a propagated error, not a deadlock.
// trace:TASK-1717 | ai:claude
pub fn ensure_store_hooks_supported(store: &Path) -> Result<()> {
    if is_store_tree(store) {
        resolve_store_hooks_dir(store)?;
    }
    if !is_git_repo(store) {
        return Ok(());
    }
    // In a store tree this is the directory `host_git_command` pins as
    // `core.hooksPath`, so the check classifies exactly the hooks git runs.
    // trace:BUG-1929 | ai:claude
    let dir = hooks_dir(store)?;
    ensure_hooks_in_dir_supported(store, &dir)
}

/// [`ensure_store_hooks_supported`] over an already resolved hooks directory.
// trace:BUG-1929 | ai:claude
fn ensure_hooks_in_dir_supported(store: &Path, dir: &Path) -> Result<()> {
    let mut sources_config = false;
    // BUG-1977: every stale generated hook, reported together. BUG-2003:
    // with every custom hook that runs aida, in the same refusal.
    let mut stale: Vec<(&str, PathBuf)> = Vec::new();
    let mut custom: Vec<(&str, PathBuf, String)> = Vec::new();
    for name in IN_TRANSACTION_HOOKS {
        let path = dir.join(name);
        let meta = match std::fs::metadata(&path) {
            Ok(meta) => meta,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(e) => {
                return Err(e).with_context(|| {
                    format!(
                        "refusing AIDA store write: cannot inspect the `{name}` hook {}",
                        path.display()
                    )
                })
            }
        };
        if !meta.is_file() || !is_executable(&meta) {
            continue;
        }
        // TASK-346: read_atomic on a hook `aida scaffold apply` may be
        // replacing concurrently.
        let body = crate::read_atomic(&path).with_context(|| {
            format!(
                "refusing AIDA store write: cannot read the `{name}` hook {}",
                path.display()
            )
        })?;
        if body.contains(".aida/commit-config") {
            sources_config = true;
        }
        match classify_hook(name, &body) {
            HookKind::Shipped => continue,
            HookKind::OtherAidaGenerated => {
                stale.push((*name, path));
                continue;
            }
            HookKind::Custom => {}
        }
        if let Some(line) = aida_writer_call(&body) {
            custom.push((*name, path, line));
        }
    }
    // trace:BUG-1977 trace:BUG-2003 | ai:claude
    let mut problems = Vec::new();
    if !custom.is_empty() {
        let list = custom
            .iter()
            .map(|(name, path, line)| {
                format!(
                    "the `{name}` hook ({}) runs `aida` (`{line}`) and is not a shipped AIDA hook",
                    path.display()
                )
            })
            .collect::<Vec<_>>()
            .join("; ");
        problems.push(format!(
            "{} git hook(s) call aida: {list}. Git runs them while this \
             command holds the store write lock, so an aida write from one would wait for this command \
             until it times out. Use the shipped AIDA hook, limit the hook to `aida internal ...`, or move \
             the call out of the hook.",
            custom.len()
        ));
    }
    if !stale.is_empty() {
        let list = stale
            .iter()
            .map(|(name, path)| format!("`{name}` ({})", path.display()))
            .collect::<Vec<_>>()
            .join(", ");
        problems.push(format!(
            "{} AIDA-generated git hook(s) are not this aida build's shipped hook (installed by another \
             AIDA version, or edited after install): {list}. Git runs them while this command holds the \
             store write lock, and their safety there is not established. Run `{}` to back up and replace \
             only these hooks with this build's (no other file is touched); if you changed one on purpose, \
             remove its two `# AIDA Generated` / `# To customize` header lines so it is checked as a \
             custom hook.",
            stale.len(),
            refresh_hooks_command(store)
        ));
    }
    if !problems.is_empty() {
        anyhow::bail!(
            "refusing AIDA store write: {} Nothing was changed.",
            problems.join(" Also: ")
        );
    }
    if sources_config {
        let config = store.join(".aida").join("commit-config");
        // TASK-346: read_atomic, the scaffolder may be rewriting it.
        match crate::read_atomic(&config) {
            Ok(body) => {
                if let Some(line) = body.lines().find(|l| !is_literal_config_line(l)) {
                    anyhow::bail!(
                        "refusing AIDA store write: {} is sourced as shell by the commit-msg hook and is not plain \
                         `NAME=value` settings of the hook's own variables (`{}`). Git runs that hook while this \
                         command holds the store write lock, and arbitrary shell there, or a variable such as PATH \
                         that changes which programs the hook runs, cannot be shown to be safe. Nothing was \
                         changed. Keep only `NAME=value` lines setting {} in it.",
                        config.display(),
                        line.trim(),
                        COMMIT_CONFIG_NAMES.join(", ")
                    );
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => {
                return Err(e).with_context(|| {
                    format!(
                        "refusing AIDA store write: cannot read {}",
                        config.display()
                    )
                })
            }
        }
    }
    Ok(())
}

/// The hooks directory git uses for `repo` (`core.hooksPath` aware). In a
/// store tree, the directory [`resolve_store_hooks_dir`] pins (and its
/// refusal when that lies inside the store).
fn hooks_dir(repo: &Path) -> Result<PathBuf> {
    // trace:BUG-1929 | ai:claude
    if is_store_tree(repo) {
        return resolve_store_hooks_dir(repo)?.with_context(|| {
            format!(
                "locate git hooks failed: {} is not in a git repository",
                repo.display()
            )
        });
    }
    let out = git(repo, &["rev-parse", "--git-path", "hooks"])?;
    anyhow::ensure!(out.success, "locate git hooks failed: {}", out.stderr);
    Ok(absolute_from(repo, &out.stdout))
}

fn absolute_from(repo: &Path, out: &str) -> PathBuf {
    if Path::new(out).is_absolute() {
        PathBuf::from(out)
    } else {
        repo.join(out)
    }
}

/// The repository's git directory (the common one for a linked worktree,
/// where its hooks live) when the hooks directory git uses is outside it:
/// `core.hooksPath` names a shared or tracked directory, so a change there
/// is not private to this repository's git metadata. `None` when the hooks
/// directory is inside the git directory, or either cannot be resolved.
// trace:BUG-2003 | ai:claude
fn hooks_dir_outside_git_dir(repo: &Path, hooks: &Path) -> Option<PathBuf> {
    let out = git(repo, &["rev-parse", "--git-common-dir"]).ok()?;
    if !out.success {
        return None;
    }
    let git_dir = absolute_from(repo, &out.stdout).canonicalize().ok()?;
    let hooks = hooks.canonicalize().ok()?;
    (!hooks.starts_with(&git_dir)).then_some(git_dir)
}

/// Write `content` to `path` as an AIDA hook the way the stale-hook refresh
/// does: stage it beside `path` with `create_new` (never a bare write),
/// flush it to disk, set 0755 and rename it over `path`, so git never runs
/// a partial or non-executable hook. A staged file is removed on failure.
// trace:TASK-1954 | ai:claude  trace:TASK-1760 | ai:claude
pub fn write_hook_file(path: &Path, content: &[u8]) -> std::io::Result<()> {
    use std::io::Write;
    let dir = path.parent().unwrap_or_else(|| Path::new("."));
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "hook".into());
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let tmp = dir.join(format!(".{name}.aida-write-{stamp}-{}", std::process::id()));
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&tmp)?;
    let staged = (|| {
        file.write_all(content)?;
        file.sync_all()?;
        drop(file);
        set_hook_mode(&tmp)?;
        std::fs::rename(&tmp, path)
    })();
    if staged.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    staged
}

/// Set the mode every AIDA-written git hook gets: 0755, explicitly, not the
/// mode the file happened to have nor what the umask leaves. Git silently
/// skips a hook without an executable bit. No-op off Unix.
// trace:BUG-2009 | ai:claude
pub fn set_hook_mode(path: &Path) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755))
    }
    #[cfg(not(unix))]
    {
        let _ = path;
        Ok(())
    }
}

/// The hook-only refresh command for the repository at `store`, with the
/// path shell-quoted when it is not a plain word.
// trace:BUG-1977 | ai:claude
fn refresh_hooks_command(store: &Path) -> String {
    let path = store.display().to_string();
    let plain = !path.is_empty()
        && path
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "/._-+=:,@%".contains(c));
    let quoted = if plain {
        path
    } else {
        format!("'{}'", path.replace('\'', r"'\''"))
    };
    format!("aida scaffold upgrade --only git-hooks --project-root {quoted}")
}

/// One stale AIDA hook fixed by [`refresh_stale_aida_hooks`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StaleHookRefresh {
    /// Git hook name (`pre-commit`, ...).
    pub name: String,
    /// The hook file that was (or, in a dry run, would be) fixed.
    pub path: PathBuf,
    /// Where the stale copy was (or would be) saved, beside the hook, when
    /// its content is replaced. `None` when the content already is this
    /// build's hook and only the mode is fixed.
    pub backup: Option<PathBuf>,
    /// The hook had no executable bit, so git was silently skipping it;
    /// the refresh sets 0755.
    pub not_executable: bool,
}

/// A stale AIDA-generated hook the refresh cannot replace: the store-write
/// check still refuses it until someone acts on `reason`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StaleHookManual {
    /// Git hook name.
    pub name: String,
    /// The hook file.
    pub path: PathBuf,
    /// Why it was not replaced, and what to do.
    pub reason: String,
}

/// What [`refresh_stale_aida_hooks`] did.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct StaleHookReport {
    /// Hooks fixed (or, in a dry run, to be fixed).
    pub refreshed: Vec<StaleHookRefresh>,
    /// Hooks the store-write check refuses, or git skips, that need manual
    /// action.
    pub manual: Vec<StaleHookManual>,
    /// The repository's git directory, when the hooks directory examined
    /// (`core.hooksPath`) is outside it: a shared hooks directory serves
    /// every repository that uses it, and a tracked one shows the backups
    /// as untracked files.
    // trace:BUG-2003 | ai:claude
    pub hooks_dir_outside_git_dir: Option<(PathBuf, PathBuf)>,
}

/// Fix every AIDA hook git would not run as this build ships it: replace
/// each AIDA-generated hook whose body is not this build's shipped hook (the
/// ones [`ensure_store_hooks_supported`] refuses) with this build's hook, as
/// `aida init` writes it, and give every AIDA hook without an executable
/// bit mode 0755 (git silently skips it otherwise; BUG-2009). Each replaced
/// hook is first copied beside itself as
/// `<name>.aida-stale-<unix-seconds>[-N]` (never over an existing file); a
/// mode-only fix needs no backup. Custom hooks (no generated header and not
/// a shipped template) are left alone, and no file outside the hooks
/// directory is touched. A hook this cannot fix (a symlink, which is never
/// written through, or a refused name AIDA ships no hook for) is reported
/// in [`StaleHookReport::manual`] instead.
// trace:BUG-1977 trace:BUG-2009 | ai:claude
pub fn refresh_stale_aida_hooks(repo: &Path, dry_run: bool) -> Result<StaleHookReport> {
    let dir = hooks_dir(repo)?;
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let mut report = StaleHookReport {
        hooks_dir_outside_git_dir: hooks_dir_outside_git_dir(repo, &dir)
            .map(|git_dir| (dir.clone(), git_dir)),
        ..StaleHookReport::default()
    };
    for name in IN_TRANSACTION_HOOKS {
        let path = dir.join(name);
        // Same view as the check: metadata follows links.
        let meta = match std::fs::metadata(&path) {
            Ok(meta) => meta,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(e) => {
                return Err(e)
                    .with_context(|| format!("inspecting the `{name}` hook {}", path.display()))
            }
        };
        if !meta.is_file() {
            continue;
        }
        let not_executable = !is_executable(&meta);
        let body = crate::read_atomic(&path)
            .with_context(|| format!("reading the `{name}` hook {}", path.display()))?;
        let content_stale = match classify_hook(name, &body) {
            HookKind::Custom => continue,
            HookKind::Shipped if !not_executable => continue,
            HookKind::Shipped => false,
            HookKind::OtherAidaGenerated => true,
        };
        let manual = |reason: String| StaleHookManual {
            name: (*name).to_string(),
            path: path.clone(),
            reason,
        };
        if let Ok(target) = std::fs::read_link(&path) {
            // Never write through a link: its target is someone else's file.
            let what = match (content_stale, not_executable) {
                (true, true) => "update that file and make it executable (chmod 755)",
                (true, false) => "update that file",
                (false, _) => "make that file executable (chmod 755)",
            };
            report.manual.push(manual(format!(
                "it is a symlink to {}; {what}, or replace the link with a copy of this \
                 build's hook",
                target.display()
            )));
            continue;
        }
        let template = if content_stale {
            let found = SHIPPED_HOOKS
                .iter()
                .find(|(hook, _)| hook == name)
                .and_then(|(_, key)| crate::templates::EMBEDDED_TEMPLATES.get(key));
            match found {
                Some(template) => Some(*template),
                // Git skips a non-executable hook, and the store-write
                // check with it: nothing to fix.
                None if not_executable => continue,
                None => {
                    report.manual.push(manual(format!(
                        "this aida build ships no `{name}` hook to replace it with; remove the \
                         hook, or remove its two `# AIDA Generated` / `# To customize` header \
                         lines so it is checked as a custom hook"
                    )));
                    continue;
                }
            }
        } else {
            None
        };
        let backup = template.map(|_| {
            let mut backup = dir.join(format!("{name}.aida-stale-{stamp}"));
            let mut n = 1;
            while backup.exists() {
                backup = dir.join(format!("{name}.aida-stale-{stamp}-{n}"));
                n += 1;
            }
            backup
        });
        if !dry_run {
            let done = report
                .refreshed
                .iter()
                .map(|h| h.name.as_str())
                .collect::<Vec<_>>()
                .join(", ");
            let already = if done.is_empty() {
                String::new()
            } else {
                format!(" (already fixed: {done})")
            };
            match (template, &backup) {
                (Some(template), Some(backup)) => {
                    backup_and_replace_hook(name, &path, backup, template)
                        .with_context(|| format!("refreshing the `{name}` hook{already}"))?
                }
                _ => set_hook_mode(&path).with_context(|| {
                    format!(
                        "making the `{name}` hook {} executable{already}",
                        path.display()
                    )
                })?,
            }
        }
        report.refreshed.push(StaleHookRefresh {
            name: (*name).to_string(),
            path,
            backup,
            not_executable,
        });
    }
    Ok(report)
}

/// Copy `path` to `backup` (refusing to overwrite one), then write this
/// build's hook beside it, flush it, set 0755 and rename it over `path`:
/// git never sees a partial or non-executable hook.
fn backup_and_replace_hook(name: &str, path: &Path, backup: &Path, template: &str) -> Result<()> {
    let original = std::fs::read(path)?;
    {
        use std::io::Write;
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(backup)
            .with_context(|| format!("creating the backup {}", backup.display()))?;
        file.write_all(&original)
            .with_context(|| format!("writing the backup {}", backup.display()))?;
    }
    let fresh = crate::scaffolding::wrap_with_aida_header(
        Path::new(&format!(".git/hooks/{name}")),
        template,
    );
    // Staged with create_new (not a bare write: TASK-331's guard), fsynced
    // and renamed over the hook; a staged file is cleaned up on failure.
    // trace:BUG-2003 trace:BUG-2009 | ai:claude
    // trace:TASK-1954 | ai:claude  trace:TASK-1760 | ai:claude
    write_hook_file(path, fresh.as_bytes()).with_context(|| format!("replacing {}", path.display()))
}

/// What [`remove_shipped_aida_hooks`] removed, or would remove in a dry
/// run, and left in place.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct HookRemoval {
    pub removed: Vec<PathBuf>,
    /// `(hook, why)` for each AIDA-looking hook left in place.
    pub kept: Vec<(PathBuf, String)>,
}

/// Remove the git hooks AIDA installed in this repository's own hooks
/// directory, and only those it can prove are its own: a regular file whose
/// body is this build's shipped hook for that name. An edited or
/// other-version AIDA hook, a symlink and a custom hook are left alone
/// (the first two are reported). AIDA installs a hook only where none
/// existed, so there is no earlier binding to restore. A `core.hooksPath`
/// outside the git directory may be shared or tracked, so nothing there is
/// removed.
// trace:STORY-1741 | ai:claude
pub fn remove_shipped_aida_hooks(repo: &Path, dry_run: bool) -> Result<HookRemoval> {
    let dir = hooks_dir(repo)?;
    let mut report = HookRemoval::default();
    let outside = hooks_dir_outside_git_dir(repo, &dir).is_some();
    for (name, _) in SHIPPED_HOOKS {
        let path = dir.join(name);
        let meta = match std::fs::symlink_metadata(&path) {
            Ok(meta) => meta,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(e) => {
                return Err(e)
                    .with_context(|| format!("inspecting the `{name}` hook {}", path.display()))
            }
        };
        if meta.file_type().is_symlink() {
            report
                .kept
                .push((path, "a symlink, which is never followed".into()));
            continue;
        }
        if !meta.is_file() {
            continue;
        }
        let Ok(body) = std::fs::read_to_string(&path) else {
            continue;
        };
        match classify_hook(name, &body) {
            HookKind::Custom => continue,
            HookKind::OtherAidaGenerated => {
                report.kept.push((
                    path,
                    "AIDA-generated but not this build's hook (edited, or another version)".into(),
                ));
                continue;
            }
            HookKind::Shipped if outside => {
                report.kept.push((
                    path,
                    "core.hooksPath is outside the git directory, so it may be shared or \
                     tracked"
                        .into(),
                ));
                continue;
            }
            HookKind::Shipped => {}
        }
        if !dry_run {
            std::fs::remove_file(&path)
                .with_context(|| format!("removing the `{name}` hook {}", path.display()))?;
        }
        report.removed.push(path);
    }
    Ok(report)
}

#[cfg(unix)]
fn is_executable(meta: &std::fs::Metadata) -> bool {
    use std::os::unix::fs::PermissionsExt;
    meta.permissions().mode() & 0o111 != 0
}

#[cfg(not(unix))]
fn is_executable(_meta: &std::fs::Metadata) -> bool {
    true
}

/// The shipped template each git hook name may carry: `aida init` writes
/// the first four into `.git/hooks/` (with a generated header); the
/// agent-skills sync hook is installed for the three checkout hooks in the
/// AIDA checkout itself. A template is supported only under its own name.
// trace:TASK-1717 | ai:claude
const SHIPPED_HOOKS: &[(&str, &str)] = &[
    ("pre-commit", "hooks/aida-pre-commit.sh"),
    ("post-commit", "hooks/aida-post-commit.sh"),
    ("pre-push", "hooks/aida-store-pre-push.sh"),
    ("commit-msg", "hooks/aida-commit-msg"),
    ("prepare-commit-msg", "hooks/aida-store-pair.sh"),
    ("post-rewrite", "hooks/aida-sync-agent-skills.sh"),
    ("post-checkout", "hooks/aida-sync-agent-skills.sh"),
    ("post-merge", "hooks/aida-sync-agent-skills.sh"),
];

#[derive(Debug, PartialEq, Eq)]
enum HookKind {
    /// This build's shipped hook for that name, bare or as `aida init`
    /// wrote it (generated header after the shebang, any header version).
    Shipped,
    /// Carries the AIDA generated header but its body is not this build's
    /// shipped hook for that name: another version, or edited.
    OtherAidaGenerated,
    /// Anything else: checked by [`aida_writer_call`].
    Custom,
}

// trace:TASK-1717 | ai:claude
fn classify_hook(name: &str, body: &str) -> HookKind {
    let (generated, unwrapped) = strip_generated_header(body);
    let shipped = SHIPPED_HOOKS
        .iter()
        .filter(|(hook, _)| *hook == name)
        .filter_map(|(_, key)| crate::templates::EMBEDDED_TEMPLATES.get(key))
        .any(|tpl| tpl.trim_end() == unwrapped.trim_end());
    match (shipped, generated) {
        (true, _) => HookKind::Shipped,
        (false, true) => HookKind::OtherAidaGenerated,
        (false, false) => HookKind::Custom,
    }
}

/// Remove exactly the two header lines `wrap_with_aida_header` puts after
/// the shebang (`# AIDA Generated: v… | checksum:…` and `# To customize: …`).
/// Returns whether they were present and the hook with them removed. The
/// header's version and checksum confer nothing: only the remaining body is
/// compared with a template.
fn strip_generated_header(body: &str) -> (bool, String) {
    let (shebang, rest) = if body.starts_with("#!") {
        let split = body.find('\n').map(|nl| nl + 1).unwrap_or(body.len());
        body.split_at(split)
    } else {
        ("", body)
    };
    let mut lines = rest.splitn(3, '\n');
    let (Some(first), Some(second)) = (lines.next(), lines.next()) else {
        return (false, body.to_string());
    };
    let generated = first.starts_with("# AIDA Generated: v")
        && first.contains(" | checksum:")
        && second == "# To customize: copy this file and modify the copy";
    if !generated {
        return (false, body.to_string());
    }
    (true, format!("{shebang}{}", lines.next().unwrap_or("")))
}

/// The first line of a hook that invokes `aida` as anything other than
/// `aida internal ...` or a `command -v` / `which` / `type` probe. Comment
/// lines are ignored; a word counts as the `aida` command when it is a whole
/// word or a path ending in `/aida`, followed by whitespace, a quote, a shell
/// operator or the end of the line. `$AIDA_BIN` counts as an invocation.
// trace:TASK-1717 | ai:claude
fn aida_writer_call(body: &str) -> Option<String> {
    for raw in body.lines() {
        let line = raw.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        if line.contains("AIDA_BIN") {
            return Some(line.to_string());
        }
        let bytes = line.as_bytes();
        let mut from = 0;
        while let Some(off) = line[from..].find("aida") {
            let at = from + off;
            let end = at + 4;
            from = end;
            let prev_ok = at == 0 || {
                let c = bytes[at - 1] as char;
                !(c.is_ascii_alphanumeric() || c == '_' || c == '-' || c == '.')
            };
            let next_ok = end == bytes.len() || {
                let c = bytes[end] as char;
                c.is_whitespace() || matches!(c, '"' | '\'' | ';' | '&' | '|' | ')' | '`')
            };
            if !(prev_ok && next_ok) {
                continue;
            }
            // Inside a quoted string (echo/printf prose, a path assigned to a
            // variable) the word is data, unless that string runs a command
            // substitution.
            if let Some(open) = quoted_from(&line[..at]) {
                let inside = &line[open..at];
                if !(inside.contains("$(") || inside.contains('`')) {
                    continue;
                }
            }
            let before = line[..at].trim_end();
            let rest = line[end..].trim_start();
            let probe = ["command -v", "which", "type"]
                .iter()
                .any(|p| before.ends_with(p));
            // `$(command -v aida) edit …` runs what the probe found.
            let probe_runs = probe
                && rest
                    .strip_prefix(')')
                    .map(|after| after.trim_start())
                    .is_some_and(|after| after.starts_with(|c: char| c.is_ascii_alphanumeric()));
            let internal = rest.starts_with("internal ");
            if (!probe || probe_runs) && !internal {
                return Some(line.to_string());
            }
        }
    }
    None
}

/// If the end of `prefix` is inside a quoted string, the byte offset where
/// that string's quote opened. Backslash escapes are honored outside single
/// quotes.
fn quoted_from(prefix: &str) -> Option<usize> {
    let mut open: Option<(char, usize)> = None;
    let mut escaped = false;
    for (i, c) in prefix.char_indices() {
        match open {
            Some(('\'', _)) => {
                if c == '\'' {
                    open = None;
                }
            }
            _ if escaped => escaped = false,
            _ if c == '\\' => escaped = true,
            Some(('"', _)) => {
                if c == '"' {
                    open = None;
                }
            }
            _ => {
                if c == '\'' || c == '"' {
                    open = Some((c, i));
                }
            }
        }
    }
    open.map(|(_, i)| i)
}

/// The variables the shipped commit-msg hook reads after it sources
/// `.aida/commit-config`: the only names that file may set. Anything else
/// (`PATH`, `IFS`, `BASH_ENV`, `ENV`, `LD_*`, `GIT_*`, `PS4`, ...) changes how
/// the hook's own commands run rather than configuring it.
// trace:BUG-1929 | ai:claude
const COMMIT_CONFIG_NAMES: &[&str] = &[
    "STRICT_MODE",
    "REQUIRE_REQ_FOR_FEAT",
    "REQUIRE_AI_TAG",
    "AIDA_COMMIT_STRICT",
    "AIDA_REQUIRE_REQ_FOR_FEAT",
    "AIDA_REQUIRE_AI_TAG",
    "AIDA_RELEASE",
];

/// A `.aida/commit-config` line that only sets a variable: blank, comment,
/// or `NAME=value` with a bare, single-quoted or expansion-free double-quoted
/// value, where `NAME` is one the commit-msg hook reads
/// ([`COMMIT_CONFIG_NAMES`]).
fn is_literal_config_line(line: &str) -> bool {
    // Bash separates words only on space and tab: `str::trim` would also
    // strip U+00A0, `\v`, `\f` and `\r`, which bash keeps as part of the
    // word (so `\u{a0}STRICT_MODE=./x` runs `./x`). Any other control or
    // non-ASCII character refuses the line.
    // trace:BUG-1929 | ai:claude
    const BLANK: [char; 2] = [' ', '\t'];
    if line
        .chars()
        .any(|c| !BLANK.contains(&c) && (!c.is_ascii() || c.is_ascii_control()))
    {
        return false;
    }
    let line = line.trim_matches(BLANK);
    if line.is_empty() || line.starts_with('#') {
        return true;
    }
    let line = line
        .strip_prefix("export ")
        .unwrap_or(line)
        .trim_matches(BLANK);
    let Some((name, value)) = line.split_once('=') else {
        return false;
    };
    // trace:BUG-1929 | ai:claude
    let name_ok = COMMIT_CONFIG_NAMES.contains(&name);
    let value = value.trim_end_matches(BLANK);
    let value_ok = if let Some(inner) = value.strip_prefix('\'').and_then(|v| v.strip_suffix('\''))
    {
        !inner.contains('\'')
    } else if let Some(inner) = value.strip_prefix('"').and_then(|v| v.strip_suffix('"')) {
        !inner.contains(['"', '$', '`', '\\'])
    } else {
        value
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "_.,:/+-@%".contains(c))
    };
    name_ok && value_ok
}

/// Every requirement object in the store, read strictly: an unreadable
/// directory, file or unparsable object is an error, never a skip. Store
/// writers that decide from the canonical objects (collision scans, conflict
/// preimages) use this instead of the tolerant `GitBackend::load`, which
/// warns and leaves a bad object out. A store with no `objects/` yet is empty.
// trace:TASK-1717 | ai:claude
pub fn load_requirements_strict(store: &Path) -> Result<Vec<crate::models::Requirement>> {
    let objects = store.join("objects");
    match std::fs::symlink_metadata(&objects) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(e).with_context(|| format!("Cannot inspect {}", objects.display())),
        Ok(_) => {}
    }
    crate::object_store::list_objects_strict(&objects)?
        .into_iter()
        .map(|(_, path)| crate::object_store::read_object_from_path(&path))
        .collect()
}

/// The git conflict marker `line` opens (`<<<<<<<`), separates (`=======`),
/// closes (`>>>>>>>`) or starts the diff3 base of (`|||||||`): the marker
/// alone, or followed by a space and a label. One predicate for the store
/// writers that refuse a conflicted object and the mandate history reader
/// that judges both sides of one already committed. `line` carries no line
/// terminator (as from [`str::lines`]).
// trace:BUG-2490 | ai:codex
// trace:BUG-2704 | ai:claude
pub fn conflict_marker(line: &str) -> Option<&'static str> {
    ["<<<<<<<", "=======", ">>>>>>>", "|||||||"]
        .into_iter()
        .find(|marker| {
            line.strip_prefix(marker)
                .is_some_and(|rest| rest.is_empty() || rest.starts_with(' '))
        })
}

// trace:BUG-2490 | ai:codex
fn validate_object_text(path: &str, text: &str) -> Result<()> {
    if text.lines().any(|line| conflict_marker(line).is_some()) {
        anyhow::bail!("store object {path} contains Git conflict markers; resolve the conflict before committing");
    }
    serde_yaml::from_str::<crate::models::Requirement>(text)
        .with_context(|| format!("store object {path} does not parse"))?;
    Ok(())
}

/// Full inventory for explicit diagnostics only. Hot commit paths validate
/// their selected blobs instead of parsing the whole store.
// trace:BUG-2490 | ai:codex
pub fn store_object_findings(repo: &Path) -> Vec<(PathBuf, String)> {
    let objects = repo.join("objects");
    if !objects.exists() {
        return Vec::new();
    }
    let paths = match crate::object_store::list_objects_strict(&objects) {
        Ok(paths) => paths,
        Err(e) => return vec![(objects, format!("{e:#}"))],
    };
    paths
        .into_iter()
        .filter_map(|(_, path)| {
            let result = std::fs::read_to_string(&path)
                .with_context(|| format!("cannot read store object {}", path.display()))
                .and_then(|text| validate_object_text(&path.display().to_string(), &text));
            result.err().map(|e| (path, format!("{e:#}")))
        })
        .collect()
}

/// Test helper for asserting the diagnostic inventory is empty.
#[cfg(test)]
// trace:BUG-2490 | ai:codex
fn validate_store_objects(repo: &Path) -> Result<()> {
    if let Some((_, error)) = store_object_findings(repo).into_iter().next() {
        anyhow::bail!(error);
    }
    Ok(())
}

/// Validate before whole-tree staging can erase unmerged index stages.
/// Call under the store writer lock, immediately before staging.
// trace:BUG-2490 | ai:codex
pub fn validate_pending_store_commit(repo: &Path) -> Result<()> {
    validate_store_index(repo)?;
    validate_pending_store_objects(repo)
}

// Pending sync stages all dirty/untracked files. --no-renames makes every
// record one path, including rename destinations, without quoted-name parsing.
// trace:BUG-2490 | ai:codex
fn validate_pending_store_objects(repo: &Path) -> Result<()> {
    let output = host_git_command(repo)
        .args([
            "status",
            "--porcelain=v1",
            "-z",
            "--untracked-files=all",
            "--no-renames",
        ])
        .output()?;
    anyhow::ensure!(
        output.status.success(),
        "cannot inspect pending store objects"
    );
    for row in std::str::from_utf8(&output.stdout)?
        .split('\0')
        .filter(|r| !r.is_empty())
    {
        let path = row.get(3..).context("invalid store status record")?;
        if is_spec_object_path(path) {
            match std::fs::read_to_string(repo.join(path)) {
                Ok(text) => validate_object_text(path, &text)?,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => {
                    return Err(e).with_context(|| format!("cannot read store object {path}"))
                }
            }
        }
    }
    Ok(())
}

// git commit -- <pathspec> uses worktree copies, including directory and glob
// pathspecs. Inspect only their tracked/untracked matches; deletions are valid.
// BUG-2704: public so a writer can refuse BEFORE staging, never leaving a
// conflicted object's bytes in the index for every later store commit.
// trace:BUG-2490 | ai:codex
// trace:BUG-2704 | ai:claude
pub fn validate_store_worktree_paths(repo: &Path, paths: &[&str]) -> Result<()> {
    let output = host_git_command(repo)
        .args([
            "ls-files",
            "--cached",
            "--others",
            "--exclude-standard",
            "-z",
            "--",
        ])
        .args(paths)
        .output()?;
    anyhow::ensure!(output.status.success(), "cannot inspect store commit paths");
    for path in std::str::from_utf8(&output.stdout)?
        .split('\0')
        .filter(|p| is_spec_object_path(p))
    {
        match std::fs::read_to_string(repo.join(path)) {
            Ok(text) => validate_object_text(path, &text)?,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(e).with_context(|| format!("cannot read store object {path}")),
        }
    }
    Ok(())
}

// Validate the actual staged bytes too: a clean worktree copy must not mask a
// corrupt staged object. Unmerged entries refuse before any commit attempt.
/// Refuse unmerged paths and invalid staged objects before staging can replace
/// conflict stages. Call while holding the store writer lock.
// trace:BUG-2490 | ai:codex
pub fn validate_store_index(repo: &Path) -> Result<()> {
    validate_store_index_paths(repo, None)
}

// trace:BUG-2490 | ai:codex
fn refuse_unmerged_store_paths(repo: &Path) -> Result<()> {
    let unmerged = git(repo, &["ls-files", "--unmerged"])?;
    anyhow::ensure!(
        unmerged.success,
        "cannot inspect unmerged store paths: {}",
        unmerged.stderr
    );
    anyhow::ensure!(
        unmerged.stdout.is_empty(),
        "unmerged store paths; resolve before committing: {}",
        unmerged.stdout
    );
    Ok(())
}

fn validate_store_index_paths(repo: &Path, paths: Option<&[&str]>) -> Result<()> {
    refuse_unmerged_store_paths(repo)?;
    let mut command = host_git_command(repo);
    command.args([
        "diff",
        "--cached",
        "--name-only",
        "--diff-filter=ACMRT",
        "-z",
        "--",
    ]);
    if let Some(paths) = paths {
        command.args(paths);
    }
    let output = command.output()?;
    if !output.status.success() {
        anyhow::bail!(
            "cannot inspect store index: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }
    let listing = std::str::from_utf8(&output.stdout)?;
    let paths: Vec<_> = listing
        .split('\0')
        .filter(|p| is_spec_object_path(p))
        .collect();
    if paths.is_empty() {
        return Ok(());
    }
    // Resolve index OIDs once, then read all blobs in one process. OIDs rather
    // than :path requests also support filenames containing newlines.
    // trace:BUG-2490 | ai:codex
    let mut command = host_git_command(repo);
    // Read the index once without expanding the dirty path set into argv.
    // trace:BUG-2490 | ai:codex
    command.args(["ls-files", "--stage", "-z"]);
    let selected: std::collections::HashSet<_> = paths.into_iter().collect();
    let index = command.output()?;
    anyhow::ensure!(index.status.success(), "cannot list staged store objects");
    let entries: Vec<_> = std::str::from_utf8(&index.stdout)?
        .split('\0')
        .filter(|row| !row.is_empty())
        .map(|row| -> Result<_> {
            let (meta, path) = row.split_once('\t').context("invalid index entry")?;
            let oid = meta
                .split_whitespace()
                .nth(1)
                .context("missing index OID")?;
            Ok((oid, path))
        })
        .collect::<Result<Vec<_>>>()?
        .into_iter()
        .filter(|(_, path)| selected.contains(path))
        .collect();
    use std::io::{BufRead, Read, Write};
    use std::process::Stdio;
    let mut child = host_git_command(repo)
        .args(["cat-file", "--batch"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    let mut input = child.stdin.take().context("missing batch stdin")?;
    let requests = entries
        .iter()
        .map(|(oid, _)| format!("{oid}\n"))
        .collect::<String>();
    // Drain stdout while sending requests so a bulk commit cannot fill both
    // pipes and deadlock. Closing stdin also makes empty/failed batches exit.
    let output = std::thread::scope(|scope| -> Result<_> {
        let writer = scope.spawn(move || input.write_all(requests.as_bytes()));
        let output = child.wait_with_output()?;
        writer
            .join()
            .map_err(|_| anyhow::anyhow!("batch input writer panicked"))??;
        Ok(output)
    })?;
    anyhow::ensure!(
        output.status.success(),
        "cannot read staged store blobs: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let mut blobs = std::io::Cursor::new(output.stdout);
    for (_, path) in entries {
        let mut header = String::new();
        blobs.read_line(&mut header)?;
        let fields: Vec<_> = header.split_whitespace().collect();
        anyhow::ensure!(
            fields.len() == 3 && fields[1] == "blob",
            "cannot read staged store object {path}"
        );
        let size: usize = fields[2].parse()?;
        let mut bytes = vec![0; size];
        blobs.read_exact(&mut bytes)?;
        let mut newline = [0];
        blobs.read_exact(&mut newline)?;
        anyhow::ensure!(newline == [b'\n'], "invalid batch delimiter for {path}");
        validate_object_text(
            path,
            std::str::from_utf8(&bytes)
                .with_context(|| format!("store object {path} is not UTF-8"))?,
        )?;
    }
    Ok(())
}

/// Assign agreed ids to every object that lacks one, and commit the result.
/// The whole run (counter read, object scan, writes, stage and commit) is one
/// store-writer transaction; called from inside an enclosing one (a pull)
/// it nests on the same lock.
// trace:TASK-1717 | ai:claude
pub fn merge_gate(store_path: &Path) -> Result<Vec<(String, String)>> {
    Ok(crate::git_ops::merge_gate_with_read_status(store_path)?.0)
}

/// Assignments and whether every listed object parsed in both passes.
pub type MergeGateReport = (Vec<(String, String)>, bool);

pub fn merge_gate_with_read_status(store_path: &Path) -> Result<MergeGateReport> {
    // trace:BUG-2017 | ai:codex — protect the core entry, not only CLI callers.
    crate::allocation_authority::require_global(store_path)?;
    crate::db::with_store_write_lock(store_path, || merge_gate_locked(store_path))
}

fn merge_gate_locked(store_path: &Path) -> Result<MergeGateReport> {
    // trace:BUG-2017 | ai:codex — check authority again at the write boundary.
    crate::allocation_authority::require_global(store_path)?;
    use crate::node::AgreedCounters;
    use crate::object_store;

    let objects_root = store_path.join("objects");
    let registry_dir = store_path.join("registry");

    let counters_path = registry_dir.join("agreed_counters.toml");
    let mut counters = AgreedCounters::default();

    // Find all objects without an agreed_id
    let files = object_store::list_objects(&objects_root)?;
    let mut pending = Vec::new();
    let mut floors = std::collections::BTreeMap::new();

    // BUG-82: collision guard. Build a set of every short id the store
    // already resolves to — spec_ids that are themselves in global form
    // (e.g. legacy `FR-140` migrated by FR-1-071), and every existing
    // agreed_id. Candidate agreed_ids that collide with this set get
    // skipped + retried so the counter walks past taken numbers instead
    // of overwriting them. Without this, merge-gate could (and did, in
    // PR-12) assign `TASK-34` to a node-aware req while `TASK-34` already
    // resolved to a different requirement. trace:BUG-82 | ai:claude
    //
    // BUG-1535: the set is now EVERY id any object answers to — every native
    // spec_id (not only global-form ones), every agreed_id, AND every object
    // file's name even when its YAML fails to parse. The pre-fix guard
    // `continue`d past an unreadable object, so its native id was never
    // reserved and could be handed out as someone else's agreed_id; seven
    // such collisions (BUG-34, STORY-41/42, TASK-31..34) reached the live
    // store. trace:BUG-1535 | ai:claude
    let (mut taken_short_ids, mut all_read) = collect_taken_short_ids_with_read_status(&files);

    for (_spec_id, path) in &files {
        let Ok(req) = object_store::read_object_from_path(path).inspect_err(|_| all_read = false)
        else {
            continue;
        };

        // A review entry gets no global number. trace:STORY-4655 | ai:claude
        if req.agreed_id.is_some() || crate::models::is_review_entry(&req) {
            continue; // already has an agreed ID, or never gets one
        }

        let spec_id = match &req.spec_id {
            Some(s) => s.clone(),
            None => continue,
        };

        // Skip reqs whose spec_id is ALREADY in global form (`<TYPE>-<SEQ>`,
        // e.g., `FR-140`). Without this guard, running merge-gate after
        // `aida db retire-legacy-ids` (FR-1-071) would re-assign new
        // agreed_ids to every previously-migrated req, creating fresh
        // divergence. trace:FR-1-071 | ai:claude
        if is_global_id_format(&spec_id) {
            continue;
        }

        floors
            .entry(req.req_type.default_prefix().to_owned())
            .or_default();
        pending.push((spec_id, req));
    }

    // trace:STORY-4648 | ai:codex — jump reservations once, before any writes.
    if !pending.is_empty() {
        // Read through `read_atomic` (TASK-346); a damaged file refuses
        // here, before any write, rather than counting as empty.
        // trace:STORY-4648 | ai:claude
        counters = AgreedCounters::load(store_path)?;
        crate::node::BlockRegistry::load(&registry_dir.join("blocks.yaml"))
            .context("cannot read registry/blocks.yaml")?
            .raise_floors(&mut floors);
        crate::allocation_lineage::PoolRegistry::load(store_path)
            .context("cannot read registry/pools.yaml")?
            .raise_floors(&mut floors);
    }

    let mut assignments = Vec::new();
    for (spec_id, req) in &mut pending {
        let type_prefix = req.req_type.default_prefix();
        let seen = counters.highest(type_prefix); // trace:STORY-4648 | ai:claude
        let counter = counters.counters.entry(type_prefix.to_owned()).or_default();
        *counter = (*counter)
            .max(seen)
            .max(u32::try_from(floors[type_prefix])?);
        let mut next = || {
            *counter = counter
                .checked_add(1)
                .filter(|n| *n <= crate::node::MAX_AGREED_NUMBER)
                .with_context(|| format!("merge-gate: {type_prefix} ID space exhausted"))?;
            Ok::<_, anyhow::Error>(AgreedCounters::format_agreed_id(type_prefix, *counter))
        };

        // BUG-82: walk past any candidate that already resolves to an
        // existing requirement. Cap the retries so a pathologically
        // dense counter range can't loop forever; 1000 is far above
        // any real-world collision rate. Log skips to stderr so the
        // gap in the counter sequence is visible. trace:BUG-82 | ai:claude
        let mut agreed = next()?;
        let mut skipped: Vec<String> = Vec::new();
        // BUG-1535: bound the walk by the taken-set size, not a fixed 1000.
        // Pigeonhole: at most `taken.len()` consecutive candidates can be
        // taken, so this always lands on a free id. A fixed cap bailed on a
        // store whose counter lags a dense block-dispensed range (the live
        // store's BUG counter sits at 34 with ~1,500 BUG ids allocated).
        // trace:BUG-1535 | ai:claude
        for _ in 0..=taken_short_ids.len() {
            if !taken_short_ids.contains(&crate::id_identity::id_key(&agreed)) {
                break;
            }
            skipped.push(agreed.clone());
            agreed = next()?;
        }
        if taken_short_ids.contains(&crate::id_identity::id_key(&agreed)) {
            anyhow::bail!(
                "merge-gate collision guard: walked every candidate for prefix `{}` \
                 without finding a free agreed-id (last tried: {}); aborting before \
                 assigning a collision",
                type_prefix,
                agreed
            );
        }
        if !skipped.is_empty() {
            eprintln!(
                "  ⚠ merge-gate: skipped {} agreed-id candidate(s) already in use when gating {} → {} ({})",
                skipped.len(),
                spec_id,
                agreed,
                if skipped.len() > 6 {
                    format!(
                        "{}, \u{2026}, {}",
                        skipped[..3].join(", "),
                        skipped[skipped.len() - 2..].join(", ")
                    )
                } else {
                    skipped.join(", ")
                }
            );
        }

        // Reserve this id so a later iteration of THIS merge-gate run
        // doesn't double-allocate it.
        taken_short_ids.insert(crate::id_identity::id_key(&agreed));

        let prior = req.clone(); // trace:STORY-1674 | ai:codex
        req.agreed_id = Some(agreed.clone());
        crate::provenance::stamp_write(
            req,
            Some(&prior),
            &crate::provenance::WriteContext::capture(),
        )?;
        assignments.push((spec_id.clone(), agreed));
    }

    // Save updated counters, stage, and commit — but ONLY when this run
    // actually assigned something. Counters advance solely inside the
    // assignment loop, so an empty run means the counters are unchanged;
    // the pre-fix unconditional rewrite (with no commit on the empty
    // path) left `registry/agreed_counters.toml` dirty after every
    // no-op auto-gate ride on `aida pull`, tripping the drain preflight's
    // "orphan store has uncommitted changes; skipping pull" warning.
    // Every counters write is now committed in the same breath
    // (commit-through, like requirement writes).
    // trace:BUG-762 | ai:claude
    if !assignments.is_empty() {
        std::fs::create_dir_all(&registry_dir)?;
        for (_, req) in pending {
            object_store::write_object(&objects_root, &req)?;
        }
        let content = toml::to_string_pretty(&counters)?;
        // Atomic write: concurrent `aida add` from parallel sessions tears the
        // counter file; a torn counter double-allocates IDs. trace:TASK-331 | ai:claude
        crate::write_atomic(&counters_path, content)?;

        // Stage and commit
        add_all(store_path, "objects")?;
        add(store_path, &["registry/agreed_counters.toml"])?;
        let msg = format!(
            "chore(merge-gate): assign {} agreed ID(s)",
            assignments.len()
        );
        commit(store_path, &msg)?;
    }

    Ok((assignments, all_read))
}

/// Commit pending `objects/` and `metadata.yaml` changes and publish them.
///
/// Stage and commit run under the store write lock, which also captures the
/// exact commit to push. The push runs after the lock is released and names
/// that commit, never the moving branch. On rejection the lock is taken
/// again, the current store is rebased onto the remote (keeping any commit
/// another writer made meanwhile), and the new head is pushed.
///
/// This publishes, so it must be called OUTSIDE any store-writer transaction
/// on this thread: a caller holding the store write lock gets an error before
/// anything is staged (its lock is never released for it). A writer that
/// changes store files writes them in its own transaction, ends it, then
/// calls this; the stage/commit here re-reads the files under a fresh lock.
// trace:TASK-1717 | ai:claude
pub fn sync_objects(aida_repo: &Path, message: &str) -> Result<bool> {
    anyhow::ensure!(
        !crate::db::any_store_write_lock_held(),
        "sync_objects publishes to origin and cannot run inside a store-writer transaction: \
         commit inside the transaction and publish after it ends"
    );
    let committed = crate::db::with_store_write_lock(aida_repo, || {
        let branch = current_branch(aida_repo).unwrap_or_else(|_| "main".to_string());

        // Stage spec objects and their separately stored opt-in provenance.
        // trace:STORY-1468 | ai:codex
        add_all(aida_repo, "objects")?;
        if aida_repo.join("metadata.yaml").exists() {
            add(aida_repo, &["metadata.yaml"])?;
        }

        if aida_repo.join("provenance/origin-prompts").is_dir() {
            add_all(aida_repo, "provenance/origin-prompts")?;
        }
        // Commit
        if !commit(aida_repo, message)? {
            return Ok(None); // nothing to sync
        }
        Ok(Some((branch, head_sha(aida_repo)?)))
    })?;
    let Some((branch, mut sha)) = committed else {
        return Ok(false);
    };

    // Push — retry with pull on rejection
    for _attempt in 0..MAX_CAS_RETRIES {
        match push_exact(aida_repo, "origin", &sha, &branch)? {
            true => return Ok(true),
            false => {
                sha = crate::db::with_store_write_lock(aida_repo, || {
                    // trace:BUG-2490 | ai:codex — preserve pending changes before publication retry.
                    pull_rebase_store_retry(aida_repo, "origin", &branch)?;
                    head_sha(aida_repo)
                })?;
            }
        }
    }

    anyhow::bail!("Sync failed after {} push attempts", MAX_CAS_RETRIES);
}

#[cfg(test)]
mod tests {
    // trace:BUG-2017 | ai:codex — old git-operation fixtures model HOME.
    fn home_fixture_init(path: &std::path::Path) -> anyhow::Result<()> {
        super::init(path)?;
        let common = crate::allocation_authority::common_dir(path)?;
        std::fs::write(
            common.join(crate::allocation_authority::CONFIG_FILE),
            "version=1\nauthoritative=true\n",
        )?;
        Ok(())
    }
    // trace:BUG-2017 | ai:codex — existing promotion fixtures model authoritative HOME.
    fn home_fixture_merge_gate(store: &std::path::Path) -> anyhow::Result<Vec<(String, String)>> {
        let common = crate::allocation_authority::common_dir(store)?;
        std::fs::write(
            common.join(crate::allocation_authority::CONFIG_FILE),
            "version=1\nauthoritative=true\n",
        )?;
        super::merge_gate(store)
    }
    use super::*;
    use std::path::PathBuf;
    use std::process::Command;

    fn run_git(cwd: &Path, args: &[&str]) -> String {
        let output = crate::test_git::git_command()
            .current_dir(cwd)
            .args(args)
            .output()
            .unwrap_or_else(|e| panic!("failed to run git {args:?} in {}: {e}", cwd.display()));
        assert!(
            output.status.success(),
            "git {args:?} failed in {}\nstdout:\n{}\nstderr:\n{}",
            cwd.display(),
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8_lossy(&output.stdout).trim().to_string()
    }

    // trace:BUG-2599 BUG-2601 | ai:codex
    #[test]
    fn bug2601_cache_ancestry_accepts_more_than_64_commits() {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path();
        init(repo).unwrap();
        configure_user(repo, "Test", "test@example.com").unwrap();
        assert!(
            git(repo, &["commit", "--allow-empty", "-m", "root"])
                .unwrap()
                .success
        );
        let root = head_sha(repo).unwrap();
        let budget = std::time::Duration::from_secs(2);
        assert!(is_recent_cache_ancestor(repo, &root, &root, budget).unwrap());
        assert!(!is_recent_cache_ancestor(repo, &root, &root, std::time::Duration::ZERO).unwrap());
        assert!(!is_recent_cache_ancestor(repo, "missing", &root, budget).unwrap());
        assert!(!is_recent_cache_ancestor(repo, &root, "missing", budget).unwrap());
        for _ in 0..143 {
            assert!(
                git(repo, &["commit", "--allow-empty", "-m", "advance"])
                    .unwrap()
                    .success
            );
        }
        let tip = head_sha(repo).unwrap();
        assert!(is_ancestor(repo, &root, &tip).unwrap());
        assert!(is_recent_cache_ancestor(repo, &root, &tip, budget).unwrap());
    }

    /// BUG-2127: a budget the spawn alone used up is a timeout, even when the
    /// child finished before the first poll; a budget that allows the delay
    /// still returns the real answer.
    // trace:BUG-2127 | ai:claude
    #[test]
    fn is_ancestor_with_timeout_honours_a_budget_spent_before_the_first_poll() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = tmp.path();
        run_git(repo, &["init", "-q", "-b", "main"]);
        run_git(repo, &["config", "user.email", "aida@example.invalid"]);
        run_git(repo, &["config", "user.name", "AIDA Test"]);
        run_git(repo, &["commit", "-q", "--allow-empty", "-m", "a"]);
        let head = run_git(repo, &["rev-parse", "HEAD"]);
        ANCESTOR_CHECK_SPAWN_DELAY.with(|d| d.set(std::time::Duration::from_millis(300)));
        let spent =
            is_ancestor_with_timeout(repo, &head, &head, std::time::Duration::from_nanos(1));
        let ample =
            is_ancestor_with_timeout(repo, &head, &head, std::time::Duration::from_secs(30));
        ANCESTOR_CHECK_SPAWN_DELAY.with(|d| d.set(std::time::Duration::ZERO));
        assert!(
            spent.is_err(),
            "a 1 ns budget was reported as met: {spent:?}"
        );
        assert!(ample.unwrap(), "HEAD is its own ancestor");
    }

    /// TASK-2163: origin's default branch keeps every segment after
    /// `origin/` — `release/x` stays `release/x`, matching the main guard's
    /// `${default_branch#origin/}` — and is `None` when origin/HEAD is unset.
    // trace:TASK-2163 | ai:claude
    #[test]
    fn origin_default_branch_keeps_a_slash_containing_name() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = tmp.path();
        run_git(repo, &["init", "-q", "-b", "main"]);
        run_git(repo, &["config", "user.email", "aida@example.invalid"]);
        run_git(repo, &["config", "user.name", "AIDA Test"]);
        run_git(repo, &["commit", "-q", "--allow-empty", "-m", "a"]);
        assert_eq!(origin_default_branch(repo), None);
        assert_eq!(default_branch_name(repo), "main");
        run_git(
            repo,
            &["update-ref", "refs/remotes/origin/release/x", "HEAD"],
        );
        run_git(
            repo,
            &[
                "symbolic-ref",
                "refs/remotes/origin/HEAD",
                "refs/remotes/origin/release/x",
            ],
        );
        assert_eq!(origin_default_branch(repo).as_deref(), Some("release/x"));
        assert_eq!(default_branch_name(repo), "release/x");
    }

    // trace:BUG-1677 | ai:claude — an exclude file that exists but cannot be
    // read must not be treated as empty and overwritten with only our entries.

    /// BUG-1947: a git failure while checking for changes is a salvage
    /// error, never "clean", so pool acquire skips the tree instead of
    /// resetting it with nothing saved.
    // trace:BUG-1947 | ai:claude
    #[test]
    fn preserve_dirty_worktree_errors_when_git_cannot_read_the_tree() {
        let dir = tempfile::tempdir().unwrap();
        let gone = dir.path().join("no-such-worktree");
        let salvage = dir.path().join("salvage");
        let err = preserve_dirty_worktree(&gone, &salvage, "spec-1")
            .expect_err("a git error must not read as a clean tree");
        assert!(format!("{err:#}").contains("git status"), "{err:#}");
        assert!(!salvage.exists(), "no patch is written");
    }
    #[test]
    fn bug_1677_append_exclude_entries_refuses_an_unreadable_exclude_file() {
        let tmp = tempfile::tempdir().unwrap();
        let exclude_path = tmp.path().join("info").join("exclude");
        std::fs::create_dir_all(&exclude_path).unwrap();
        let err = append_exclude_entries(&exclude_path, &[".aida/*.lock"]).unwrap_err();
        assert!(err.to_string().contains("read "), "{err:#}");
        assert!(exclude_path.is_dir(), "nothing may be written over it");
        assert!(std::fs::read_dir(&exclude_path).unwrap().next().is_none());

        // The absent case is still the empty file: entries are appended.
        let fresh = tmp.path().join("fresh").join("exclude");
        assert!(append_exclude_entries(&fresh, &[".aida/*.lock"]).unwrap());
        assert_eq!(std::fs::read_to_string(&fresh).unwrap(), ".aida/*.lock\n");
    }

    // trace:STORY-2630 | ai:codex
    #[cfg(target_os = "linux")]
    fn clone_exclude_fixture() -> (tempfile::TempDir, PathBuf) {
        let tmp = tempfile::tempdir().unwrap();
        let clone = tmp.path().join("aida-seat-exclude-test");
        std::fs::create_dir_all(clone.join(".git/info")).unwrap();
        assert_eq!(
            crate::seat_clone_detect::seat_clone_root(&clone),
            Some(clone.clone())
        );
        (tmp, clone)
    }

    // trace:STORY-2630 | ai:codex
    #[cfg(target_os = "linux")]
    #[test]
    fn clone_runtime_exclude_refuses_symlinked_exclude_without_copying_secret() {
        let (tmp, clone) = clone_exclude_fixture();
        let outside = tmp.path().join("secret");
        std::fs::write(&outside, "outside secret\n").unwrap();
        let exclude = clone.join(".git/info/exclude");
        std::os::unix::fs::symlink(&outside, &exclude).unwrap();

        assert!(ensure_aida_runtime_excluded(&clone).is_err());
        assert!(
            exclude.is_symlink(),
            "secret must not be copied into the clone"
        );
        assert_eq!(std::fs::read_link(&exclude).unwrap(), outside);
        assert_eq!(
            std::fs::read_to_string(&outside).unwrap(),
            "outside secret\n"
        );
        assert_eq!(
            std::fs::read_dir(clone.join(".git/info")).unwrap().count(),
            1
        );
    }

    // trace:STORY-2630 | ai:codex
    #[cfg(target_os = "linux")]
    #[test]
    fn clone_runtime_exclude_refuses_symlinked_info_without_outside_writes() {
        let (tmp, clone) = clone_exclude_fixture();
        let outside = tmp.path().join("outside");
        std::fs::create_dir(&outside).unwrap();
        let info = clone.join(".git/info");
        std::fs::remove_dir(&info).unwrap();
        std::os::unix::fs::symlink(&outside, &info).unwrap();

        assert!(ensure_aida_runtime_excluded(&clone).is_err());
        assert!(info.is_symlink());
        assert!(std::fs::read_dir(&outside).unwrap().next().is_none());
    }

    // trace:STORY-2630 | ai:codex
    #[cfg(target_os = "linux")]
    #[test]
    fn clone_runtime_exclude_preserves_rules_and_repairs_absent_file_idempotently() {
        let (_tmp, clone) = clone_exclude_fixture();
        let exclude = clone.join(".git/info/exclude");
        assert!(ensure_aida_runtime_excluded(&clone).unwrap());
        assert!(!ensure_aida_runtime_excluded(&clone).unwrap());
        std::fs::write(&exclude, "# user rules\nkeep/\n.aida/\n").unwrap();
        assert!(ensure_aida_runtime_excluded(&clone).unwrap());
        let contents = std::fs::read_to_string(&exclude).unwrap();
        assert!(contents.starts_with("# user rules\nkeep/\n/.aida/*\n"));
        assert!(contents.lines().any(|line| line == ".codegraph"));
        assert!(!ensure_aida_runtime_excluded(&clone).unwrap());
        assert_eq!(
            std::fs::read_dir(clone.join(".git/info")).unwrap().count(),
            1
        );
    }

    #[test]
    fn aida_runtime_excludes_hide_materialized_worktree_state() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = tmp.path().join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        run_git(&repo, &["init", "-q", "-b", "main"]);
        run_git(&repo, &["config", "user.email", "aida@example.invalid"]);
        run_git(&repo, &["config", "user.name", "AIDA Test"]);
        std::fs::write(repo.join("README.md"), "seed\n").unwrap();
        run_git(&repo, &["add", "-A"]);
        run_git(&repo, &["commit", "-qm", "seed"]);

        let worktree = tmp.path().join("repo-bug914");
        run_git(
            &repo,
            &[
                "worktree",
                "add",
                "-q",
                "-b",
                "bug-914",
                worktree.to_str().unwrap(),
                "HEAD",
            ],
        );

        let changed = ensure_aida_runtime_excluded(&worktree).unwrap();
        assert!(changed, "first exclude write should append entries");
        let second = ensure_aida_runtime_excluded(&worktree).unwrap();
        assert!(!second, "second exclude write should be idempotent");

        std::fs::create_dir_all(worktree.join(".aida/sessions")).unwrap();
        std::fs::create_dir_all(worktree.join(".aida-store/objects")).unwrap();
        // trace:STORY-2630 | ai:codex
        std::fs::create_dir(repo.join(".codegraph")).unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(repo.join(".codegraph"), worktree.join(".codegraph")).unwrap();

        assert!(
            !worktree.join(".gitignore").exists(),
            "runtime excludes must not touch product .gitignore"
        );
        let status = run_git(&worktree, &["status", "--short"]);
        assert_eq!(
            status, "",
            "AIDA runtime paths must not show as stageable worktree changes"
        );

        let exclude_path = run_git(&worktree, &["rev-parse", "--git-path", "info/exclude"]);
        let exclude_path = if Path::new(&exclude_path).is_absolute() {
            PathBuf::from(exclude_path)
        } else {
            worktree.join(exclude_path)
        };
        let exclude = std::fs::read_to_string(exclude_path).unwrap();
        assert!(exclude.lines().any(|line| line.trim() == "/.aida/*"));
        assert!(!exclude.lines().any(|line| line.trim() == ".aida/"));
        assert!(exclude.lines().any(|line| line.trim() == ".aida-store"));
        assert!(exclude.lines().any(|line| line.trim() == ".aida-store/"));
    }

    /// `git check-ignore --no-index -q`: true when `rel` is ignored.
    fn bug_2141_ignored(worktree: &Path, rel: &str) -> bool {
        crate::test_git::git_command()
            .current_dir(worktree)
            .args(["check-ignore", "--no-index", "-q", rel])
            .status()
            .unwrap()
            .success()
    }

    /// A repo + linked worktree whose tracked `.gitignore` mirrors AIDA's
    /// deny-by-default `.aida/*` with the discipline/config re-includes.
    fn bug_2141_repo(tmp: &Path) -> (PathBuf, PathBuf) {
        let repo = tmp.join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        run_git(&repo, &["init", "-q", "-b", "main"]);
        run_git(&repo, &["config", "user.email", "aida@example.invalid"]);
        run_git(&repo, &["config", "user.name", "AIDA Test"]);
        std::fs::write(
            repo.join(".gitignore"),
            ".aida/*\n!.aida/config.toml\n!.aida/discipline/\n!.aida/discipline/**\n",
        )
        .unwrap();
        run_git(&repo, &["add", "-A"]);
        run_git(&repo, &["commit", "-qm", "seed"]);
        let worktree = tmp.join("repo-bug2141");
        run_git(
            &repo,
            &[
                "worktree",
                "add",
                "-q",
                "-b",
                "bug-2141",
                worktree.to_str().unwrap(),
                "HEAD",
            ],
        );
        (repo, worktree)
    }

    // trace:BUG-2141 | ai:claude
    #[test]
    fn bug_2141_runtime_exclude_leaves_tracked_aida_dirs_addable() {
        let tmp = tempfile::tempdir().unwrap();
        let (repo, worktree) = bug_2141_repo(tmp.path());
        assert!(ensure_aida_runtime_excluded(&worktree).unwrap());

        for root in [&repo, &worktree] {
            std::fs::create_dir_all(root.join("aida-core/templates/.aida/discipline")).unwrap();
            std::fs::write(
                root.join("aida-core/templates/.aida/discipline/new.md"),
                "x\n",
            )
            .unwrap();
            std::fs::create_dir_all(root.join(".aida/discipline")).unwrap();
            std::fs::write(root.join(".aida/discipline/new.md"), "x\n").unwrap();
            std::fs::create_dir_all(root.join(".aida/sessions")).unwrap();
            std::fs::write(root.join(".aida/sessions/s.json"), "{}\n").unwrap();
            std::fs::write(root.join(".aida/store.lock"), "").unwrap();

            for addable in [
                "aida-core/templates/.aida/discipline/new.md",
                ".aida/discipline/new.md",
                ".aida/config.toml",
            ] {
                assert!(
                    !bug_2141_ignored(root, addable),
                    "{addable} must stay addable in {}",
                    root.display()
                );
            }
            for runtime in [".aida/sessions/s.json", ".aida/store.lock"] {
                assert!(
                    bug_2141_ignored(root, runtime),
                    "{runtime} must stay ignored in {}",
                    root.display()
                );
            }
            run_git(root, &["add", "-A"]);
            let staged = run_git(root, &["diff", "--cached", "--name-only"]);
            assert!(
                staged.contains("aida-core/templates/.aida/discipline/new.md"),
                "{staged}"
            );
            assert!(staged.contains(".aida/discipline/new.md"), "{staged}");
            assert!(!staged.contains("sessions"), "{staged}");
        }
    }

    // trace:BUG-2141 | ai:claude
    #[test]
    fn bug_2141_runtime_exclude_hides_root_aida_without_gitignore() {
        // BUG-914's case: a repo that does not commit AIDA scaffolding.
        let tmp = tempfile::tempdir().unwrap();
        let (repo, worktree) = bug_2141_repo(tmp.path());
        run_git(&repo, &["rm", "-q", ".gitignore"]);
        run_git(&repo, &["commit", "-qm", "drop gitignore"]);
        run_git(&worktree, &["checkout", "-q", "main", "--detach"]);
        assert!(ensure_aida_runtime_excluded(&worktree).unwrap());
        std::fs::create_dir_all(worktree.join(".aida/discipline")).unwrap();
        std::fs::write(worktree.join(".aida/config.toml"), "").unwrap();
        std::fs::write(worktree.join(".aida/discipline/x.md"), "").unwrap();
        std::fs::create_dir_all(worktree.join(".aida/sessions")).unwrap();
        assert_eq!(run_git(&worktree, &["status", "--short", "-uall"]), "");
    }

    // trace:BUG-2141 | ai:claude
    #[test]
    fn bug_2141_migrates_legacy_unanchored_aida_line_in_place() {
        let tmp = tempfile::tempdir().unwrap();
        let (repo, worktree) = bug_2141_repo(tmp.path());
        let exclude_path = repo.join(".git/info/exclude");
        std::fs::write(
            &exclude_path,
            "# user\nfoo/\n.aida/\n.aida-store\n.aida-store/\n.aida-compete-*.log\nbar\n.aida/\n",
        )
        .unwrap();
        std::fs::create_dir_all(worktree.join(".aida/discipline")).unwrap();
        std::fs::write(worktree.join(".aida/discipline/new.md"), "").unwrap();
        assert!(bug_2141_ignored(&worktree, ".aida/discipline/new.md"));

        assert!(ensure_aida_runtime_excluded(&worktree).unwrap());
        let migrated = std::fs::read_to_string(&exclude_path).unwrap();
        assert_eq!(
            migrated,
            "# user\nfoo/\n/.aida/*\n.aida-store\n.aida-store/\n.aida-compete-*.log\nbar\n.codegraph\n"
        );
        assert!(!bug_2141_ignored(&worktree, ".aida/discipline/new.md"));

        assert!(!ensure_aida_runtime_excluded(&worktree).unwrap());
        assert_eq!(std::fs::read_to_string(&exclude_path).unwrap(), migrated);

        // Legacy line alongside an already-present anchored entry: dropped.
        std::fs::write(&exclude_path, "/.aida/*\n.aida/\n").unwrap();
        assert!(ensure_aida_runtime_excluded(&worktree).unwrap());
        let both = std::fs::read_to_string(&exclude_path).unwrap();
        assert_eq!(both.matches(".aida/").count(), 1, "{both}");
        assert!(both.starts_with("/.aida/*\n"), "{both}");
    }

    #[test]
    fn identity_redaction_substitutes_only_when_configured() {
        // BUG-724: safe-by-default. With no public config, the hostname passes
        // through but a raw email is REPLACED with the placeholder — the raw
        // corporate email can never reach the store without an explicit opt-in.
        let (h, e) =
            apply_identity_redaction("AZSD011Y7HN34D", Some("Joe@corp.example"), None, None);
        assert_eq!(h, "AZSD011Y7HN34D");
        assert_eq!(e.as_deref(), Some(REDACTED_EMAIL_PLACEHOLDER));

        // With both knobs set, the raw corporate identity is REPLACED — the
        // leak (raw email/hostname in the public-mirrored store) can't land.
        let (h, e) = apply_identity_redaction(
            "AZSD011Y7HN34D",
            Some("Joe@corp.example"),
            Some("spock"),
            Some("Joe.Mooney@work.example"),
        );
        assert_eq!(h, "spock", "corporate hostname must not survive");
        assert_eq!(e.as_deref(), Some("Joe.Mooney@work.example"));

        // Public hostname alone still redacts the hostname; a None raw email
        // stays None (no email invented).
        let (h, e) = apply_identity_redaction("corp-box", None, Some("spock"), None);
        assert_eq!(h, "spock");
        assert_eq!(e, None);
    }

    #[test]
    fn detect_identity_leaks_flags_only_raw_values_with_a_configured_alias() {
        // TASK-1122: a raw corporate email/hostname that landed in the store
        // BEFORE redaction was enabled is a leak; the public alias is not.
        let store = "nodes:\n  email: Joe@corp.example\n  host: AZSD011Y7HN34D\n\
                     other: Joe.Mooney@work.example\n";
        let leaks = detect_identity_leaks(
            store,
            Some("AZSD011Y7HN34D"),
            Some("Joe@corp.example"),
            Some("spock"),
            Some("Joe.Mooney@work.example"),
        );
        assert_eq!(leaks.len(), 2, "both raw host + email leaked: {leaks:?}");
        assert!(leaks.iter().any(|l| l.contains("Joe@corp.example")));
        assert!(leaks.iter().any(|l| l.contains("AZSD011Y7HN34D")));

        // No alias configured → nothing is a leak (redaction is opt-in).
        assert!(detect_identity_leaks(
            store,
            Some("AZSD011Y7HN34D"),
            Some("Joe@corp.example"),
            None,
            None
        )
        .is_empty());

        // Raw value not present in the store → no leak.
        let clean = "nodes:\n  email: Joe.Mooney@work.example\n  host: spock\n";
        assert!(detect_identity_leaks(
            clean,
            Some("AZSD011Y7HN34D"),
            Some("Joe@corp.example"),
            Some("spock"),
            Some("Joe.Mooney@work.example")
        )
        .is_empty());
    }

    #[test]
    fn commit_redaction_args_override_email_only_when_set() {
        // TASK-1122: with no public email configured, no `-c` override is added;
        // with one, the commit is authored via `-c user.email=<public>`.
        assert!(commit_redaction_args(None).is_empty());
        assert_eq!(
            commit_redaction_args(Some("public@example.com")),
            vec![
                "-c".to_string(),
                "user.email=public@example.com".to_string()
            ]
        );
    }

    #[test]
    fn test_init_and_is_git_repo() {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path().join("test-repo");

        assert!(!is_git_repo(&repo));
        home_fixture_init(&repo).unwrap();
        assert!(is_git_repo(&repo));
    }

    #[test]
    fn test_add_commit() {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path().join("test-repo");
        home_fixture_init(&repo).unwrap();
        configure_user(&repo, "Test User", "test@example.com").unwrap();

        // Create a file and commit
        std::fs::write(repo.join("test.txt"), "hello").unwrap();
        add(&repo, &["test.txt"]).unwrap();
        let committed = commit(&repo, "initial commit").unwrap();
        assert!(committed);

        // Nothing to commit now
        let committed2 = commit(&repo, "empty").unwrap();
        assert!(!committed2);
    }

    // TASK-1095: list_remotes reports every configured remote; empty on none.
    #[test]
    fn list_remotes_reports_configured_remotes() {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path().join("r");
        home_fixture_init(&repo).unwrap();
        assert!(list_remotes(&repo).is_empty(), "fresh repo has no remotes");

        git(
            &repo,
            &["remote", "add", "origin", "https://example.com/a.git"],
        )
        .unwrap();
        git(
            &repo,
            &["remote", "add", "gitlab", "https://example.com/b.git"],
        )
        .unwrap();
        let mut got = list_remotes(&repo);
        got.sort();
        assert_eq!(got, vec!["gitlab".to_string(), "origin".to_string()]);
    }

    // TASK-1095: ahead_behind counts left-only / right-only commits; None on a
    // missing ref so callers can degrade.
    #[test]
    fn ahead_behind_counts_divergence() {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path().join("r");
        home_fixture_init(&repo).unwrap();
        configure_user(&repo, "T", "t@example.com").unwrap();
        std::fs::write(repo.join("f"), "0").unwrap();
        add(&repo, &["f"]).unwrap();
        commit(&repo, "base").unwrap();

        // Two branches off the shared base (avoid depending on the default name).
        git(&repo, &["branch", "a"]).unwrap();
        git(&repo, &["branch", "b"]).unwrap();

        git(&repo, &["checkout", "a"]).unwrap();
        for i in 0..2 {
            std::fs::write(repo.join("f"), format!("a{i}")).unwrap();
            add(&repo, &["f"]).unwrap();
            commit(&repo, &format!("a{i}")).unwrap();
        }
        git(&repo, &["checkout", "b"]).unwrap();
        std::fs::write(repo.join("g"), "x").unwrap();
        add(&repo, &["g"]).unwrap();
        commit(&repo, "b0").unwrap();

        // a is 2 ahead of, 1 behind b.
        assert_eq!(ahead_behind(&repo, "a", "b"), Some((2, 1)));
        // Identical ref => in sync.
        assert_eq!(ahead_behind(&repo, "a", "a"), Some((0, 0)));
        // Missing ref => None (degrade path).
        assert_eq!(ahead_behind(&repo, "a", "does-not-exist"), None);
    }

    #[test]
    fn test_has_changes() {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path().join("test-repo");
        home_fixture_init(&repo).unwrap();
        configure_user(&repo, "Test User", "test@example.com").unwrap();

        // Initially no changes (empty repo)
        // Create and commit a file first
        std::fs::write(repo.join("test.txt"), "hello").unwrap();
        add(&repo, &["test.txt"]).unwrap();
        commit(&repo, "initial").unwrap();

        assert!(!has_changes(&repo).unwrap());

        // Modify the file
        std::fs::write(repo.join("test.txt"), "modified").unwrap();
        assert!(has_changes(&repo).unwrap());
    }

    // BUG-691: index-lock precheck sees a lock and clears when it goes away.
    // trace:BUG-691 | ai:claude
    #[test]
    fn test_index_lock_present_and_wait() {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path().join("test-repo");
        home_fixture_init(&repo).unwrap();
        configure_user(&repo, "Test User", "test@example.com").unwrap();
        std::fs::write(repo.join("test.txt"), "hello").unwrap();
        add(&repo, &["test.txt"]).unwrap();
        commit(&repo, "initial").unwrap();

        // No lock initially.
        assert!(!index_lock_present(&repo));
        assert!(wait_for_index_lock_clear(&repo, 3, 5));

        // Create a stale index.lock and confirm it is detected and the short
        // wait times out (returns false) rather than proceeding to stash.
        std::fs::write(repo.join(".git/index.lock"), "").unwrap();
        assert!(index_lock_present(&repo));
        assert!(
            !wait_for_index_lock_clear(&repo, 2, 5),
            "a held lock must make the precheck return false so the caller refuses \
             before stashing"
        );

        // Once cleared, the precheck passes.
        std::fs::remove_file(repo.join(".git/index.lock")).unwrap();
        assert!(!index_lock_present(&repo));
        assert!(wait_for_index_lock_clear(&repo, 3, 5));
    }

    // BUG-1164: unattended drains must recover from an abandoned store
    // `index.lock` before staging, instead of failing every later spec.
    // trace:BUG-1164 | ai:codex
    #[test]
    fn test_stale_index_lock_is_removed_before_store_write() {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path().join("test-repo");
        home_fixture_init(&repo).unwrap();
        configure_user(&repo, "Test User", "test@example.com").unwrap();
        std::fs::write(repo.join("f.txt"), "initial").unwrap();
        add(&repo, &["f.txt"]).unwrap();
        commit(&repo, "initial").unwrap();

        let lock = index_lock_path(&repo).expect("lock path");
        std::fs::write(&lock, "").unwrap();
        assert!(lock.exists());

        assert!(ensure_index_lock_clear_for_write(&repo, 1, 1).unwrap());
        assert!(!lock.exists(), "stale lock should be cleared");
    }

    // BUG-034: an abandoned `index.lock` (no live holder) left between staging
    // and committing must not fail the commit — `commit` and `commit_paths`
    // recover it the way `add` does.
    // trace:BUG-034 | ai:claude
    #[test]
    fn bug034_commit_recovers_a_stale_index_lock() {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path().join("test-repo");
        home_fixture_init(&repo).unwrap();
        configure_user(&repo, "Test User", "test@example.com").unwrap();
        let lock = index_lock_path(&repo).expect("lock path");

        std::fs::write(repo.join("f.txt"), "initial").unwrap();
        add(&repo, &["f.txt"]).unwrap();
        std::fs::write(&lock, "").unwrap();
        let mtime = std::fs::metadata(&lock).unwrap().modified().unwrap();
        LAST_INDEX_LOCK_WARNING.with(|last| *last.borrow_mut() = None);
        assert!(commit(&repo, "initial").unwrap());
        assert!(!lock.exists(), "stale lock should be cleared");
        // trace:BUG-HOME-041 | ai:claude
        let warning = LAST_INDEX_LOCK_WARNING.with(|last| last.borrow().clone());
        assert_eq!(
            warning.as_deref(),
            Some(stale_index_lock_warning(Some(mtime)).as_str())
        );
        assert!(
            warning
                .unwrap()
                .starts_with("removed stale store index.lock from 20"),
            "the warning names the lock's mtime"
        );

        std::fs::write(repo.join("f.txt"), "changed").unwrap();
        add(&repo, &["f.txt"]).unwrap();
        std::fs::write(&lock, "").unwrap();
        commit_paths(&repo, "change f", &["f.txt"]).unwrap();
        assert!(!lock.exists(), "stale lock should be cleared");
    }

    // BUG-1164: the `git add` wrapper itself performs the stale-lock recovery,
    // so all callers using the shared helper inherit the drain resilience.
    // trace:BUG-1164 | ai:codex
    #[test]
    fn test_add_recovers_abandoned_index_lock() {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path().join("test-repo");
        home_fixture_init(&repo).unwrap();
        configure_user(&repo, "Test User", "test@example.com").unwrap();
        std::fs::write(repo.join("f.txt"), "initial").unwrap();
        add(&repo, &["f.txt"]).unwrap();
        commit(&repo, "initial").unwrap();

        std::fs::write(repo.join("f.txt"), "changed").unwrap();
        let lock = index_lock_path(&repo).expect("lock path");
        std::fs::write(&lock, "").unwrap();

        add(&repo, &["f.txt"]).unwrap();
        assert!(!lock.exists(), "add should remove abandoned lock");
        commit(&repo, "changed").unwrap();
        assert!(!has_changes(&repo).unwrap());
    }

    // BUG-1164: linked worktree locks live under the common git dir
    // (`.git/worktrees/<name>/index.lock`), which is exactly where the
    // distributed `.aida-store` worktree can wedge.
    // trace:BUG-1164 | ai:codex
    #[test]
    fn test_add_recovers_linked_worktree_index_lock() {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path().join("main");
        let linked = dir.path().join("linked-store");
        home_fixture_init(&repo).unwrap();
        configure_user(&repo, "Test User", "test@example.com").unwrap();
        std::fs::write(repo.join("f.txt"), "initial").unwrap();
        add(&repo, &["f.txt"]).unwrap();
        commit(&repo, "initial").unwrap();
        git(
            &repo,
            &[
                "worktree",
                "add",
                "-b",
                "linked-store",
                linked.to_str().unwrap(),
            ],
        )
        .unwrap();

        let lock = index_lock_path(&linked).expect("linked lock path");
        assert!(
            !lock.starts_with(&linked),
            "linked worktree lock should resolve through the common git dir"
        );
        std::fs::write(linked.join("f.txt"), "changed").unwrap();
        std::fs::write(&lock, "").unwrap();

        add(&linked, &["f.txt"]).unwrap();
        assert!(!lock.exists(), "linked stale lock should be cleared");
        commit(&linked, "changed").unwrap();
        assert!(!has_changes(&linked).unwrap());
    }

    // BUG-691: a simulated update failure that stranded an autostash must be
    // restored — the working tree returns to its pre-pull (dirty) state, not
    // left stashed away. trace:BUG-691 | ai:claude
    #[test]
    fn test_restore_stranded_autostash_returns_worktree_to_pre_pull_state() {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path().join("test-repo");
        home_fixture_init(&repo).unwrap();
        configure_user(&repo, "Test User", "test@example.com").unwrap();
        // The stash pop below re-checks-out f.txt; on a runner with
        // core.autocrlf=true (GitHub's Windows image) that rewrites LF → CRLF
        // and the byte-exact assertion fails. Pin the test repo to LF so the
        // assertion is about the autostash restore, not the host's line-ending
        // policy. trace:BUG-1021 | ai:claude
        git(&repo, &["config", "core.autocrlf", "false"]).unwrap();
        std::fs::write(repo.join("f.txt"), "one\n").unwrap();
        add(&repo, &["f.txt"]).unwrap();
        commit(&repo, "initial").unwrap();

        // Snapshot the stash top before the "pull" — no stash yet.
        let pre = stash_top_sha(&repo);
        assert!(pre.is_none());

        // Dirty the tree (uncommitted work the user has not saved anywhere).
        std::fs::write(repo.join("f.txt"), "one\ndirty edit\n").unwrap();
        assert!(has_changes(&repo).unwrap());

        // Simulate exactly what git's autostash mechanism leaves behind when a
        // fast-forward fails mid-update: the dirty change is pushed onto the
        // stash stack with an "autostash" message, and the working tree is
        // clean (git had reset it before dying). This is the stranded state.
        let stashed = git(&repo, &["stash", "push", "-m", "autostash", "f.txt"]).unwrap();
        assert!(stashed.success, "stash push failed: {}", stashed.stderr);
        assert!(
            !has_changes(&repo).unwrap(),
            "precondition: working tree is clean while work sits in the stash"
        );
        assert!(stash_top_sha(&repo).is_some());

        // The fix restores it.
        let outcome = restore_stranded_autostash(&repo, pre.as_deref());
        assert!(
            matches!(outcome, AutostashRestore::Restored(_)),
            "expected Restored, got {outcome:?}"
        );

        // Working tree is back to its pre-pull (dirty) state...
        assert!(
            has_changes(&repo).unwrap(),
            "the autostash must be restored to the working tree, not left stashed"
        );
        let contents = std::fs::read_to_string(repo.join("f.txt")).unwrap();
        assert_eq!(contents, "one\ndirty edit\n");
        // ...and the stranded stash entry is gone.
        assert!(
            stash_top_sha(&repo).is_none(),
            "the restored autostash entry must be popped off the stack"
        );
    }

    // BUG-691: a pre-existing, unrelated stash the user made themselves must
    // NOT be touched when the pull did not actually strand anything.
    // trace:BUG-691 | ai:claude
    #[test]
    fn test_restore_stranded_autostash_leaves_unrelated_stash_alone() {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path().join("test-repo");
        home_fixture_init(&repo).unwrap();
        configure_user(&repo, "Test User", "test@example.com").unwrap();
        std::fs::write(repo.join("f.txt"), "one\n").unwrap();
        add(&repo, &["f.txt"]).unwrap();
        commit(&repo, "initial").unwrap();

        // User stashes some work of their own (normal "WIP on ..." message).
        std::fs::write(repo.join("f.txt"), "one\nmy wip\n").unwrap();
        let stashed = git(&repo, &["stash", "push", "f.txt"]).unwrap();
        assert!(stashed.success, "stash push failed: {}", stashed.stderr);
        let user_stash_top = stash_top_sha(&repo);
        assert!(user_stash_top.is_some());

        // A pull runs and fails but did NOT create a new autostash: the stash
        // top is unchanged from the pre-pull snapshot. Nothing must be popped.
        let outcome = restore_stranded_autostash(&repo, user_stash_top.as_deref());
        assert_eq!(outcome, AutostashRestore::Nothing);
        assert_eq!(
            stash_top_sha(&repo),
            user_stash_top,
            "an unrelated pre-existing stash must be left untouched"
        );
    }

    #[test]
    fn test_head_sha_and_branch() {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path().join("test-repo");
        home_fixture_init(&repo).unwrap();
        configure_user(&repo, "Test User", "test@example.com").unwrap();

        std::fs::write(repo.join("test.txt"), "hello").unwrap();
        add(&repo, &["test.txt"]).unwrap();
        commit(&repo, "initial").unwrap();

        let sha = head_sha(&repo).unwrap();
        assert!(!sha.is_empty());
        // trace:TASK-712 — head_sha returns the FULL 40-char SHA (no --short),
        // so the cache-staleness key is abbreviation-length-stable.
        assert_eq!(sha.len(), 40, "head_sha must be the full SHA, got {sha:?}");
        assert!(sha.bytes().all(|b| b.is_ascii_hexdigit()));

        let branch = current_branch(&repo).unwrap();
        // Could be "main" or "master" depending on git config
        assert!(!branch.is_empty());
    }

    // trace:BUG-1951 | ai:claude
    #[test]
    fn first_parent_sha_names_the_previous_commit_and_none_for_a_root() {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path().join("test-repo");
        home_fixture_init(&repo).unwrap();
        configure_user(&repo, "Test User", "test@example.com").unwrap();

        std::fs::write(repo.join("a.txt"), "a").unwrap();
        add(&repo, &["a.txt"]).unwrap();
        commit(&repo, "first").unwrap();
        let first = head_sha(&repo).unwrap();
        assert_eq!(first_parent_sha(&repo, &first), None, "root has no parent");

        std::fs::write(repo.join("b.txt"), "b").unwrap();
        add(&repo, &["b.txt"]).unwrap();
        commit(&repo, "second").unwrap();
        let second = head_sha(&repo).unwrap();
        assert_eq!(first_parent_sha(&repo, &second), Some(first));
        assert_eq!(first_parent_sha(&repo, ""), None);
    }

    /// Helper: create a bare remote and a working clone with an initial commit pushed.
    /// Returns (bare_path, work_path, branch_name).
    fn setup_remote_and_clone(dir: &Path, name: &str) -> (PathBuf, PathBuf, String) {
        let bare = dir.join(format!("{}.git", name));
        std::fs::create_dir_all(&bare).unwrap();
        git(&bare, &["init", "--bare"]).unwrap();

        let work = dir.join(name);
        home_fixture_init(&work).unwrap();
        configure_user(&work, "Test User", "test@example.com").unwrap();
        git(&work, &["remote", "add", "origin", bare.to_str().unwrap()]).unwrap();

        // Initial commit so the branch exists
        std::fs::write(work.join("README.md"), "# Test").unwrap();
        add(&work, &["README.md"]).unwrap();
        commit(&work, "initial").unwrap();
        let branch = current_branch(&work).unwrap();
        git(&work, &["push", "-u", "origin", &branch]).unwrap();

        (bare, work, branch)
    }

    #[test]
    fn test_push_to_local_bare_repo() {
        let dir = tempfile::tempdir().unwrap();
        let (_bare, work, branch) = setup_remote_and_clone(dir.path(), "push-test");

        // Add another file and push
        std::fs::write(work.join("second.txt"), "hello").unwrap();
        add(&work, &["second.txt"]).unwrap();
        commit(&work, "second commit").unwrap();
        let pushed = push(&work, "origin", &branch).unwrap();
        assert!(pushed);
    }

    // trace:BUG-3115 | ai:codex
    #[cfg(unix)]
    #[test]
    fn bug_3115_remote_head_rows() {
        let repo = std::env::current_dir().unwrap();
        // Only this exact-test child sees the scripted git on PATH.
        if !repo.ends_with("bug-3115-rows") {
            let dir = tempfile::tempdir().unwrap();
            let child = dir.path().join("bug-3115-rows");
            std::fs::create_dir(&child).unwrap();
            write_hook_file(&child.join("git"), b"#!/bin/sh\nexec /bin/cat reply\n").unwrap();
            let output = Command::new(std::env::current_exe().unwrap())
                .args(["--exact", "git_ops::tests::bug_3115_remote_head_rows"])
                .current_dir(&child)
                .env("PATH", &child)
                .output()
                .unwrap();
            let stdout = String::from_utf8_lossy(&output.stdout);
            assert!(
                output.status.success() && stdout.contains("1 passed"),
                "{stdout}"
            );
            return;
        }
        let lookup = |reply: &str| {
            std::fs::write(repo.join("reply"), reply).unwrap();
            remote_branch_head_sha_checked(&repo, "origin", "x")
        };
        let sha = "a".repeat(40);
        let exact = format!("{sha}\trefs/heads/x");
        let longer = format!("{}\trefs/heads/archive/refs/heads/x", "b".repeat(64));
        for rows in [format!("{exact}\n{longer}"), format!("{longer}\n{exact}")] {
            assert_eq!(lookup(&rows).unwrap(), Some(sha.clone()));
        }
        assert_eq!(lookup(&longer).unwrap(), None);
        assert_eq!(lookup("").unwrap(), None);
        for bad in ["broken", &exact, &format!("{exact}\textra")] {
            assert!(lookup(&format!("{exact}\n{bad}")).is_err(), "{bad}");
        }
        // A no-break space ends another branch's name, also while the store
        // write lock is held and git's answer comes through the other wrapper.
        // trace:BUG-3115 | ai:claude
        let spaced = format!("{}\trefs/heads/x\u{a0}", "c".repeat(40));
        let names = || {
            for (rows, short) in [
                (format!("{spaced}\n"), None),
                (format!("{exact}\n{spaced}\n"), Some(sha.clone())),
            ] {
                assert_eq!(lookup(&rows).unwrap(), short);
                let long = remote_branch_head_sha_checked(&repo, "origin", "x\u{a0}");
                assert_eq!(long.unwrap(), Some("c".repeat(40)));
            }
        };
        names();
        let _held = crate::db::acquire_store_write_lock(&repo).unwrap();
        assert!(crate::db::any_store_write_lock_held());
        names();
    }

    // TASK-857: `remote_branch_head_sha` is the lighter `aida add` network
    // floor — it resolves the remote branch head via `ls-remote` (no object
    // transfer) so the add path can SKIP a full `pull --rebase` when the local
    // store is already current. Verifies the three decision outcomes:
    //   * fresh after push → remote head == local HEAD (skip-the-pull case)
    //   * after a local-only commit → remote head != local HEAD (must-pull case)
    //   * unreachable remote → None (offline-tolerant case)
    // trace:TASK-857 | ai:claude
    #[test]
    fn test_remote_branch_head_sha() {
        let dir = tempfile::tempdir().unwrap();
        let (_bare, work, branch) = setup_remote_and_clone(dir.path(), "head-sha-test");

        // Just-pushed: the remote branch head must equal the local HEAD SHA,
        // and must be the full 40-char SHA (the comparison key the add path
        // uses). This is the steady-state "already current → skip pull" case.
        let local = head_sha(&work).unwrap();
        let remote = remote_branch_head_sha(&work, "origin", &branch)
            .expect("ls-remote should resolve the just-pushed branch head");
        assert_eq!(remote.len(), 40, "remote head SHA must be full length");
        assert_eq!(
            remote, local,
            "remote head must match local HEAD after push"
        );

        // Commit locally WITHOUT pushing → local HEAD advances, remote stays
        // put → the SHAs diverge, signalling the add path to do the heavy pull.
        std::fs::write(work.join("local-only.txt"), "ahead").unwrap();
        add(&work, &["local-only.txt"]).unwrap();
        commit(&work, "local only commit").unwrap();
        let local2 = head_sha(&work).unwrap();
        let remote2 = remote_branch_head_sha(&work, "origin", &branch).unwrap();
        assert_ne!(local2, remote2, "local HEAD advanced; remote unchanged");
        assert_eq!(
            remote2, remote,
            "remote head is unchanged until we actually push"
        );

        // Unreachable remote → None, so the add path treats it as "can't tell"
        // and degrades to a local-only file rather than erroring offline.
        let missing = dir.path().join("does-not-exist.git");
        git(&work, &["remote", "add", "void", missing.to_str().unwrap()]).unwrap();
        assert!(
            remote_branch_head_sha(&work, "void", &branch).is_none(),
            "an unreachable remote must yield None, not an error"
        );
    }

    #[test]
    fn test_register_node_local() {
        let dir = tempfile::tempdir().unwrap();
        let (bare, aida, _branch) = setup_remote_and_clone(dir.path(), "aida");

        // Register first node
        let node_id = register_node(&aida, 1, "test-laptop").unwrap();
        assert_eq!(node_id, "1");

        // Verify registry file exists
        assert!(aida.join("registry/nodes.toml").exists());

        // Verify local node config was saved
        assert!(aida.join(".aida/node.toml").exists());

        // Register another node (simulating a second clone)
        let aida2 = dir.path().join("aida2");
        git(dir.path(), &["clone", bare.to_str().unwrap(), "aida2"]).unwrap();
        configure_user(&aida2, "Alice", "alice@example.com").unwrap();
        crate::allocation_authority::home_fixture_backend(&aida2).unwrap();

        let node_id2 = register_node(&aida2, 2, "alice-dev").unwrap();
        assert_eq!(node_id2, "2");
    }

    /// FR-265: `register_node_remote_only` backfills a registry entry for some
    /// other (legacy) clone WITHOUT writing the local clone's `.aida/node.toml`
    /// and WITHOUT allocating blocks. The running clone keeps its own identity.
    /// trace:FR-265 | ai:claude
    #[test]
    fn test_register_node_remote_only_skips_local_identity() {
        let dir = tempfile::tempdir().unwrap();
        let (_bare, aida, _branch) = setup_remote_and_clone(dir.path(), "aida");

        // Sanity: no local node.toml before we start.
        let node_config_path = aida.join(".aida/node.toml");
        assert!(!node_config_path.exists());

        // Backfill node "2" (spock) from this clone.
        let id =
            register_node_remote_only(&aida, "2".into(), 2, "spock", "spock@example.com".into())
                .unwrap();
        assert_eq!(id, "2");

        // The registry entry exists with the backfilled provenance.
        let registry = crate::node::NodeRegistry::load(&aida.join("registry/nodes.toml")).unwrap();
        assert!(registry.is_registered("2"));
        let entry = registry.get("2").unwrap();
        assert_eq!(entry.hostname, "spock");
        assert_eq!(entry.email.as_deref(), Some("spock@example.com"));
        // clone_path must NOT point at the local clone — we don't know the
        // legacy clone's path, so it's left None.
        assert!(entry.clone_path.is_none());

        // Crucially: the local clone's identity file was NOT written.
        assert!(
            !node_config_path.exists(),
            "remote-only backfill must not write local .aida/node.toml"
        );

        // A second backfill of an already-registered id refuses.
        let err =
            register_node_remote_only(&aida, "2".into(), 2, "spock", "spock@example.com".into())
                .unwrap_err();
        assert!(err.to_string().contains("already in registry"));
    }

    #[test]
    fn test_suggest_free_node_id() {
        // trace:STORY-42 | ai:claude
        let dir = tempfile::tempdir().unwrap();
        let (_bare, aida, _branch) = setup_remote_and_clone(dir.path(), "aida");

        // No registry yet — any id is free.
        assert_eq!(
            suggest_free_node_id(&aida, "JM").unwrap(),
            NodeIdProbe::Free
        );

        // Manually seed a NodeRegistry with "JM" taken.
        std::fs::create_dir_all(aida.join("registry")).unwrap();
        let mut registry = crate::node::NodeRegistry::default();
        registry.register_specific("JM".into(), 1, "imac".into(), None);
        registry
            .save(&aida.join("registry").join("nodes.toml"))
            .unwrap();

        match suggest_free_node_id(&aida, "JM").unwrap() {
            NodeIdProbe::Taken { suggested } => assert_eq!(suggested, "JM2"),
            other => panic!("expected Taken, got {:?}", other),
        }

        // After "JM2" is also taken, suggestion advances to "JM3".
        let mut registry =
            crate::node::NodeRegistry::load(&aida.join("registry").join("nodes.toml")).unwrap();
        registry.register_specific("JM2".into(), 1, "spock".into(), None);
        registry
            .save(&aida.join("registry").join("nodes.toml"))
            .unwrap();

        match suggest_free_node_id(&aida, "JM").unwrap() {
            NodeIdProbe::Taken { suggested } => assert_eq!(suggested, "JM3"),
            other => panic!("expected Taken, got {:?}", other),
        }

        // Different prefix is still free.
        assert_eq!(
            suggest_free_node_id(&aida, "AL").unwrap(),
            NodeIdProbe::Free
        );
    }

    #[test]
    fn test_node_registration_refuses_a_node_label() {
        // trace:STORY-B6B1278890774EF993D2EBC327862470-078 | ai:claude
        let dir = tempfile::tempdir().unwrap();
        let (_bare, aida, _branch) = setup_remote_and_clone(dir.path(), "aida");
        let mut map = crate::node_alias::NodeAliasMap::default();
        map.set("HOME", "b6b1278890774ef993d2ebc327862470").unwrap();
        map.save(&aida).unwrap();

        // The auto-suffix probe treats a label as taken...
        match suggest_free_node_id(&aida, "HOME").unwrap() {
            NodeIdProbe::Taken { suggested } => assert_eq!(suggested, "HOME2"),
            other => panic!("expected Taken, got {:?}", other),
        }
        // ...and every registration path refuses it, naming the binding.
        let err = register_node_remote_only(&aida, "HOME".into(), 2, "spock", "s@x.com".into())
            .unwrap_err()
            .to_string();
        assert!(err.contains("node label HOME"), "{err}");
        let err = register_node_full(&aida, Some("home".into()), 1, "imac", None)
            .unwrap_err()
            .to_string();
        assert!(err.contains("b6b1278890774ef993d2ebc327862470"), "{err}");
    }

    // trace:STORY-4648 | ai:codex
    const LOCAL_STORY: &str = "STORY-b6b1278890774ef993d2ebc327862470-7";

    fn story_4648_store(blocks: &str, pools: &str, ids: &[&str]) -> tempfile::TempDir {
        use crate::models::{Requirement, RequirementType};
        let dir = tempfile::tempdir().unwrap();
        let store = dir.path();
        home_fixture_init(store).unwrap();
        configure_user(store, "Test", "test@example.com").unwrap();
        let registry = store.join("registry");
        std::fs::create_dir_all(&registry).unwrap();
        std::fs::write(
            registry.join("agreed_counters.toml"),
            "STORY=3300\nTASK=9\nBUG=5",
        )
        .unwrap();
        std::fs::write(registry.join("blocks.yaml"), blocks).unwrap();
        std::fs::write(registry.join("pools.yaml"), pools).unwrap();
        for id in ids {
            let mut req = Requirement::new(id.to_string(), String::new());
            req.spec_id = Some(id.to_string());
            req.req_type = if id.starts_with("TASK") {
                RequirementType::Task
            } else {
                RequirementType::Story
            };
            crate::object_store::write_object(&store.join("objects"), &req).unwrap();
        }
        add(store, &["."]).unwrap();
        commit(store, "seed").unwrap();
        dir
    }

    fn story_4648_block(node: &str, typ: &str, start: u32, end: u32, next: u32) -> String {
        format!("- node_id: '{node}'\n  owner: o\n  hostname: h\n  type_prefix: '{typ}'\n  range_start: {start}\n  range_end: {end}\n  next: {next}\n  allocated_at: 2026-01-01T00:00:00Z\n")
    }

    #[test]
    fn story_4648_reserved_ranges() {
        for (node, typ, next) in [
            ("b6b1278890774ef993d2ebc327862470", "STORY", 3350),
            ("b6b1278890774ef993d2ebc327862470", "story", 3350),
            ("other", "STORY", 3350),
            ("other", "STORY", 3383),
        ] {
            let blocks = format!(
                "blocks:\n{}{}{}",
                story_4648_block(node, typ, 3283, 3382, next),
                story_4648_block("other", "BUG", 3283, 3382, 3383),
                story_4648_block("earlier", "STORY", 3183, 3282, 3283)
            );
            let dir = story_4648_store(
                &blocks,
                "pools: []",
                &[LOCAL_STORY, "STORY-2-008", "TASK-2-001", "STORY-3301"],
            );
            let mut ids: Vec<_> = merge_gate(dir.path())
                .unwrap()
                .into_iter()
                .map(|(_, id)| id)
                .collect();
            ids.sort();
            assert_eq!(ids, ["STORY-3383", "STORY-3384", "TASK-10"], "{node} {typ}");
            let counters =
                std::fs::read_to_string(dir.path().join("registry/agreed_counters.toml")).unwrap();
            assert!(counters.lines().any(|line| line == "BUG = 5"));
            let head = head_sha(dir.path()).unwrap();
            assert!(merge_gate(dir.path()).unwrap().is_empty());
            assert_eq!(head_sha(dir.path()).unwrap(), head);
            assert!(!has_changes(dir.path()).unwrap());
        }
    }

    #[test]
    fn story_4648_grants_and_shared() {
        let pools = "pools:
- {pool_id: root, type_prefix: STORY, range_start: 1, range_end: 9000, holder_node: root, home_ref: main}
- {pool_id: hub, type_prefix: story, range_start: 20000, range_end: 29999, parent_pool_id: root, holder_node: hub, home_ref: hub}";
        let used = story_4648_block("other", "*", 3283, 6000, 3350);
        let unused = story_4648_block("third", "*", 9001, 9999, 9001);
        let bug = story_4648_block("other", "BUG", 1, 99, 7);
        for (blocks, task) in [
            (used.clone(), "TASK-6001"),
            (unused.clone(), "TASK-10000"),
            (bug.clone() + &unused, "TASK-10"),
            (used + &unused + &bug, "TASK-6001"),
        ] {
            let blocks = format!("blocks:\n{blocks}");
            let dir = story_4648_store(&blocks, pools, &[LOCAL_STORY, "TASK-2-001"]);
            let mut ids: Vec<_> = merge_gate(dir.path())
                .unwrap()
                .into_iter()
                .map(|(_, id)| id)
                .collect();
            ids.sort();
            assert_eq!(ids, ["STORY-30000", task]);
        }
    }

    #[test]
    fn story_4648_refuses_before_writes() {
        let to = |end| {
            let block = story_4648_block("other", "STORY", 3283, end, 3350);
            format!("blocks:\n{block}")
        };
        let (max, last) = (to(u32::MAX), to(u32::MAX - 1));
        for (blocks, pools, reason) in [
            ("blocks: [", "pools: []", "blocks.yaml"),
            ("blocks: []", "pools: [", "pools.yaml"),
            (&max, "pools: []", "exhausted"),
            (&last, "pools: []", "exhausted"),
        ] {
            let dir = story_4648_store(blocks, pools, &["TASK-2-001", LOCAL_STORY]);
            let head = head_sha(dir.path()).unwrap();
            let error = merge_gate(dir.path()).unwrap_err().to_string();
            assert!(error.contains(reason), "{error}");
            assert_eq!(head_sha(dir.path()).unwrap(), head);
            assert!(!has_changes(dir.path()).unwrap());
        }
    }

    /// A damaged counters file stops the gate only when a spec waits for a
    /// number, before any write; with nothing pending it changes nothing.
    /// After the repair the gate numbers above the higher of two keys.
    // trace:STORY-4648 | ai:claude
    #[test]
    fn story_4648_floor_gate_refuses_damaged_counters() {
        let counters = "registry/agreed_counters.toml";
        let damaged = [
            "STORY = [",
            "STORY = \"many\"",
            "STORY = -1",
            "<<<<<<< HEAD\nSTORY = 3300\n=======\nSTORY = 3301\n>>>>>>> theirs\n",
        ];
        for text in damaged {
            for ids in [&["STORY-3301"][..], &[LOCAL_STORY]] {
                let dir = story_4648_store("blocks: []", "pools: []", ids);
                std::fs::write(dir.path().join(counters), text).unwrap();
                add(dir.path(), &[counters]).unwrap();
                commit(dir.path(), "damage").unwrap();
                let head = head_sha(dir.path()).unwrap();
                let result = merge_gate(dir.path());
                if ids == [LOCAL_STORY] {
                    let err = result.unwrap_err().to_string();
                    assert!(err.contains("agreed_counters.toml"), "{err}");
                    assert!(err.contains("history") && !err.contains("delete"));
                } else {
                    assert!(result.unwrap().is_empty(), "{text:?}");
                }
                let now = std::fs::read_to_string(dir.path().join(counters)).unwrap();
                assert_eq!(now, text);
                assert_eq!(head_sha(dir.path()).unwrap(), head);
                assert!(!has_changes(dir.path()).unwrap());
                if ids == [LOCAL_STORY] {
                    std::fs::write(dir.path().join(counters), "story = 3400\nSTORY = 3300")
                        .unwrap();
                    let ids: Vec<_> = merge_gate(dir.path()).unwrap();
                    assert_eq!(ids, [(LOCAL_STORY.to_string(), "STORY-3401".into())]);
                }
            }
        }
    }

    /// BUG-82: merge_gate must skip agreed-id candidates that already
    /// resolve to an existing requirement. Seed the store with
    /// `TASK-1` in legacy global form (so it counts as a taken short
    /// id) and a fresh node-aware `TASK-2-001` waiting for gate. With
    /// the counter starting at 0, the naive next() would propose
    /// `TASK-1` — the guard must walk past it and assign `TASK-2`.
    /// trace:BUG-82 | ai:claude
    #[test]
    fn merge_gate_skips_existing_short_id_collisions() {
        use crate::models::{Requirement, RequirementType};
        use crate::object_store;

        let dir = tempfile::tempdir().unwrap();
        let store = dir.path().to_path_buf();
        let objects = store.join("objects");
        std::fs::create_dir_all(&objects).unwrap();

        // Existing requirement with a global-form spec_id `TASK-1`
        // (mimics the FR-1-071 legacy-migration state).
        let mut taken = Requirement::new("TASK-1".into(), String::new());
        taken.spec_id = Some("TASK-1".into());
        taken.req_type = RequirementType::Task;
        object_store::write_object(&objects, &taken).unwrap();

        // New requirement with node-aware spec_id, no agreed_id yet.
        let mut pending = Requirement::new("TASK-2-001".into(), String::new());
        pending.spec_id = Some("TASK-2-001".into());
        pending.req_type = RequirementType::Task;
        object_store::write_object(&objects, &pending).unwrap();

        // Init the store as a git repo so merge_gate's commit path
        // doesn't fail — merge_gate operates on store_path as a
        // workdir.
        home_fixture_init(&store).unwrap();
        configure_user(&store, "Test", "test@example.com").unwrap();

        let assignments = home_fixture_merge_gate(&store).unwrap();

        // Exactly one assignment: TASK-2-001 → TASK-2 (NOT TASK-1).
        assert_eq!(assignments.len(), 1, "exactly one gating expected");
        let (origin, agreed) = &assignments[0];
        assert_eq!(origin, "TASK-2-001");
        assert_eq!(
            agreed, "TASK-2",
            "must skip TASK-1 because it's already taken"
        );

        // Re-running merge_gate is idempotent now that the pending
        // req has been assigned (the legacy short-form TASK-1 is
        // skipped because is_global_id_format catches it before the
        // collision walk fires).
        let second = home_fixture_merge_gate(&store).unwrap();
        assert!(second.is_empty(), "second run should be a no-op");
    }

    /// BUG-82: when an EARLIER candidate from the same merge-gate run
    /// has already been assigned, the next candidate must also walk
    /// past it (within-run reservation). Seed with `TASK-1` taken,
    /// then two pending node-aware tasks; expect `TASK-2` and
    /// `TASK-3` assigned in order (no double-allocation of TASK-2).
    /// trace:BUG-82 | ai:claude
    #[test]
    fn merge_gate_reserves_within_run() {
        use crate::models::{Requirement, RequirementType};
        use crate::object_store;

        let dir = tempfile::tempdir().unwrap();
        let store = dir.path().to_path_buf();
        let objects = store.join("objects");
        std::fs::create_dir_all(&objects).unwrap();

        let mut taken = Requirement::new("TASK-1".into(), String::new());
        taken.spec_id = Some("TASK-1".into());
        taken.req_type = RequirementType::Task;
        object_store::write_object(&objects, &taken).unwrap();

        for s in &["TASK-2-001", "TASK-2-002"] {
            let mut r = Requirement::new(s.to_string(), String::new());
            r.spec_id = Some(s.to_string());
            r.req_type = RequirementType::Task;
            object_store::write_object(&objects, &r).unwrap();
        }

        home_fixture_init(&store).unwrap();
        configure_user(&store, "Test", "test@example.com").unwrap();

        let mut assignments = home_fixture_merge_gate(&store).unwrap();
        assignments.sort_by(|a, b| a.0.cmp(&b.0));
        assert_eq!(assignments.len(), 2);
        let agreed: Vec<&str> = assignments.iter().map(|(_, a)| a.as_str()).collect();
        // Both new ids must be free, and neither may equal TASK-1.
        for a in &agreed {
            assert!(*a != "TASK-1");
        }
        // Distinct → no within-run double-allocation.
        assert_ne!(agreed[0], agreed[1]);
    }

    /// BUG-1535: the live-store shape. A native `[test]` fixture holds
    /// `BUG-34` as its spec_id; a node-aware `BUG-2-081` awaits gating with
    /// the BUG counter at 33. The gate must skip `BUG-34` and assign
    /// `BUG-35` — never an id another object already answers to.
    // trace:BUG-1535 | ai:claude
    #[test]
    fn merge_gate_never_assigns_an_existing_native_spec_id() {
        use crate::models::{Requirement, RequirementType};
        use crate::object_store;

        let dir = tempfile::tempdir().unwrap();
        let store = dir.path().to_path_buf();
        let objects = store.join("objects");
        std::fs::create_dir_all(&objects).unwrap();
        std::fs::create_dir_all(store.join("registry")).unwrap();
        std::fs::write(store.join("registry/agreed_counters.toml"), "BUG = 33\n").unwrap();

        let mut fixture = Requirement::new("[test] fixture".into(), String::new());
        fixture.spec_id = Some("BUG-34".into());
        fixture.req_type = RequirementType::Bug;
        object_store::write_object(&objects, &fixture).unwrap();

        // An object whose agreed_id (not spec_id) is BUG-35 also reserves it.
        let mut gated = Requirement::new("already gated".into(), String::new());
        gated.spec_id = Some("BUG-2-080".into());
        gated.agreed_id = Some("bug-35".into());
        gated.req_type = RequirementType::Bug;
        object_store::write_object(&objects, &gated).unwrap();

        let mut pending = Requirement::new("real spec".into(), String::new());
        pending.spec_id = Some("BUG-2-081".into());
        pending.req_type = RequirementType::Bug;
        object_store::write_object(&objects, &pending).unwrap();

        home_fixture_init(&store).unwrap();
        configure_user(&store, "Test", "test@example.com").unwrap();

        let assignments = home_fixture_merge_gate(&store).unwrap();
        assert_eq!(
            assignments,
            vec![("BUG-2-081".to_string(), "BUG-36".to_string())],
            "BUG-34 (native) and BUG-35 (agreed, lower-case) are both taken"
        );
        // And the store is collision-free afterwards.
        let reqs: Vec<Requirement> = object_store::list_objects(&objects)
            .unwrap()
            .iter()
            .map(|(_, p)| object_store::read_object_from_path(p).unwrap())
            .collect();
        assert!(crate::id_collisions::find_requirement_id_collisions(reqs.iter()).is_empty());
    }

    /// AC2: merge-gate promotion treats a PADDED twin as taken. `BUG-0034`
    /// (spec id) and `BUG-035` (agreed id) hold 34 and 35, so the next free
    /// agreed id is `BUG-36`, never `BUG-34`/`BUG-35` beside a padded twin.
    // trace:BUG-B6B1278890774EF993D2EBC327862470-046 | ai:claude
    // trace:BUG-B6B1278890774EF993D2EBC327862470-046.ac5bd8aa | ai:claude
    #[test]
    fn bug_046_merge_gate_skips_padded_twins() {
        use crate::models::{Requirement, RequirementType};
        use crate::object_store;

        let dir = tempfile::tempdir().unwrap();
        let store = dir.path().to_path_buf();
        let objects = store.join("objects");
        std::fs::create_dir_all(&objects).unwrap();
        std::fs::create_dir_all(store.join("registry")).unwrap();
        std::fs::write(store.join("registry/agreed_counters.toml"), "BUG = 33\n").unwrap();

        let mut padded = Requirement::new("padded native".into(), String::new());
        padded.spec_id = Some("BUG-0034".into());
        padded.req_type = RequirementType::Bug;
        object_store::write_object(&objects, &padded).unwrap();

        let mut gated = Requirement::new("padded agreed".into(), String::new());
        gated.spec_id = Some("BUG-2-080".into());
        gated.agreed_id = Some("BUG-035".into());
        gated.req_type = RequirementType::Bug;
        object_store::write_object(&objects, &gated).unwrap();

        let mut pending = Requirement::new("real spec".into(), String::new());
        pending.spec_id = Some("BUG-2-081".into());
        pending.req_type = RequirementType::Bug;
        object_store::write_object(&objects, &pending).unwrap();

        home_fixture_init(&store).unwrap();
        configure_user(&store, "Test", "test@example.com").unwrap();

        let assignments = home_fixture_merge_gate(&store).unwrap();
        assert_eq!(
            assignments,
            vec![("BUG-2-081".to_string(), "BUG-36".to_string())]
        );
        let reqs: Vec<Requirement> = object_store::list_objects(&objects)
            .unwrap()
            .iter()
            .map(|(_, p)| object_store::read_object_from_path(p).unwrap())
            .collect();
        assert!(crate::id_collisions::find_requirement_id_collisions(reqs.iter()).is_empty());
    }

    /// BUG-1535: a counter that lags far behind a dense run of taken ids
    /// (the live store: BUG counter 34, ~1,500 BUG ids allocated by blocks)
    /// must walk to the next free id instead of bailing at a fixed cap.
    // trace:BUG-1535 | ai:claude
    #[test]
    fn merge_gate_walks_past_a_dense_taken_range_longer_than_1000() {
        use crate::models::{Requirement, RequirementType};
        use crate::object_store;

        let dir = tempfile::tempdir().unwrap();
        let store = dir.path().to_path_buf();
        let objects = store.join("objects");
        std::fs::create_dir_all(&objects).unwrap();
        for n in 1..=1100u32 {
            let mut r = Requirement::new(format!("taken {n}"), String::new());
            r.spec_id = Some(format!("SPIKE-{n}"));
            r.req_type = RequirementType::Spike;
            object_store::write_object(&objects, &r).unwrap();
        }
        let mut pending = Requirement::new("pending".into(), String::new());
        pending.spec_id = Some("SPIKE-2-001".into());
        pending.req_type = RequirementType::Spike;
        object_store::write_object(&objects, &pending).unwrap();

        home_fixture_init(&store).unwrap();
        configure_user(&store, "Test", "test@example.com").unwrap();
        let assignments = home_fixture_merge_gate(&store).unwrap();
        assert_eq!(
            assignments,
            vec![("SPIKE-2-001".to_string(), "SPIKE-1101".to_string())]
        );
    }

    /// BUG-1535: an object whose YAML fails to parse still reserves the id
    /// its file name carries. The pre-fix guard skipped unreadable objects,
    /// leaving their native id free to be handed out as an agreed_id.
    // trace:BUG-1535 | ai:claude
    #[test]
    fn merge_gate_reserves_ids_of_unparseable_objects() {
        use crate::models::{Requirement, RequirementType};
        use crate::object_store;

        let dir = tempfile::tempdir().unwrap();
        let store = dir.path().to_path_buf();
        let objects = store.join("objects");
        let broken = object_store::object_path(&objects, "TASK-1").unwrap();
        std::fs::create_dir_all(broken.parent().unwrap()).unwrap();
        std::fs::write(&broken, "this: [is not: a requirement\n").unwrap();

        let mut pending = Requirement::new("pending".into(), String::new());
        pending.spec_id = Some("TASK-2-001".into());
        pending.req_type = RequirementType::Task;
        object_store::write_object(&objects, &pending).unwrap();

        let files = object_store::list_objects(&objects).unwrap();
        let taken = collect_taken_short_ids(&files);
        assert!(
            taken.contains("TASK-1"),
            "unparseable file's id is reserved"
        );
        assert!(taken.contains(&crate::id_identity::id_key("TASK-2-001")));

        home_fixture_init(&store).unwrap();
        configure_user(&store, "Test", "test@example.com").unwrap();
        let assignments = home_fixture_merge_gate(&store).unwrap();
        assert_eq!(
            assignments,
            vec![("TASK-2-001".to_string(), "TASK-2".to_string())]
        );
    }

    /// BUG-762: the counter write path must commit-through. A gating run
    /// that writes `registry/agreed_counters.toml` commits it in the same
    /// breath (targeted commit, store left clean), and a no-op run must not
    /// touch the counter file at all — the pre-fix unconditional HashMap
    /// re-serialization shuffled key order on every run, leaving the store
    /// worktree perpetually dirty and tripping the drain preflight's
    /// "uncommitted changes; skipping pull" warning.
    // trace:BUG-762 | ai:claude
    #[test]
    fn merge_gate_counter_writes_commit_through_and_noop_runs_stay_clean() {
        use crate::models::{Requirement, RequirementType};
        use crate::object_store;

        let dir = tempfile::tempdir().unwrap();
        let store = dir.path().to_path_buf();
        let objects = store.join("objects");
        std::fs::create_dir_all(&objects).unwrap();

        // Several pending node-aware reqs across types so the counters
        // file carries multiple keys (the order-shuffle surface).
        for (s, t) in &[
            ("TASK-2-001", RequirementType::Task),
            ("BUG-2-001", RequirementType::Bug),
            ("FR-2-001", RequirementType::Functional),
            ("STORY-2-001", RequirementType::Story),
        ] {
            let mut r = Requirement::new(s.to_string(), String::new());
            r.spec_id = Some(s.to_string());
            r.req_type = t.clone();
            object_store::write_object(&objects, &r).unwrap();
        }

        home_fixture_init(&store).unwrap();
        configure_user(&store, "Test", "test@example.com").unwrap();

        // First run: assigns agreed ids, writes the counters file, and
        // MUST leave the store clean — the counter write is committed
        // through, not left as uncommitted churn.
        let assignments = home_fixture_merge_gate(&store).unwrap();
        assert_eq!(assignments.len(), 4);
        let counters_path = store.join("registry").join("agreed_counters.toml");
        assert!(
            counters_path.exists(),
            "gating run writes the counters file"
        );
        assert!(
            !has_changes(&store).unwrap(),
            "counter write must be committed in the same run (store clean)"
        );
        // The counters file's history shows a targeted commit.
        let log = git(
            &store,
            &["log", "--oneline", "--", "registry/agreed_counters.toml"],
        )
        .unwrap();
        assert!(
            !log.stdout.trim().is_empty(),
            "agreed_counters.toml must have commit history"
        );

        // Second run: nothing to gate → no rewrite, no new commit, store
        // still clean. (Repeat a few times: the pre-fix bug was
        // probabilistic via HashMap iteration order.)
        let head_before = head_sha(&store).unwrap();
        for _ in 0..5 {
            let second = home_fixture_merge_gate(&store).unwrap();
            assert!(second.is_empty(), "no-op run assigns nothing");
            assert!(
                !has_changes(&store).unwrap(),
                "no-op merge-gate run must not dirty the store worktree"
            );
        }
        assert_eq!(
            head_sha(&store).unwrap(),
            head_before,
            "no-op runs must not create churn commits either"
        );
    }

    /// A review entry gets no global number: a gate with only entries
    /// pending writes nothing; one more ordinary story spends one number.
    /// The same title without the tag, and the tag on a Task, are numbered.
    // trace:STORY-4655 | ai:claude
    #[test]
    fn story_4655_merge_gate_leaves_review_entries_out() {
        use crate::models::{Requirement, RequirementType, REVIEW_ENTRY_TAG};
        use crate::object_store;

        let dir = tempfile::tempdir().unwrap();
        let store = dir.path().to_path_buf();
        let objects = store.join("objects");
        std::fs::create_dir_all(store.join("registry")).unwrap();
        let spec = |sid: &str, title: &str, typ: RequirementType, tagged: bool| {
            let mut r = Requirement::new(title.into(), String::new());
            r.spec_id = Some(sid.into());
            r.req_type = typ;
            if tagged {
                r.tags.insert(REVIEW_ENTRY_TAG.into());
            }
            object_store::write_object(&objects, &r).unwrap();
        };
        let node = "b6b1278890774ef993d2ebc327862470";
        spec(
            &format!("STORY-{node}-7"),
            "Review PR-7: one",
            RequirementType::Story,
            true,
        );
        spec(
            &format!("STORY-{node}-8"),
            "Review PR-8: two",
            RequirementType::Story,
            true,
        );
        let counters_path = store.join("registry").join("agreed_counters.toml");
        std::fs::write(&counters_path, "STORY = 40\n").unwrap();
        home_fixture_init(&store).unwrap();
        configure_user(&store, "Test", "test@example.com").unwrap();
        assert!(git(&store, &["add", "-A"]).unwrap().success);
        assert!(git(&store, &["commit", "-qm", "seed"]).unwrap().success);

        let (head, counters) = (
            head_sha(&store).unwrap(),
            std::fs::read(&counters_path).unwrap(),
        );
        assert!(home_fixture_merge_gate(&store).unwrap().is_empty());
        assert_eq!(head_sha(&store).unwrap(), head, "only entries: no commit");
        assert_eq!(std::fs::read(&counters_path).unwrap(), counters);
        assert!(!has_changes(&store).unwrap());

        // The title is never asked, and the mark counts on a Story only.
        spec(
            &format!("STORY-{node}-9"),
            "Review PR-9: three",
            RequirementType::Story,
            false,
        );
        spec(
            &format!("TASK-{node}-10"),
            "tagged task",
            RequirementType::Task,
            true,
        );
        let mut given = home_fixture_merge_gate(&store).unwrap();
        given.sort();
        assert_eq!(
            given,
            [
                (format!("STORY-{node}-9"), "STORY-41".to_string()),
                (format!("TASK-{node}-10"), "TASK-1".to_string()),
            ]
        );
        let after = crate::node::AgreedCounters::load(&store).unwrap();
        assert_eq!(after.counters.get("STORY"), Some(&41), "moved by one");
        let entries: Vec<_> = object_store::list_objects(&objects)
            .unwrap()
            .into_iter()
            .map(|(_, path)| object_store::read_object_from_path(&path).unwrap())
            .filter(crate::models::is_review_entry)
            .collect();
        assert_eq!(entries.len(), 2);
        assert!(entries.iter().all(|r| r.agreed_id.is_none()), "{entries:?}");
    }

    /// STORY-654: `set_node_identity_field(Owner)` backfills the owner on an
    /// existing registry entry AND, when the id is the current node, the local
    /// `.aida/node.toml`. trace:STORY-654 | ai:claude
    #[test]
    fn test_set_node_owner_updates_registry_and_current_local() {
        use crate::node::{NodeConfig, NodeRegistry};
        let dir = tempfile::tempdir().unwrap();
        let (_bare, aida, _branch) = setup_remote_and_clone(dir.path(), "aida");

        // Register node "1" for this clone (writes registry + local node.toml).
        register_node(&aida, 1, "test-laptop").unwrap();
        let registry_path = aida.join("registry/nodes.toml");
        let node_config_path = aida.join(".aida/node.toml");
        // Pre: no owner string yet (register_node doesn't set one).
        assert!(NodeRegistry::load(&registry_path)
            .unwrap()
            .get("1")
            .unwrap()
            .user
            .is_none());

        set_node_identity_field(&aida, "1", NodeIdentityField::Owner, "joe").unwrap();

        // Registry entry now carries the owner.
        let entry = NodeRegistry::load(&registry_path).unwrap();
        assert_eq!(entry.get("1").unwrap().user.as_deref(), Some("joe"));
        // And so does the local node.toml (id "1" IS the current node).
        assert_eq!(
            NodeConfig::load(&node_config_path).unwrap().user.as_deref(),
            Some("joe")
        );
    }

    /// STORY-654: `set_node_identity_field(Name)` backfills the friendly name;
    /// and a non-current id leaves the local node.toml's name untouched.
    /// trace:STORY-654 | ai:claude
    #[test]
    fn test_set_node_name_registry_and_noncurrent_skips_local() {
        use crate::node::{NodeConfig, NodeRegistry};
        let dir = tempfile::tempdir().unwrap();
        let (_bare, aida, _branch) = setup_remote_and_clone(dir.path(), "aida");

        // This clone is node "1"; backfill a SEPARATE legacy node "2".
        register_node(&aida, 1, "test-laptop").unwrap();
        register_node_remote_only(&aida, "2".into(), 2, "spock", "spock@example.com".into())
            .unwrap();
        let registry_path = aida.join("registry/nodes.toml");
        let node_config_path = aida.join(".aida/node.toml");
        let local_name_before = NodeConfig::load(&node_config_path).unwrap().name;

        set_node_identity_field(&aida, "2", NodeIdentityField::Name, "spock-box").unwrap();

        // Node "2" entry carries the name.
        let registry = NodeRegistry::load(&registry_path).unwrap();
        assert_eq!(
            registry.get("2").unwrap().name.as_deref(),
            Some("spock-box")
        );
        // Current clone's node.toml (id "1") is untouched.
        assert_eq!(
            NodeConfig::load(&node_config_path).unwrap().name,
            local_name_before
        );
    }

    /// STORY-654: setting a field on an absent id errors clearly.
    /// trace:STORY-654 | ai:claude
    #[test]
    fn test_set_node_owner_absent_id_errors() {
        let dir = tempfile::tempdir().unwrap();
        let (_bare, aida, _branch) = setup_remote_and_clone(dir.path(), "aida");
        register_node(&aida, 1, "test-laptop").unwrap();

        let err = set_node_identity_field(&aida, "99", NodeIdentityField::Owner, "ghost")
            .unwrap_err()
            .to_string();
        assert!(err.contains("not in the shared registry"), "got: {err}");
    }

    // -----------------------------------------------------------------
    // TASK-889: distributed ID-allocation stress tests — the second
    // core distributed-correctness surface. The catastrophic failure
    // mode is an id COLLISION: two distinct specs claiming the same
    // canonical id across clones. These tests lock down the headline
    // invariant — N nodes minting concurrently never collide — through
    // the *real* git CAS push loop, not just the in-process locks the
    // existing dispenser.rs / node.rs tests cover.
    // trace:TASK-889 | ai:claude
    // -----------------------------------------------------------------

    /// Replicate the production block-claim CAS loop (mirrors
    /// `auto_allocate_block_inner` in aida-cli): load blocks.yaml →
    /// claim a range above the current floor → save → commit → push;
    /// on push-rejection hard-reset + pull --rebase and retry with a
    /// freshly-recomputed range. Returns the claimed (start, end).
    ///
    /// This is the single point on which cross-node id uniqueness rests:
    /// only one node's push for a given range can win; the loser recomputes
    /// `next_range` (starts at max(range_end)+1) after pulling the winner's
    /// commit, so the ranges never overlap. trace:TASK-889 | ai:claude
    fn cas_claim_block(
        clone: &Path,
        branch: &str,
        node_id: &str,
        type_prefix: &str,
        size: u32,
    ) -> Result<(u32, u32)> {
        // trace:BUG-2017 | ai:codex — established coordinated allocation fixture.
        crate::allocation_authority::home_fixture_backend(clone)?;

        use crate::node::BlockRegistry;
        let blocks_path = clone.join("registry").join("blocks.yaml");
        for attempt in 0..MAX_CAS_RETRIES {
            if attempt > 0 {
                pull_rebase(clone, "origin", branch)?;
            }
            let mut registry = BlockRegistry::load(&blocks_path)?;
            let block = registry.claim_block(
                node_id.to_string(),
                format!("{node_id}@host"),
                "host".into(),
                type_prefix.to_string(),
                size,
            );
            registry.save(&blocks_path)?;
            add(clone, &["registry/blocks.yaml"])?;
            commit(
                clone,
                &format!(
                    "chore(registry): node {node_id} claim {type_prefix}-{}..{}",
                    block.range_start, block.range_end
                ),
            )?;
            match push(clone, "origin", branch)? {
                true => return Ok((block.range_start, block.range_end)),
                false => {
                    // Push lost the race — discard our stale claim commit so
                    // the next pull --rebase has a clean tree to recompute on.
                    let _ = git(clone, &["reset", "--hard", "HEAD~1"]);
                    continue;
                }
            }
        }
        anyhow::bail!("block claim CAS exhausted retries");
    }

    /// SCENARIO 2 (the catastrophic case) + SCENARIO 3 (exhaustion/refill):
    /// three clones (distinct node ids) each claim several blocks of the
    /// same type concurrently against one shared bare remote, then dispense
    /// every id from every block. The invariant: (a) no two claimed ranges
    /// overlap across nodes, and (b) every dispensed canonical id is unique.
    /// A range-overlap or a replayed counter would surface as a duplicate.
    /// trace:TASK-889 | ai:claude
    #[test]
    fn concurrent_multinode_block_claims_never_overlap_or_collide() {
        use crate::node::BlockRegistry;
        use std::sync::Arc;

        let dir = tempfile::tempdir().unwrap();
        let dpath = dir.path().to_path_buf();

        // One shared bare remote that all clones push the orphan store to.
        let bare = dpath.join("store.git");
        std::fs::create_dir_all(&bare).unwrap();
        git(&bare, &["init", "--bare"]).unwrap();

        // Seed the store branch with an empty blocks.yaml so every clone
        // starts from the same committed baseline.
        let seed = dpath.join("seed");
        home_fixture_init(&seed).unwrap();
        configure_user(&seed, "Seed", "seed@example.com").unwrap();
        git(&seed, &["remote", "add", "origin", bare.to_str().unwrap()]).unwrap();
        std::fs::create_dir_all(seed.join("registry")).unwrap();
        BlockRegistry::default()
            .save(&seed.join("registry").join("blocks.yaml"))
            .unwrap();
        add(&seed, &["registry/blocks.yaml"]).unwrap();
        commit(&seed, "seed blocks").unwrap();
        let branch = current_branch(&seed).unwrap();
        git(&seed, &["push", "-u", "origin", &branch]).unwrap();

        const NODES: usize = 3;
        const BLOCKS_PER_NODE: usize = 4;
        const BLOCK_SIZE: u32 = 50;

        // Each node = its own clone of the shared remote.
        let branch = Arc::new(branch);
        let bare = Arc::new(bare);
        let handles: Vec<_> = (1..=NODES)
            .map(|n| {
                let dpath = dpath.clone();
                let branch = Arc::clone(&branch);
                let bare = Arc::clone(&bare);
                std::thread::spawn(move || {
                    let node_id = n.to_string();
                    let clone = dpath.join(format!("node{n}"));
                    git(
                        &dpath,
                        &["clone", bare.to_str().unwrap(), clone.to_str().unwrap()],
                    )
                    .unwrap();
                    configure_user(&clone, &format!("n{n}"), &format!("n{n}@e.com")).unwrap();
                    let mut ranges = Vec::new();
                    for _ in 0..BLOCKS_PER_NODE {
                        let r =
                            cas_claim_block(&clone, &branch, &node_id, "FR", BLOCK_SIZE).unwrap();
                        ranges.push((node_id.clone(), r));
                    }
                    ranges
                })
            })
            .collect();

        let all_ranges: Vec<(String, (u32, u32))> = handles
            .into_iter()
            .flat_map(|h| h.join().unwrap())
            .collect();

        // (a) No two claimed ranges overlap — regardless of owning node.
        let mut ranges: Vec<(u32, u32)> = all_ranges.iter().map(|(_, r)| *r).collect();
        ranges.sort();
        for w in ranges.windows(2) {
            assert!(
                w[0].1 < w[1].0,
                "block ranges overlap across nodes: {:?} then {:?} — \
                 cross-node id collision is possible",
                w[0],
                w[1]
            );
        }
        assert_eq!(ranges.len(), NODES * BLOCKS_PER_NODE);

        // (b) Dispense EVERY id from EVERY claimed range (scenario 3:
        // exhaust each block) and assert global uniqueness. Each range maps
        // 1:1 onto canonical ids `FR-<start>..FR-<end>`; an overlap or an
        // off-by-one at a block boundary would show up as a duplicate or a
        // gap here.
        let mut all_ids: Vec<String> = Vec::new();
        for (_node, (start, end)) in &all_ranges {
            assert_eq!(
                end - start + 1,
                BLOCK_SIZE,
                "block boundary off-by-one: range {start}..{end} is not size {BLOCK_SIZE}"
            );
            for seq in *start..=*end {
                all_ids.push(format!("FR-{seq}"));
            }
        }
        let total = all_ids.len();
        assert_eq!(total, NODES * BLOCKS_PER_NODE * BLOCK_SIZE as usize);
        all_ids.sort();
        all_ids.dedup();
        assert_eq!(
            all_ids.len(),
            total,
            "DUPLICATE canonical id minted across {NODES} concurrent nodes"
        );

        // The remote's final blocks.yaml must agree: all ranges present,
        // contiguous from 1, none lost to a CAS reset.
        let verify = dpath.join("verify");
        git(
            &dpath,
            &["clone", bare.to_str().unwrap(), verify.to_str().unwrap()],
        )
        .unwrap();
        let final_reg = BlockRegistry::load(&verify.join("registry").join("blocks.yaml")).unwrap();
        assert_eq!(
            final_reg.blocks.len(),
            NODES * BLOCKS_PER_NODE,
            "a block claim was lost during the concurrent CAS race"
        );
        // Highest range_end == total id space, i.e. fully contiguous packing.
        let max_end = final_reg.blocks.iter().map(|b| b.range_end).max().unwrap();
        assert_eq!(max_end, (NODES * BLOCKS_PER_NODE) as u32 * BLOCK_SIZE);
    }

    /// SCENARIO 5: interleaved stale-clone claim. Clone A claims and pushes;
    /// clone B — which has NOT pulled A's claim — then claims. B's first push
    /// must be rejected (it computed a range overlapping A's), and the CAS
    /// loop must recover by pulling + recomputing a non-overlapping range.
    /// Proves a stale node cannot mint a colliding range. trace:TASK-889
    #[test]
    fn stale_clone_claim_cannot_overlap_after_cas_recovery() {
        use crate::node::BlockRegistry;

        let dir = tempfile::tempdir().unwrap();
        let dpath = dir.path().to_path_buf();
        let bare = dpath.join("store.git");
        std::fs::create_dir_all(&bare).unwrap();
        git(&bare, &["init", "--bare"]).unwrap();

        // Seed.
        let seed = dpath.join("seed");
        home_fixture_init(&seed).unwrap();
        configure_user(&seed, "Seed", "seed@example.com").unwrap();
        git(&seed, &["remote", "add", "origin", bare.to_str().unwrap()]).unwrap();
        std::fs::create_dir_all(seed.join("registry")).unwrap();
        BlockRegistry::default()
            .save(&seed.join("registry").join("blocks.yaml"))
            .unwrap();
        add(&seed, &["registry/blocks.yaml"]).unwrap();
        commit(&seed, "seed").unwrap();
        let branch = current_branch(&seed).unwrap();
        git(&seed, &["push", "-u", "origin", &branch]).unwrap();

        // Two clones, both at the empty baseline (both stale w.r.t each other).
        let a = dpath.join("a");
        let b = dpath.join("b");
        git(
            &dpath,
            &["clone", bare.to_str().unwrap(), a.to_str().unwrap()],
        )
        .unwrap();
        git(
            &dpath,
            &["clone", bare.to_str().unwrap(), b.to_str().unwrap()],
        )
        .unwrap();
        configure_user(&a, "A", "a@e.com").unwrap();
        configure_user(&b, "B", "b@e.com").unwrap();

        // A claims FR-1..50 and pushes (wins outright).
        let ra = cas_claim_block(&a, &branch, "1", "FR", 50).unwrap();
        assert_eq!(ra, (1, 50));

        // B is still at the empty baseline. Its CAS loop will FIRST compute
        // FR-1..50 (collision!), have its push rejected, then pull A's claim
        // and recompute FR-51..100 — a non-overlapping range.
        let rb = cas_claim_block(&b, &branch, "2", "FR", 50).unwrap();
        assert!(
            rb.0 > ra.1,
            "stale clone B minted an OVERLAPPING range {rb:?} after A's {ra:?}"
        );
        assert_eq!(rb, (51, 100));
    }

    /// SCENARIO 4: merge-gate short-id assignment is collision-free AND
    /// deterministic. Seed many node-aware specs across mixed types, run the
    /// gate, and assert every assigned agreed-id is unique within its type
    /// and densely packed from 1 (FR-1..FR-k, BUG-1..BUG-m, …). A second run
    /// is a no-op. trace:TASK-889 | ai:claude
    #[test]
    fn merge_gate_assigns_unique_dense_short_ids_across_many_specs() {
        use crate::models::{Requirement, RequirementType};
        use crate::object_store;
        use std::collections::HashMap;

        let dir = tempfile::tempdir().unwrap();
        let store = dir.path().to_path_buf();
        let objects = store.join("objects");
        std::fs::create_dir_all(&objects).unwrap();

        // 40 specs each of FR / BUG / TASK with node-aware spec_ids spread
        // across several "nodes" (3, 7, 12) — exactly the post-distributed-
        // minting state the gate must normalize into agreed short-ids.
        let types = [
            (RequirementType::Functional, "FR"),
            (RequirementType::Bug, "BUG"),
            (RequirementType::Task, "TASK"),
        ];
        let mut expected_per_type: HashMap<&str, usize> = HashMap::new();
        for (rt, prefix) in &types {
            for (i, node) in [3u32, 7, 12].iter().enumerate() {
                for seq in 1..=13u32 {
                    let spec_id = format!("{prefix}-{node}-{seq:03}");
                    let mut r = Requirement::new(spec_id.clone(), String::new());
                    r.spec_id = Some(spec_id);
                    r.req_type = rt.clone();
                    object_store::write_object(&objects, &r).unwrap();
                }
                let _ = i;
            }
            expected_per_type.insert(prefix, 3 * 13);
        }

        home_fixture_init(&store).unwrap();
        configure_user(&store, "Test", "test@example.com").unwrap();

        let mut assignments = home_fixture_merge_gate(&store).unwrap();
        assignments.sort_by(|a, b| a.0.cmp(&b.0));

        // Group assigned agreed-ids by type prefix.
        let mut by_prefix: HashMap<String, Vec<u32>> = HashMap::new();
        for (_origin, agreed) in &assignments {
            let (prefix, seq) = agreed.rsplit_once('-').unwrap();
            by_prefix
                .entry(prefix.to_string())
                .or_default()
                .push(seq.parse().unwrap());
        }

        for (prefix, expected_count) in &expected_per_type {
            let mut seqs = by_prefix.get(*prefix).cloned().unwrap_or_default();
            assert_eq!(
                seqs.len(),
                *expected_count,
                "{prefix}: wrong number of agreed-ids assigned"
            );
            seqs.sort();
            // Unique …
            let mut deduped = seqs.clone();
            deduped.dedup();
            assert_eq!(
                deduped.len(),
                seqs.len(),
                "{prefix}: merge-gate assigned a DUPLICATE agreed short-id"
            );
            // … and densely packed from 1 (no off-by-one / no gaps).
            assert_eq!(
                seqs,
                (1..=*expected_count as u32).collect::<Vec<_>>(),
                "{prefix}: agreed-ids not contiguous 1..={expected_count}"
            );
        }

        // Idempotent: re-running gate over the now-assigned store is a no-op.
        let second = home_fixture_merge_gate(&store).unwrap();
        assert!(second.is_empty(), "second merge-gate run must be a no-op");
    }

    /// SCENARIO 6 (edge): two clones accidentally sharing a node id still do
    /// NOT collide on ids, because uniqueness comes from non-overlapping
    /// block RANGES (CAS-serialized), not from node-id distinctness. Two
    /// clones both calling themselves node "1" each get a distinct range, so
    /// their dispensed ids never clash even though attribution is ambiguous.
    /// This documents that the range-allocation invariant is robust to a
    /// duplicate-node-id misconfiguration (the BUG-89-adjacent hazard).
    /// trace:TASK-889 | ai:claude
    #[test]
    fn duplicate_node_id_still_yields_disjoint_ranges() {
        use crate::node::BlockRegistry;

        let dir = tempfile::tempdir().unwrap();
        let dpath = dir.path().to_path_buf();
        let bare = dpath.join("store.git");
        std::fs::create_dir_all(&bare).unwrap();
        git(&bare, &["init", "--bare"]).unwrap();

        let seed = dpath.join("seed");
        home_fixture_init(&seed).unwrap();
        configure_user(&seed, "Seed", "seed@example.com").unwrap();
        git(&seed, &["remote", "add", "origin", bare.to_str().unwrap()]).unwrap();
        std::fs::create_dir_all(seed.join("registry")).unwrap();
        BlockRegistry::default()
            .save(&seed.join("registry").join("blocks.yaml"))
            .unwrap();
        add(&seed, &["registry/blocks.yaml"]).unwrap();
        commit(&seed, "seed").unwrap();
        let branch = current_branch(&seed).unwrap();
        git(&seed, &["push", "-u", "origin", &branch]).unwrap();

        let a = dpath.join("a");
        let b = dpath.join("b");
        git(
            &dpath,
            &["clone", bare.to_str().unwrap(), a.to_str().unwrap()],
        )
        .unwrap();
        git(
            &dpath,
            &["clone", bare.to_str().unwrap(), b.to_str().unwrap()],
        )
        .unwrap();
        configure_user(&a, "A", "a@e.com").unwrap();
        configure_user(&b, "B", "b@e.com").unwrap();

        // BOTH clones (mis)identify as node "1".
        let ra = cas_claim_block(&a, &branch, "1", "FR", 30).unwrap();
        let rb = cas_claim_block(&b, &branch, "1", "FR", 30).unwrap();

        // Ranges are still disjoint — the CAS loop on range_end+1 protects
        // uniqueness even when node ids collide.
        assert!(
            ra.1 < rb.0 || rb.1 < ra.0,
            "duplicate node id produced OVERLAPPING ranges: {ra:?} vs {rb:?}"
        );
    }

    // ── Store gc self-maintenance (TASK-1033) ───────────────────────────────

    /// Pure resolver: unset/empty → default; off-words and 0 → disabled;
    /// a positive integer is honoured; garbage falls back to the default.
    // trace:TASK-1033 | ai:claude
    #[test]
    fn resolve_store_gc_auto_maps_overrides() {
        assert_eq!(resolve_store_gc_auto(None), Some(STORE_GC_AUTO_DEFAULT));
        assert_eq!(resolve_store_gc_auto(Some("")), Some(STORE_GC_AUTO_DEFAULT));
        assert_eq!(
            resolve_store_gc_auto(Some("   ")),
            Some(STORE_GC_AUTO_DEFAULT)
        );
        // Disable forms.
        assert_eq!(resolve_store_gc_auto(Some("off")), None);
        assert_eq!(resolve_store_gc_auto(Some("OFF")), None);
        assert_eq!(resolve_store_gc_auto(Some("disabled")), None);
        assert_eq!(resolve_store_gc_auto(Some("None")), None);
        assert_eq!(resolve_store_gc_auto(Some("0")), None);
        // Explicit thresholds.
        assert_eq!(resolve_store_gc_auto(Some("1000")), Some(1000));
        assert_eq!(resolve_store_gc_auto(Some("  250 ")), Some(250));
        // Garbage → default, never a silent disable.
        assert_eq!(
            resolve_store_gc_auto(Some("banana")),
            Some(STORE_GC_AUTO_DEFAULT)
        );
        assert_eq!(
            resolve_store_gc_auto(Some("-5")),
            Some(STORE_GC_AUTO_DEFAULT)
        );
    }

    /// A fresh store worktree has the lowered `gc.auto` set on its repo, so git
    /// auto-repacks the shared object store far sooner than its 6700 default.
    /// It also has `gc.autoDetach = true` so the repack git's implicit
    /// `gc --auto` fires inside `git commit` forks to the background and never
    /// blocks the write (BUG-663).
    // trace:TASK-1033 trace:BUG-663 | ai:claude
    #[test]
    fn create_store_worktree_sets_lowered_gc_auto() {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path().join("repo");
        home_fixture_init(&repo).unwrap();
        configure_user(&repo, "Test", "test@example.com").unwrap();
        // Need at least one commit before adding a worktree.
        std::fs::write(repo.join("README.md"), "hi").unwrap();
        add(&repo, &["README.md"]).unwrap();
        commit(&repo, "init").unwrap();

        let worktree = create_store_worktree(&repo, ".aida-store", "aida-store").unwrap();

        // `git config gc.auto` from the worktree reads the shared common
        // config, which create_store_worktree just set.
        let got = git(&worktree, &["config", "gc.auto"]).unwrap();
        assert!(got.success, "gc.auto should be set on the store repo");
        assert_eq!(got.stdout, STORE_GC_AUTO_DEFAULT.to_string());

        // BUG-663: the store must also carry gc.autoDetach=true so the lowered
        // threshold's more-frequent repack forks to the background instead of
        // blocking the write path.
        let detach = git(&worktree, &["config", "gc.autoDetach"]).unwrap();
        assert!(
            detach.success,
            "gc.autoDetach should be set on the store repo"
        );
        assert_eq!(detach.stdout, "true");
    }

    #[test]
    fn container_marker_scan_and_gitdir_parse_are_precise() {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path().join("repo");
        let worktree = dir.path().join("repo-bug915");
        std::fs::create_dir_all(repo.join("docker")).unwrap();
        std::fs::write(repo.join("Dockerfile"), "FROM scratch\n").unwrap();
        std::fs::create_dir_all(&worktree).unwrap();
        std::fs::write(
            worktree.join(".git"),
            "gitdir: /host/repo/.git/worktrees/repo-bug915\n",
        )
        .unwrap();

        let markers = container_tooling_markers(&repo);
        assert!(markers.contains(&"Dockerfile".to_string()));
        assert!(markers.contains(&"docker".to_string()));
        assert_eq!(
            worktree_gitdir_path(&worktree).unwrap(),
            PathBuf::from("/host/repo/.git/worktrees/repo-bug915")
        );
    }

    #[test]
    fn worktree_gitdir_parse_resolves_relative_paths() {
        let dir = tempfile::tempdir().unwrap();
        let worktree = dir.path().join("repo-bug915");
        std::fs::create_dir_all(&worktree).unwrap();
        std::fs::write(worktree.join(".git"), "gitdir: ../repo/.git/worktrees/wt\n").unwrap();

        assert_eq!(
            worktree_gitdir_path(&worktree).unwrap(),
            worktree.join("../repo/.git/worktrees/wt")
        );
    }

    /// `configure_store_gc_auto` sets BOTH `gc.auto` and `gc.autoDetach = true`
    /// — the bloat-prevention threshold and the never-block-the-write detach
    /// always travel together (BUG-663).
    // trace:BUG-663 | ai:claude
    #[test]
    fn configure_store_gc_auto_sets_threshold_and_detach() {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path().join("repo");
        home_fixture_init(&repo).unwrap();

        assert!(configure_store_gc_auto(&repo, STORE_GC_AUTO_DEFAULT));

        let auto = git(&repo, &["config", "gc.auto"]).unwrap();
        assert_eq!(auto.stdout, STORE_GC_AUTO_DEFAULT.to_string());
        let detach = git(&repo, &["config", "gc.autoDetach"]).unwrap();
        assert_eq!(
            detach.stdout, "true",
            "auto-gc must be detached so it never blocks a write"
        );
    }

    // trace:BUG-899 | ai:codex
    #[test]
    fn submodule_init_command_names_recursive_recovery_command() {
        let path = Path::new("/tmp/aida-task-1");
        assert_eq!(
            submodule_init_command(path),
            "git -C /tmp/aida-task-1 submodule sync --recursive && git -C /tmp/aida-task-1 submodule update --init --recursive"
        );
    }

    // ── Aggressive-repack compaction + opt-in squash (STORY-733) ────────────

    /// Pin every git knob `git gc --aggressive` consults so the aggressive
    /// repack is deterministic across host *and* CI git environments. The
    /// STORY-733 fixture flaked in CI with "failed to run repack" because
    /// `git gc` runs optional side-tasks alongside the core repack — writing a
    /// commit-graph, a multi-pack-index, and (for bare repos) reachability
    /// bitmaps, plus an auto-detached background gc and a parallel pack build.
    /// Any of those can fail or race on a constrained runner and abort the
    /// whole gc, even though the pack consolidation the test cares about is
    /// sound. Disabling them leaves just the deterministic consolidation path
    /// under test.
    // trace:BUG-667 | ai:claude
    fn pin_gc_environment(repo: &Path) {
        for (key, val) in [
            ("gc.auto", "0"),                 // never let an auto-gc fire mid-fixture
            ("gc.autoDetach", "false"),       // run gc in the foreground, surface errors
            ("gc.writeCommitGraph", "false"), // skip the commit-graph side-task
            ("core.multiPackIndex", "false"), // skip the midx write/expire side-task
            ("repack.writeBitmaps", "false"), // no bitmap generation
            ("pack.writeBitmaps", "false"),
            ("pack.threads", "1"), // single-threaded packing = deterministic
            ("maintenance.auto", "false"), // no background maintenance scheduling
        ] {
            git(repo, &["config", key, val]).expect("set gc config knob");
        }
    }

    /// Build a deterministic multi-pack store: `commits` commits, each packed
    /// into its OWN pack via `git repack -d` (repack without `-a` leaves prior
    /// packs in place), so packs accumulate. The repo's gc environment is
    /// pinned first (see [`pin_gc_environment`]) so a later aggressive repack is
    /// reproducible. Returns the object counts after seeding.
    // trace:BUG-667 | ai:claude
    fn seed_multi_pack_store(repo: &Path, commits: usize) -> StoreObjectCounts {
        home_fixture_init(repo).unwrap();
        configure_user(repo, "Test", "test@example.com").unwrap();
        pin_gc_environment(repo);
        for i in 0..commits {
            std::fs::write(repo.join(format!("f{i}.txt")), format!("content {i}")).unwrap();
            add(repo, &[&format!("f{i}.txt")]).unwrap();
            commit(repo, &format!("commit {i}")).unwrap();
            // Pack the just-created loose objects into their own pack.
            git(repo, &["repack", "-d"]).unwrap();
        }
        count_objects(repo).expect("count-objects after seeding")
    }

    // trace:TASK-3702 | ai:codex
    #[cfg(target_os = "linux")]
    #[test]
    fn store_gc_child_runs_with_nice_19_and_idle_io() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path().join("repo");
        let counts = seed_multi_pack_store(&repo, 3);
        assert!(counts.packs >= 2, "auto GC needs more than one pack");
        let reflog_tip = run_git(&repo, &["rev-parse", "HEAD"]);
        run_git(&repo, &["reset", "--hard", "HEAD^"]);

        let hooks = dir.path().join("hooks");
        std::fs::create_dir(&hooks).unwrap();
        let hook = hooks.join("pre-auto-gc");
        // Git waits for the hook, so its PID stays live for both queries.
        std::fs::write(
            &hook,
            r#"#!/bin/sh
set -eu
export LC_ALL=C
cpu_nice=$(ps -o ni= -p "$PPID")
io_class=$(ionice -p "$PPID")
printf '%s\n%s\n' "$cpu_nice" "$io_class" > git-gc-priority
"#,
        )
        .unwrap();
        std::fs::set_permissions(&hook, std::fs::Permissions::from_mode(0o755)).unwrap();
        let loose = run_git(&repo, &["hash-object", "-w", hook.to_str().unwrap()]);
        run_git(
            &repo,
            &["config", "core.hooksPath", hooks.to_str().unwrap()],
        );
        run_git(&repo, &["config", "gc.autoPackLimit", "1"]);
        run_git(&repo, &["config", "gc.auto", "6700"]);

        let out = store_gc(&repo, "--auto", None).expect("launch git gc --auto");
        assert!(out.success, "git gc --auto failed: {}", out.stderr);
        assert!(count_objects(&repo).unwrap().packs < counts.packs);
        assert_eq!(run_git(&repo, &["cat-file", "-t", &loose]), "blob");
        assert_eq!(run_git(&repo, &["rev-parse", "HEAD@{1}"]), reflog_tip);
        let priority = std::fs::read_to_string(repo.join("git-gc-priority"))
            .unwrap_or_else(|err| panic!("no pre-auto-gc observation: {err}; git: {}", out.stderr));
        assert_eq!(
            priority.split_whitespace().collect::<Vec<_>>(),
            ["19", "idle"],
            "git gc must run at nice 19 and idle I/O priority"
        );
    }

    /// The fixture helper itself: seeding N commits with a per-commit
    /// `git repack -d` must leave a genuine multi-pack state (>= 2 packs) — the
    /// precondition the aggressive-repack test depends on — and must pin the gc
    /// config knobs on the repo.
    // trace:BUG-667 | ai:claude
    #[test]
    fn seed_multi_pack_store_accumulates_packs() {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path().join("store");
        let counts = seed_multi_pack_store(&repo, 5);
        assert!(
            counts.packs >= 2,
            "seeding 5 per-commit repacks should leave multiple packs, got {}",
            counts.packs
        );
        // The pinned config knobs are actually set on the fixture repo.
        let auto = git(&repo, &["config", "gc.auto"]).unwrap();
        assert_eq!(
            auto.stdout, "0",
            "gc.auto must be pinned off in the fixture"
        );
        let detach = git(&repo, &["config", "gc.autoDetach"]).unwrap();
        assert_eq!(detach.stdout, "false", "gc.autoDetach must be pinned off");
    }

    /// `gc_aggressive` consolidates many accumulated packs into one (the safe,
    /// non-destructive perf win): seed several packs via repeated
    /// `git repack -d`, then assert the aggressive repack drops the pack count.
    /// The fixture pins the gc environment (BUG-667) so the consolidation is
    /// deterministic and `git gc`'s optional side-tasks can't flake CI.
    // trace:STORY-733 | ai:claude
    // trace:BUG-667 | ai:claude
    #[test]
    fn gc_aggressive_reduces_pack_count() {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path().join("store");

        let before = seed_multi_pack_store(&repo, 5);
        assert!(
            before.packs >= 2,
            "fixture should accumulate multiple packs, got {}",
            before.packs
        );

        let res = gc_aggressive(&repo).expect("gc --aggressive runs");
        assert!(
            res.success,
            "gc --aggressive should succeed: {}",
            res.stderr
        );

        let after = count_objects(&repo).expect("count-objects after");
        assert!(
            after.packs < before.packs,
            "aggressive repack should reduce packs: {} -> {}",
            before.packs,
            after.packs
        );
    }

    /// `count_objects` parses the loose/pack counts and tracks a commit landing
    /// then a pack consolidating it.
    // trace:STORY-733 | ai:claude
    #[test]
    fn count_objects_tracks_loose_and_packed() {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path().join("store");
        home_fixture_init(&repo).unwrap();
        configure_user(&repo, "Test", "test@example.com").unwrap();

        std::fs::write(repo.join("a.txt"), "hello").unwrap();
        add(&repo, &["a.txt"]).unwrap();
        commit(&repo, "one").unwrap();

        let loose = count_objects(&repo).expect("counts");
        assert!(loose.loose > 0, "fresh commit leaves loose objects");

        git(&repo, &["repack", "-ad"]).unwrap();
        let packed = count_objects(&repo).expect("counts after repack");
        assert!(packed.packs >= 1, "repack produced a pack");
        assert!(packed.in_pack > 0, "objects are now in a pack");
    }

    /// SQUASH GUARD: `squash_orphan_to_snapshot` creates + verifies the backup
    /// branch BEFORE rewriting history, then collapses the branch to a single
    /// root snapshot commit carrying the identical tree. The pre-squash history
    /// stays reachable via the backup ref.
    // trace:STORY-733 | ai:claude
    #[test]
    fn squash_creates_backup_then_collapses_to_root_snapshot() {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path().join("store");
        home_fixture_init(&repo).unwrap();
        configure_user(&repo, "Test", "test@example.com").unwrap();

        // A few commits — the history we are about to compact.
        for i in 0..4 {
            std::fs::write(repo.join(format!("f{i}.txt")), format!("v{i}")).unwrap();
            add(&repo, &[&format!("f{i}.txt")]).unwrap();
            commit(&repo, &format!("commit {i}")).unwrap();
        }
        let old_head = git(&repo, &["rev-parse", "HEAD"]).unwrap().stdout;
        let old_tree = git(&repo, &["rev-parse", "HEAD^{tree}"]).unwrap().stdout;
        let commits_before = git(&repo, &["rev-list", "--count", "HEAD"]).unwrap().stdout;
        assert_eq!(commits_before, "4");

        let backup_ref = "aida-store-pre-squash-test";
        let out = squash_orphan_to_snapshot(&repo, "snapshot: compacted store", backup_ref)
            .expect("squash succeeds");

        // Backup ref records the exact pre-squash tip (the recovery handle).
        assert_eq!(out.old_head, old_head);
        let backup_sha = git(&repo, &["rev-parse", &format!("refs/heads/{backup_ref}")])
            .unwrap()
            .stdout;
        assert_eq!(
            backup_sha, old_head,
            "backup ref must preserve the full pre-squash history"
        );

        // HEAD is now a single root commit with no parents.
        let commits_after = git(&repo, &["rev-list", "--count", "HEAD"]).unwrap().stdout;
        assert_eq!(commits_after, "1", "history collapsed to one snapshot");
        let parents = git(&repo, &["rev-list", "--parents", "-1", "HEAD"])
            .unwrap()
            .stdout;
        assert_eq!(
            parents.split_whitespace().count(),
            1,
            "snapshot is a root commit (no parents)"
        );

        // The tree (every YAML, the cache projection) is byte-identical.
        let new_tree = git(&repo, &["rev-parse", "HEAD^{tree}"]).unwrap().stdout;
        assert_eq!(
            new_tree, old_tree,
            "squash must not change the working tree"
        );
        assert_eq!(
            git(&repo, &["rev-parse", "HEAD"]).unwrap().stdout,
            out.snapshot_sha
        );
    }

    /// SQUASH GUARD: when the backup ref cannot be created (name already taken),
    /// the squash bails WITHOUT rewriting history — HEAD is untouched, so a
    /// failure can never strand the store rewritten-without-a-handle.
    // trace:STORY-733 | ai:claude
    #[test]
    fn squash_bails_without_rewrite_when_backup_ref_exists() {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path().join("store");
        home_fixture_init(&repo).unwrap();
        configure_user(&repo, "Test", "test@example.com").unwrap();
        std::fs::write(repo.join("a.txt"), "hi").unwrap();
        add(&repo, &["a.txt"]).unwrap();
        commit(&repo, "one").unwrap();
        std::fs::write(repo.join("b.txt"), "yo").unwrap();
        add(&repo, &["b.txt"]).unwrap();
        commit(&repo, "two").unwrap();

        let head_before = git(&repo, &["rev-parse", "HEAD"]).unwrap().stdout;
        // Pre-create the backup ref so the squash's branch-create collides.
        let taken = "aida-store-pre-squash-taken";
        git(&repo, &["branch", taken, "HEAD"]).unwrap();

        let err = squash_orphan_to_snapshot(&repo, "snapshot", taken);
        assert!(err.is_err(), "squash must refuse when backup ref is taken");

        let head_after = git(&repo, &["rev-parse", "HEAD"]).unwrap().stdout;
        assert_eq!(
            head_before, head_after,
            "no history may be rewritten when the backup cannot be created"
        );
    }

    // ---- BUG-714: multi-hub union merge fixture ----

    /// The multi-hub divergence fixture from the BUG-714 acceptance: two
    /// diverged store tips — one carrying a gitlab-only registry commit (node
    /// 7 registration + block 3001-4000), the other a canonical-hub spec
    /// commit — union-merge into one commit both tips fast-forward to, with
    /// the registry blocks unioned (disjoint ranges preserved) and neither
    /// side's files lost.
    // trace:BUG-714 | ai:claude
    #[test]
    fn merge_union_auto_unions_diverged_registry_and_spec_tips() {
        use crate::node::{AgreedIdBlock, BlockRegistry, NodeRegistry, NodeRegistryEntry};
        use chrono::Utc;

        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path().join("store");
        home_fixture_init(&repo).unwrap();
        configure_user(&repo, "Test", "test@example.com").unwrap();

        let write_blocks = |reg: &BlockRegistry| {
            std::fs::create_dir_all(repo.join("registry")).unwrap();
            std::fs::write(
                repo.join("registry/blocks.yaml"),
                serde_yaml::to_string(reg).unwrap(),
            )
            .unwrap();
        };
        let write_nodes = |reg: &NodeRegistry| {
            std::fs::create_dir_all(repo.join("registry")).unwrap();
            std::fs::write(
                repo.join("registry/nodes.toml"),
                toml::to_string_pretty(reg).unwrap(),
            )
            .unwrap();
        };
        let mk_block = |node: &str, start: u32, end: u32| AgreedIdBlock {
            node_id: node.to_string(),
            owner: format!("owner-{node}"),
            hostname: format!("host-{node}"),
            type_prefix: "*".to_string(),
            range_start: start,
            range_end: end,
            next: start,
            allocated_at: Utc::now(),
            pool_id: None,
        };
        let mk_node = |id: &str, host: &str| NodeRegistryEntry {
            id: id.to_string(),
            user_id: 1,
            hostname: host.to_string(),
            email: None,
            clone_path: None,
            name: None,
            user: None,
            registered: Utc::now(),
            retired_at: None,
        };

        // Base: node 1 registered, block 1-3000.
        write_blocks(&BlockRegistry {
            blocks: vec![mk_block("1", 1, 3000)],
        });
        write_nodes(&NodeRegistry {
            nodes: vec![mk_node("1", "imac")],
        });
        add(&repo, &["registry/blocks.yaml", "registry/nodes.toml"]).unwrap();
        commit(&repo, "base").unwrap();

        // "gitlab" tip: node 7 registers + claims block 3001-4000.
        git(&repo, &["checkout", "-b", "gitlab-tip"]).unwrap();
        write_blocks(&BlockRegistry {
            blocks: vec![mk_block("1", 1, 3000), mk_block("7", 3001, 4000)],
        });
        write_nodes(&NodeRegistry {
            nodes: vec![mk_node("1", "imac"), mk_node("7", "workbox")],
        });
        add(&repo, &["registry/blocks.yaml", "registry/nodes.toml"]).unwrap();
        commit(&repo, "register node 7 + block 3001-4000").unwrap();

        // "origin" tip (diverged): a spec lands and node 1 dispenses ids.
        git(&repo, &["checkout", "-"]).unwrap();
        let mut origin_blocks = BlockRegistry {
            blocks: vec![mk_block("1", 1, 3000)],
        };
        origin_blocks.blocks[0].next = 42;
        write_blocks(&origin_blocks);
        std::fs::create_dir_all(repo.join("objects/TASK/000")).unwrap();
        std::fs::write(repo.join("objects/TASK/000/TASK-1.yaml"), "id: TASK-1\n").unwrap();
        add(
            &repo,
            &["registry/blocks.yaml", "objects/TASK/000/TASK-1.yaml"],
        )
        .unwrap();
        commit(&repo, "session spec commit").unwrap();

        let origin_tip = head_sha(&repo).unwrap();
        let gitlab_tip = git(&repo, &["rev-parse", "gitlab-tip"]).unwrap().stdout;
        let gitlab_tip = gitlab_tip.trim();

        let outcome = merge_union_auto(&repo, "gitlab-tip", "reconcile multi-hub store").unwrap();
        match outcome {
            StorePullOutcome::AutoMerged { notes } => {
                assert!(
                    notes.iter().any(|n| n.contains("block registry")),
                    "blocks.yaml union should be noted: {notes:?}"
                );
            }
            StorePullOutcome::Clean => panic!("diverged registries must conflict then auto-union"),
        }

        // Both tips are ancestors of the union — every hub can fast-forward.
        let union = head_sha(&repo).unwrap();
        assert!(is_ancestor(&repo, &origin_tip, &union).unwrap());
        assert!(is_ancestor(&repo, gitlab_tip, &union).unwrap());

        // The union preserves both hubs' allocations, disjoint, with node 1's
        // dispense progress intact — and the spec file survived.
        let blocks = BlockRegistry::load(&repo.join("registry/blocks.yaml")).unwrap();
        assert_eq!(blocks.blocks.len(), 2);
        assert!(blocks.overlapping_ranges().is_empty());
        assert_eq!(
            blocks
                .blocks
                .iter()
                .find(|b| b.node_id == "1")
                .unwrap()
                .next,
            42
        );
        let nodes = NodeRegistry::load(&repo.join("registry/nodes.toml")).unwrap();
        assert_eq!(nodes.nodes.len(), 2);
        assert!(repo.join("objects/TASK/000/TASK-1.yaml").exists());
    }

    // trace:STORY-1226 | ai:claude
    #[test]
    fn pick_last_writer_prefers_newer_stamp_and_ties_to_ours() {
        let older = "job: x\nlast_run: 2026-09-18T10:00:00Z\nresult: ok\n";
        let newer = "job: x\nlast_run: 2026-09-18T11:00:00Z\nresult: failed:2\n";
        assert_eq!(pick_last_writer(Some(older), Some(newer)).0, "theirs");
        assert_eq!(pick_last_writer(Some(newer), Some(older)).0, "ours");
        assert_eq!(pick_last_writer(Some(older), Some(older)).0, "ours");
        // Episode / due stamps count too.
        let due = "job: x\nlast_run: 2026-09-18T10:00:00Z\ndue_since: 2026-09-18T12:00:00Z\n";
        assert_eq!(pick_last_writer(Some(newer), Some(due)).0, "theirs");
        // A missing side loses.
        assert_eq!(pick_last_writer(None, Some(older)).0, "theirs");
        assert_eq!(pick_last_writer(Some(older), None).0, "ours");
        assert!(is_schedule_ledger_path("schedule/mailbox-triage.yaml"));
        assert!(!is_schedule_ledger_path("schedule/nested/x.yaml"));
        assert!(!is_schedule_ledger_path("objects/TASK/000/TASK-1.yaml"));
    }

    /// Both merge orders, parsed: the result must not depend on which is ours.
    fn merged_both_ways(a: &str, b: &str) -> [serde_yaml::Value; 2] {
        [(a, b), (b, a)].map(|(o, t)| {
            serde_yaml::from_str(&merge_schedule_ledgers(Some(o), Some(t)).1).unwrap()
        })
    }

    // trace:TASK-4259 | ai:claude
    #[test]
    fn schedule_merge_unions_failure_trips_under_the_cap() {
        let side = |run: u32, ids: std::ops::Range<u32>| {
            let trip =
                |i| format!("- {{trip_id: t{i}, status: {run}, at: 2026-09-18T10:{i:02}:00Z}}\n");
            let head = format!("last_run: 2026-09-18T{run}:00:00Z\nfoo: kept\nfailure_trips:\n");
            head + &ids.map(trip).collect::<String>()
        };
        let (a, b) = (side(23, 0..15), side(22, 10..25));
        for m in merged_both_ways(&a, &b) {
            let trips = m["failure_trips"].as_sequence().unwrap();
            let ids = trips.iter().map(|t| t["trip_id"].as_str().unwrap());
            assert!(ids.eq((5..25).map(|i| format!("t{i}"))), "{trips:?}");
            assert_eq!(trips[5]["status"].as_u64(), Some(23), "the winner's t10");
            assert_eq!(m["foo"].as_str(), Some("kept"));
        }
        let l = Some("- list\n");
        assert_eq!(
            merge_schedule_ledgers(l, Some(&a)),
            pick_last_writer(l, Some(&a))
        );
    }

    // trace:TASK-4259 | ai:claude
    #[test]
    fn schedule_merge_due_failure_travels_with_its_due_since_unless_done() {
        let due = "due_since: 2026-09-18T10:00:00Z\ndue_reason: r\ndue_failure: {trip_id: t1}\n";
        let idle = "last_run: 2026-09-18T09:00:00Z\ncold_boot_at: 2026-09-18T13:00:00Z\n";
        for m in merged_both_ways(due, idle) {
            assert_eq!(m["due_since"].as_str(), Some("2026-09-18T10:00:00Z"));
            assert_eq!(m["due_reason"].as_str(), Some("r"));
            assert_eq!(m["due_failure"]["trip_id"].as_str(), Some("t1"));
            assert_eq!(m["cold_boot_at"].as_str(), Some("2026-09-18T13:00:00Z"));
        }
        // Done in one clone after the other's due_since: stays done (rule 4),
        // also when the due side wins on a later cold boot (rule 4b).
        let done = "last_run: 2026-09-18T11:00:00Z\nlast_by: {seat: b}\nresult: done\n";
        let due_booted = format!("{due}cold_boot_at: 2026-09-18T12:00:00Z\n");
        let both = [
            merged_both_ways(due, done),
            merged_both_ways(&due_booted, done),
        ];
        for m in both.concat() {
            for k in ["due_since", "due_reason", "due_failure"] {
                assert!(m.get(k).is_none(), "{k}: {m:?}");
            }
            assert_eq!(m["last_run"].as_str(), Some("2026-09-18T11:00:00Z"));
            assert_eq!(m["last_by"]["seat"].as_str(), Some("b"));
            assert_eq!(m["result"].as_str(), Some("done"));
        }
    }

    /// Two clones that both wrote `schedule/<job>.yaml` must auto-resolve on
    /// merge (last writer wins) instead of parking the store pull forever.
    // trace:STORY-1226 | ai:claude
    #[test]
    fn merge_union_auto_resolves_schedule_ledger_last_writer_wins() {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path().join("store");
        home_fixture_init(&repo).unwrap();
        configure_user(&repo, "Test", "test@example.com").unwrap();
        let write = |text: &str| {
            std::fs::create_dir_all(repo.join("schedule")).unwrap();
            std::fs::write(repo.join("schedule/session-reap.yaml"), text).unwrap();
        };
        write("job: session-reap\nlast_run: 2026-09-18T09:00:00Z\nresult: ok\n");
        add(&repo, &["schedule/session-reap.yaml"]).unwrap();
        commit(&repo, "base").unwrap();

        git(&repo, &["checkout", "-b", "other-tip"]).unwrap();
        write("job: session-reap\nlast_run: 2026-09-18T11:00:00Z\nresult: failed:2\nfailure_trips: [{trip_id: t2, at: '2026-09-18T11:00:00Z', status: 2}]\n");
        add(&repo, &["schedule/session-reap.yaml"]).unwrap();
        commit(&repo, "other clone ran at 11:00").unwrap();

        git(&repo, &["checkout", "-"]).unwrap();
        write("job: session-reap\nlast_run: 2026-09-18T10:00:00Z\nresult: ok\nfailure_trips: [{trip_id: t1, at: '2026-09-18T10:00:00Z', status: 1}]\n");
        add(&repo, &["schedule/session-reap.yaml"]).unwrap();
        commit(&repo, "this clone ran at 10:00").unwrap();

        let outcome = merge_union_auto(&repo, "other-tip", "reconcile").unwrap();
        match outcome {
            StorePullOutcome::AutoMerged { notes } => {
                assert!(
                    notes
                        .iter()
                        .any(|n| n.contains("schedule ledger") && n.contains("theirs")),
                    "{notes:?}"
                );
            }
            StorePullOutcome::Clean => panic!("diverged ledgers must conflict then resolve"),
        }
        let merged = std::fs::read_to_string(repo.join("schedule/session-reap.yaml")).unwrap();
        assert!(merged.contains("11:00:00Z"), "newer run wins: {merged}");
        // trace:TASK-4259 | ai:claude — the losing clone's failure record survives.
        assert!(merged.contains("t1") && merged.contains("t2"), "{merged}");
        assert!(!merge_in_progress(&repo));
    }

    /// A colliding union (two hubs dispensed overlapping ranges) must abort
    /// the merge and leave HEAD untouched — park-and-surface, never guess.
    // trace:BUG-714 | ai:claude
    #[test]
    fn merge_union_auto_aborts_on_block_range_collision() {
        use crate::node::{AgreedIdBlock, BlockRegistry};
        use chrono::Utc;

        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path().join("store");
        home_fixture_init(&repo).unwrap();
        configure_user(&repo, "Test", "test@example.com").unwrap();

        let mk_block = |node: &str, start: u32, end: u32| AgreedIdBlock {
            node_id: node.to_string(),
            owner: format!("owner-{node}"),
            hostname: format!("host-{node}"),
            type_prefix: "*".to_string(),
            range_start: start,
            range_end: end,
            next: start,
            allocated_at: Utc::now(),
            pool_id: None,
        };
        let write_blocks = |blocks: Vec<AgreedIdBlock>| {
            std::fs::create_dir_all(repo.join("registry")).unwrap();
            std::fs::write(
                repo.join("registry/blocks.yaml"),
                serde_yaml::to_string(&BlockRegistry { blocks }).unwrap(),
            )
            .unwrap();
        };

        write_blocks(vec![mk_block("1", 1, 100)]);
        add(&repo, &["registry/blocks.yaml"]).unwrap();
        commit(&repo, "base").unwrap();

        git(&repo, &["checkout", "-b", "other-tip"]).unwrap();
        write_blocks(vec![mk_block("1", 1, 100), mk_block("7", 50, 149)]);
        add(&repo, &["registry/blocks.yaml"]).unwrap();
        commit(&repo, "node 7 overlapping claim").unwrap();

        git(&repo, &["checkout", "-"]).unwrap();
        write_blocks(vec![mk_block("1", 1, 100), mk_block("2", 101, 200)]);
        add(&repo, &["registry/blocks.yaml"]).unwrap();
        commit(&repo, "node 2 disjoint claim").unwrap();

        let head_before = head_sha(&repo).unwrap();
        let err = merge_union_auto(&repo, "other-tip", "reconcile");
        assert!(err.is_err(), "range collision must refuse to union");
        assert_eq!(
            head_sha(&repo).unwrap(),
            head_before,
            "merge must be aborted"
        );
        assert!(
            !merge_in_progress(&repo),
            "no merge may be left in progress"
        );
    }

    // ---- BUG-725: same-user two-machine queue registry collision ----

    #[test]
    fn queue_registry_path_predicate_matches_per_user_files_only() {
        assert!(is_queue_registry_path("registry/queues/joe.yaml"));
        assert!(is_queue_registry_path("store/registry/queues/joe.yaml"));
        assert!(is_queue_registry_path("registry\\queues\\joe.yaml"));
        assert!(!is_queue_registry_path("registry/queues/nested/joe.yaml"));
        assert!(!is_queue_registry_path("registry/blocks.yaml"));
        assert!(!is_queue_registry_path("registry/nodes.toml"));
        assert!(!is_queue_registry_path("objects/bug/000/BUG-1.yaml"));
        assert!(!is_queue_registry_path("registry/queues/joe.yaml.bak"));
    }

    fn queue_entry_for_test(position: i64, added_secs: i64) -> crate::models::QueueEntry {
        crate::models::QueueEntry {
            user_id: "joe".to_string(),
            requirement_id: uuid::Uuid::new_v4(),
            position,
            added_by: "joe".to_string(),
            note: None,
            added_at: chrono::DateTime::from_timestamp(1_750_000_000 + added_secs, 0).unwrap(),
            for_role: Some("implementer".to_string()),
            for_scope: None,
            for_session: None,
            added_by_machine: None,
            advisor_scope_stamp: None,
        }
    }

    fn write_queue_file(repo: &Path, entries: &[crate::models::QueueEntry]) {
        std::fs::create_dir_all(repo.join("registry/queues")).unwrap();
        // trace:TASK-4395 | ai:codex
        // Model the legacy plain scalar for the seed note.
        std::fs::write(
            repo.join("registry/queues/joe.yaml"),
            serde_yaml::to_string(&entries)
                .unwrap()
                .replace("note: 'true'", "note: true"),
        )
        .unwrap();
    }

    /// The BUG-725 acceptance: two machines, same user, concurrent queue
    /// writes → `aida pull` (the store pull-rebase leg) auto-merges instead
    /// of failing with "conflict in non-mergeable path
    /// `registry/queues/joe.yaml`". Both machines' queued entries survive.
    // trace:BUG-725 | ai:claude
    #[test]
    fn pull_rebase_auto_merges_same_user_queue_registry_from_two_machines() {
        let dir = tempfile::tempdir().unwrap();

        // The shared hub the two machines sync through.
        let hub = dir.path().join("hub.git");
        std::fs::create_dir_all(&hub).unwrap();
        git(&hub, &["init", "--bare"]).unwrap();
        git(&hub, &["symbolic-ref", "HEAD", "refs/heads/aida-store"]).unwrap();

        // Machine 1: seed the store with one queued entry and publish.
        let m1 = dir.path().join("machine1");
        home_fixture_init(&m1).unwrap();
        configure_user(&m1, "Joe", "joe@example.com").unwrap();
        git(&m1, &["checkout", "-b", "aida-store"]).unwrap();
        // trace:TASK-4395 | ai:codex
        let mut seed = queue_entry_for_test(1000, 0);
        seed.note = Some("true".into());
        write_queue_file(&m1, std::slice::from_ref(&seed));
        let yaml = std::fs::read_to_string(m1.join("registry/queues/joe.yaml")).unwrap();
        assert!(yaml.lines().any(|line| line.trim() == "note: true"));
        assert!(!yaml.contains("advisor_scope_stamp:"));
        let backend = crate::db::GitBackend::new(&m1).unwrap();
        assert_eq!(
            crate::db::DatabaseBackend::queue_list(&backend, "joe", false).unwrap(),
            [seed.clone()]
        );
        add(&m1, &["registry/queues/joe.yaml"]).unwrap();
        commit(&m1, "seed queue").unwrap();
        git(&m1, &["remote", "add", "origin", hub.to_str().unwrap()]).unwrap();
        assert!(push(&m1, "origin", "aida-store").unwrap());

        // Machine 2: a second clone of the same store, same user.
        git(dir.path(), &["clone", hub.to_str().unwrap(), "machine2"]).unwrap();
        let m2 = dir.path().join("machine2");
        configure_user(&m2, "Joe", "joe@example.com").unwrap();

        // Machine 1 queues one spec and pushes...
        let queued_on_m1 = queue_entry_for_test(2000, 10);
        write_queue_file(&m1, &[seed.clone(), queued_on_m1.clone()]);
        add(&m1, &["registry/queues/joe.yaml"]).unwrap();
        commit(&m1, "queue from machine 1").unwrap();
        assert!(push(&m1, "origin", "aida-store").unwrap());

        // ...while machine 2 concurrently queues a DIFFERENT spec.
        let queued_on_m2 = queue_entry_for_test(2000, 20);
        write_queue_file(&m2, &[seed.clone(), queued_on_m2.clone()]);
        add(&m2, &["registry/queues/joe.yaml"]).unwrap();
        commit(&m2, "queue from machine 2").unwrap();

        // Machine 2 pulls: the textual conflict on joe.yaml must auto-merge.
        let outcome = pull_rebase_auto_merge(&m2, "origin", "aida-store")
            .expect("same-user two-machine queue writes must auto-merge, not fail");
        match outcome {
            StorePullOutcome::AutoMerged { notes } => {
                assert!(
                    notes.iter().any(|n| n.contains("queue registry")),
                    "expected a queue-registry auto-merge note, got: {notes:?}"
                );
            }
            StorePullOutcome::Clean => panic!("expected a conflict to be auto-merged"),
        }
        assert!(!rebase_in_progress(&m2), "rebase must have completed");

        // Every entry survived: the seed plus BOTH machines' concurrent adds.
        let merged: Vec<crate::models::QueueEntry> = serde_yaml::from_str(
            &std::fs::read_to_string(m2.join("registry/queues/joe.yaml")).unwrap(),
        )
        .unwrap();
        let mut got: Vec<uuid::Uuid> = merged.iter().map(|e| e.requirement_id).collect();
        got.sort();
        assert!(merged.contains(&seed));
        let mut want = vec![
            seed.requirement_id,
            queued_on_m1.requirement_id,
            queued_on_m2.requirement_id,
        ];
        want.sort();
        assert_eq!(got, want, "no queue entry may be dropped by the merge");
    }

    // trace:BUG-2613 | ai:codex
    #[test]
    fn pull_merge_add_add_refuses_without_writing() {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path();
        home_fixture_init(repo).unwrap();
        configure_user(repo, "Test", "test@example.com").unwrap();
        assert!(
            git(repo, &["commit", "--allow-empty", "-m", "root"])
                .unwrap()
                .success
        );
        let path = "objects/BUG/000/BUG-1.yaml";
        std::fs::create_dir_all(repo.join("objects/BUG/000")).unwrap();
        assert!(git(repo, &["checkout", "-b", "local"]).unwrap().success);
        let mut req = crate::models::Requirement::new("local".into(), "local body".into());
        std::fs::write(repo.join(path), serde_yaml::to_string(&req).unwrap()).unwrap();
        add(repo, &[path]).unwrap();
        commit(repo, "local add").unwrap();
        assert!(
            git(repo, &["checkout", "-b", "upstream", "HEAD~1"])
                .unwrap()
                .success
        );
        req.title = "upstream".into();
        std::fs::create_dir_all(repo.join("objects/BUG/000")).unwrap();
        std::fs::write(repo.join(path), serde_yaml::to_string(&req).unwrap()).unwrap();
        add(repo, &[path]).unwrap();
        commit(repo, "upstream add").unwrap();
        assert!(!git(repo, &["merge", "local"]).unwrap().success);
        assert!(git_show_stage(repo, 1, path).unwrap().is_none());
        let before = std::fs::read(repo.join(path)).unwrap();
        let error = resolve_spec_conflict(repo, path, true).unwrap_err();
        assert!(error.to_string().contains("no merge base"), "{error}");
        assert_eq!(std::fs::read(repo.join(path)).unwrap(), before);
    }

    // trace:BUG-dba5aefa4a8f4b11ae8f4609ac7dd19a-022 | ai:codex
    #[test]
    fn pull_merge_completion_survives_recovery_in_both_push_orders() {
        use crate::conflict::{merge_spec_upstream, set_status_recorded, LANE_RECOVERY_AUTHOR};
        use crate::models::{Requirement, RequirementStatus::*};
        let path = "objects/TASK/000/TASK-4201.yaml";
        let write = |repo: &Path, req: &Requirement| {
            std::fs::create_dir_all(repo.join(path).parent().unwrap()).unwrap();
            std::fs::write(repo.join(path), serde_yaml::to_string(req).unwrap()).unwrap();
            run_git(repo, &["add", path]);
            run_git(repo, &["commit", "-m", "record status"]);
        };
        let transition = |mut req: Requirement, to, author, time: &str| {
            set_status_recorded(&mut req, to, author);
            req.history.last_mut().unwrap().timestamp =
                format!("2026-12-07T{time}Z").parse().unwrap();
            req
        };
        let mut base = Requirement::new("TASK-4201".into(), "fixture".into());
        base.status = NeedsAttention;
        let base = transition(base, InProgress, "advisor", "06:29:23");
        let mut reset = transition(base.clone(), Approved, LANE_RECOVERY_AUTHOR, "06:31:12");
        let closed = transition(base.clone(), Completed, "advisor", "06:31:20");
        let in_progress = transition(reset.clone(), InProgress, "advisor", "06:31:21");
        let done = transition(in_progress, Done, "advisor", "06:31:22");
        let returned = transition(done.clone(), Approved, "advisor", "06:31:23");
        let local_closed = transition(reset.clone(), Completed, "advisor", "06:31:24");
        let auto_closed = transition(
            done.clone(),
            Completed,
            crate::conflict::AUTO_BUMP_AUTHOR,
            "06:31:23",
        );
        let reopened_done = transition(done.clone(), Approved, "person", "06:31:24");
        for (base, first, second_req, kept, dropped) in [
            (&reset, &returned, &local_closed, Approved, Completed),
            (&reset, &local_closed, &returned, Completed, Done),
            (&base, &reset, &closed, Completed, Approved),
            (&base, &closed, &reset, Completed, Approved),
            (&done, &auto_closed, &reopened_done, Completed, Approved),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let root = dir.path();
            run_git(root, &["init", "-b", "aida-store", "seed"]);
            let seed = root.join("seed");
            configure_user(&seed, "Test", "test@example.com").unwrap();
            write(&seed, base);
            run_git(root, &["clone", "--bare", "seed", "hub"]);
            for (name, req) in [("first", first), ("second", second_req)] {
                run_git(root, &["clone", "hub", name]);
                let repo = root.join(name);
                configure_user(&repo, "Test", "test@example.com").unwrap();
                write(&repo, req);
            }
            run_git(&root.join("first"), &["push", "origin", "aida-store"]);
            let second = root.join("second");
            let StorePullOutcome::AutoMerged { notes } =
                pull_rebase_auto_merge(&second, "origin", "aida-store").unwrap()
            else {
                panic!("expected status conflict");
            };
            assert!(notes[0].contains(&format!("={kept}")), "{notes:?}");
            assert!(
                notes[0].contains(&format!("dropped status {dropped}")),
                "{notes:?}"
            );
            let merged: Requirement =
                serde_yaml::from_str(&run_git(&second, &["show", &format!("HEAD:{path}")]))
                    .unwrap();
            assert_eq!(merged.status, kept);
            let mut expected = first.history.clone();
            expected.extend_from_slice(&second_req.history[base.history.len()..]);
            expected.sort_by_key(|entry| entry.timestamp);
            // Exact order also keeps the person's reopening as the newest entry.
            assert_eq!(merged.history, expected);
            run_git(&second, &["push", "origin", "aida-store"]);
        }
        let reopened = transition(closed.clone(), Approved, "advisor", "06:31:21");
        let merge = |upstream: &Requirement| merge_spec_upstream(&base, upstream, &closed);
        assert_eq!(merge(&reopened).status, Approved);
        for (author, time) in [
            (LANE_RECOVERY_AUTHOR, "2026-12-07T06:31:20Z"),
            (crate::conflict::AUTO_BUMP_AUTHOR, "2026-12-07T06:31:12Z"),
        ] {
            reset.history[1].author = author.into();
            reset.history[1].timestamp = time.parse().unwrap();
            assert_eq!(merge(&reset).status, Approved, "{author} at {time}");
        }
    }

    // trace:BUG-2613 | ai:codex
    #[test]
    fn pull_merge_scalar_conflict_note_and_history() {
        use crate::models::RequirementStatus::{Draft, NeedsAttention};

        for local_status in [Draft, NeedsAttention] {
            check_pull_merge_scalar_conflict_note_and_history(local_status);
        }
    }

    fn check_pull_merge_scalar_conflict_note_and_history(
        local_status: crate::models::RequirementStatus,
    ) {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path();
        home_fixture_init(repo).unwrap();
        configure_user(repo, "Test", "test@example.com").unwrap();
        let path = "objects/BUG/000/BUG-1.yaml";
        std::fs::create_dir_all(repo.join("objects/BUG/000")).unwrap();
        let base = crate::models::Requirement::new("base".into(), "base description".into());
        let write = |req: &crate::models::Requirement| {
            std::fs::write(repo.join(path), serde_yaml::to_string(req).unwrap()).unwrap();
            add(repo, &[path]).unwrap();
        };
        write(&base);
        commit(repo, "base").unwrap();
        assert!(git(repo, &["checkout", "-b", "local"]).unwrap().success);
        let mut local = base.clone();
        local.title = "recover local title".into();
        local.description = "local description".into();
        local.status = local_status;
        local.failure_reason = serde_yaml::from_str(
            "{phase: review, phase_index: 3, kind: refused, detail: fixture, shelved_at: 2026-12-07T06:31:12Z}",
        ).unwrap();
        local.implementation_info = Some(crate::models::ImplementationInfo {
            summary: Some("Local notes: \"quoted\"\nnext line".into()),
            ..Default::default()
        });
        write(&local);
        commit(repo, "local").unwrap();
        assert!(
            git(repo, &["checkout", "-b", "upstream", "HEAD~1"])
                .unwrap()
                .success
        );
        let mut upstream = base.clone();
        upstream.title = "remote title".into();
        upstream.owner = "remote owner".into();
        if local.status != upstream.status {
            upstream.implementation_info = Some(crate::models::ImplementationInfo::implemented());
        }
        write(&upstream);
        commit(repo, "upstream").unwrap();
        assert!(!git(repo, &["merge", "local"]).unwrap().success);
        // As during rebase, stage 2 is upstream and stage 3 is local.
        let note = resolve_spec_conflict(repo, path, true).unwrap();
        assert!(
            note.contains("upstream overrode local fields: title"),
            "{note}"
        );
        let merged: crate::models::Requirement =
            serde_yaml::from_str(&std::fs::read_to_string(repo.join(path)).unwrap()).unwrap();
        assert_eq!(merged.title, upstream.title);
        assert_eq!(merged.owner, upstream.owner);
        assert_eq!(merged.description, local.description);
        assert_eq!(merged.status, local.status);
        assert_eq!(merged.failure_reason, local.failure_reason);
        assert_eq!(merged.implementation_info, upstream.implementation_info);
        let audit = &merged.history.last().unwrap().changes[1];
        assert_eq!(audit.field_name, "implementation_info");
        let expected = serde_json::to_string(&local.implementation_info).unwrap();
        assert_eq!(audit.old_value, expected);
        assert_eq!(
            audit.new_value,
            serde_json::to_string(&upstream.implementation_info).unwrap()
        );
        assert!(
            note.contains(&format!("title, implementation_info (dropped {expected})")),
            "{note}"
        );
        let change = &merged.history.last().unwrap().changes[0];
        assert_eq!(change.field_name, "title");
        assert_eq!(
            serde_json::from_str::<String>(&change.old_value).unwrap(),
            local.title
        );
    }

    // trace:BUG-2609 | ai:codex
    #[test]
    fn bug_2609_rebase_continues_with_failing_inherited_editor() {
        // Isolate the inherited environment in a child; the existing real-Git
        // conflict fixture verifies union contents and absence of rebase state.
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "git_ops::tests::pull_rebase_auto_merges_same_user_queue_registry_from_two_machines",
                "--nocapture",
            ])
            .env("GIT_EDITOR", "false")
            .output()
            .unwrap();
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(
            output.status.success() && stdout.contains("1 passed"),
            "{stdout}\n{}",
            String::from_utf8_lossy(&output.stderr)
        );
    }

    // The typed merge and the end-to-end pull live with the record's schema
    // in aida-cli-lib (timing_record / bug_2550 tests).
    // trace:BUG-2550 | ai:claude
    #[test]
    fn bug_2550_timing_record_paths() {
        assert!(is_timing_record_path("timings/BUG/000/BUG-9.json"));
        assert!(!is_timing_record_path("timings/BUG-9.json"));
        assert!(!is_timing_record_path("objects/BUG/000/BUG-9.json"));
    }

    // A failed plain store pull owns the rebase it started and must abort it
    // before returning, restoring the branch checkout. trace:BUG-1229 | ai:codex
    #[test]
    fn failed_pull_rebase_aborts_and_restores_branch() {
        let dir = tempfile::tempdir().unwrap();
        let hub = dir.path().join("hub.git");
        std::fs::create_dir_all(&hub).unwrap();
        git(&hub, &["init", "--bare"]).unwrap();

        let first = dir.path().join("first");
        home_fixture_init(&first).unwrap();
        configure_user(&first, "Test", "test@example.com").unwrap();
        git(&first, &["checkout", "-b", "aida-store"]).unwrap();
        std::fs::write(first.join("shared.yaml"), "value: seed\n").unwrap();
        add(&first, &["shared.yaml"]).unwrap();
        commit(&first, "seed").unwrap();
        git(&first, &["remote", "add", "origin", hub.to_str().unwrap()]).unwrap();
        assert!(push(&first, "origin", "aida-store").unwrap());
        git(&hub, &["symbolic-ref", "HEAD", "refs/heads/aida-store"]).unwrap();

        git(dir.path(), &["clone", hub.to_str().unwrap(), "second"]).unwrap();
        let second = dir.path().join("second");
        configure_user(&second, "Test", "test@example.com").unwrap();

        std::fs::write(first.join("shared.yaml"), "value: remote\n").unwrap();
        add(&first, &["shared.yaml"]).unwrap();
        commit(&first, "remote edit").unwrap();
        assert!(push(&first, "origin", "aida-store").unwrap());

        std::fs::write(second.join("shared.yaml"), "value: local\n").unwrap();
        add(&second, &["shared.yaml"]).unwrap();
        commit(&second, "local edit").unwrap();
        let local_head = head_sha(&second).unwrap();

        let err = pull_rebase(&second, "origin", "aida-store")
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("rebase conflict in non-mergeable path `shared.yaml`"),
            "{err}"
        );
        assert!(!rebase_in_progress(&second));
        assert_eq!(current_branch(&second).unwrap(), "aida-store");
        assert_eq!(head_sha(&second).unwrap(), local_head);
        // Assert the committed blob via `git show`, not the working-tree file:
        // `git show` reads the object directly, bypassing the checkout-time
        // core.autocrlf filter that rewrites LF to CRLF on Windows. The test
        // exists to prove the abort restored the commit, not a particular
        // checkout line-ending encoding.
        // trace:BUG-1283 | ai:claude
        let restored_blob = git(&second, &["show", "HEAD:shared.yaml"]).unwrap().stdout;
        assert_eq!(restored_blob, "value: local");
    }

    // trace:TASK-1604 | ai:codex
    #[test]
    fn store_pull_pins_single_branch_and_preserves_shared_fetch_head() {
        let dir = tempfile::tempdir().unwrap();
        let hub = dir.path().join("hub.git");
        std::fs::create_dir_all(&hub).unwrap();
        assert!(git(&hub, &["init", "--bare"]).unwrap().success);
        let first = dir.path().join("first");
        home_fixture_init(&first).unwrap();
        configure_user(&first, "Test", "test@example.com").unwrap();
        assert!(
            git(&first, &["checkout", "-b", "aida-store"])
                .unwrap()
                .success
        );
        std::fs::write(first.join("seed"), "seed").unwrap();
        add_all(&first, ".").unwrap();
        commit(&first, "seed").unwrap();
        assert!(
            git(&first, &["remote", "add", "origin", hub.to_str().unwrap()])
                .unwrap()
                .success
        );
        assert!(push(&first, "origin", "aida-store").unwrap());
        assert!(
            git(&hub, &["symbolic-ref", "HEAD", "refs/heads/aida-store"])
                .unwrap()
                .success
        );
        assert!(
            git(dir.path(), &["clone", hub.to_str().unwrap(), "second"])
                .unwrap()
                .success
        );
        let second = dir.path().join("second");
        configure_user(&second, "Test", "test@example.com").unwrap();
        // A wildcard plus a second mapping for the store must not broaden
        // the rebase target. Also leave two merge candidates in FETCH_HEAD.
        assert!(
            git(
                &second,
                &[
                    "config",
                    "--add",
                    "remote.origin.fetch",
                    "+refs/heads/aida-store:refs/remotes/origin/store-copy"
                ]
            )
            .unwrap()
            .success
        );
        assert!(git(&first, &["checkout", "-b", "main"]).unwrap().success);
        std::fs::write(first.join("code-only"), "code").unwrap();
        add_all(&first, ".").unwrap();
        commit(&first, "code change").unwrap();
        assert!(push(&first, "origin", "main").unwrap());
        assert!(git(&first, &["checkout", "aida-store"]).unwrap().success);
        std::fs::write(first.join("store-only"), "store").unwrap();
        add_all(&first, ".").unwrap();
        commit(&first, "store change").unwrap();
        assert!(push(&first, "origin", "aida-store").unwrap());
        let expected = head_sha(&first).unwrap();
        assert!(
            git(&second, &["fetch", "origin", "main", "aida-store"])
                .unwrap()
                .success
        );
        let fetch_head = second.join(".git/FETCH_HEAD");
        let shared = std::fs::read(&fetch_head).unwrap();
        assert_eq!(String::from_utf8_lossy(&shared).lines().count(), 2);

        // Pin the store, then simulate a concurrent code fetch before rebase.
        let pinned = fetch_rebase_target(&second, "origin", "aida-store").unwrap();
        assert_eq!(pinned, expected);
        for tracking in [
            "refs/remotes/origin/aida-store",
            "refs/remotes/origin/store-copy",
        ] {
            assert_eq!(
                git(&second, &["rev-parse", tracking]).unwrap().stdout,
                expected
            );
        }
        assert_eq!(std::fs::read(&fetch_head).unwrap(), shared);
        assert!(git(&second, &["fetch", "origin", "main"]).unwrap().success);
        assert!(git(&second, &["rebase", &pinned]).unwrap().success);
        assert_eq!(head_sha(&second).unwrap(), expected);
        assert!(!second.join("code-only").exists());

        // Both public pull paths leave another caller's FETCH_HEAD alone.
        assert!(
            git(&second, &["fetch", "origin", "main", "aida-store"])
                .unwrap()
                .success
        );
        let shared = std::fs::read(&fetch_head).unwrap();
        pull_rebase(&second, "origin", "aida-store").unwrap();
        pull_rebase_auto_merge(&second, "origin", "aida-store").unwrap();
        assert_eq!(std::fs::read(&fetch_head).unwrap(), shared);
        assert_eq!(head_sha(&second).unwrap(), expected);
        assert!(git(
            &second,
            &[
                "for-each-ref",
                "--format=%(refname)",
                "refs/aida/store-pull/"
            ]
        )
        .unwrap()
        .stdout
        .is_empty());
        let before = head_sha(&second).unwrap();
        assert!(pull_rebase(&second, "origin", "missing")
            .unwrap_err()
            .to_string()
            .contains("store fetch failed"));
        assert_eq!(head_sha(&second).unwrap(), before);
        assert!(!rebase_in_progress(&second));
        assert!(git(
            &second,
            &[
                "for-each-ref",
                "--format=%(refname)",
                "refs/aida/store-pull/"
            ]
        )
        .unwrap()
        .stdout
        .is_empty());
    }

    /// `git pull` forwards its remote and branch to `git fetch` without
    /// `--end-of-options`, so the pull helpers refuse a dash-led value before
    /// git runs: an `--upload-pack=<cmd>` payload in either slot runs nothing.
    // trace:BUG-1624 | ai:claude
    #[test]
    #[allow(deprecated)]
    fn pull_helpers_refuse_option_like_remote_or_branch() {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path().join("repo");
        home_fixture_init(&repo).unwrap();
        configure_user(&repo, "Test", "test@example.com").unwrap();
        git(&repo, &["checkout", "-b", "aida-store"]).unwrap();
        std::fs::write(repo.join("a.yaml"), "a: 1\n").unwrap();
        add(&repo, &["a.yaml"]).unwrap();
        commit(&repo, "seed").unwrap();
        git(&repo, &["remote", "add", "origin", "."]).unwrap();
        let before = head_sha(&repo).unwrap();

        let payload = "--upload-pack=touch pwned;false";
        let padded = "  --upload-pack=touch pwned;false";
        for (remote, branch) in [
            ("origin", payload),
            (payload, "aida-store"),
            ("origin", padded),
        ] {
            let errs = vec![
                pull_rebase(&repo, remote, branch).unwrap_err().to_string(),
                pull(&repo, remote, branch).unwrap_err().to_string(),
                #[cfg(feature = "native")]
                pull_rebase_auto_merge(&repo, remote, branch)
                    .unwrap_err()
                    .to_string(),
            ];
            for err in errs {
                assert!(err.contains("starts with `-`"), "{err}");
            }
            assert!(
                !repo.join("pwned").exists(),
                "git ran the upload-pack payload"
            );
        }
        assert_eq!(head_sha(&repo).unwrap(), before);
        // An ordinary pull still works.
        pull_rebase(&repo, "origin", "aida-store").unwrap();
        assert!(reject_option_like("branch", "main").is_ok());
    }

    // trace:TASK-1717 | ai:claude — the gate is one store-writer transaction:
    // with another writer holding the lock it creates, reads and writes
    // nothing (not even the registry dir) until the lock is free.
    #[test]
    fn task_1717_merge_gate_waits_for_the_store_lock_before_touching_anything() {
        use crate::models::{Requirement, RequirementType};
        use std::sync::mpsc;
        use std::time::Duration;
        let dir = tempfile::tempdir().unwrap();
        let store = dir.path().to_path_buf();
        let objects = store.join("objects");
        std::fs::create_dir_all(&objects).unwrap();
        let mut pending = Requirement::new("TASK-2-001".into(), String::new());
        pending.spec_id = Some("TASK-2-001".into());
        pending.req_type = RequirementType::Task;
        crate::object_store::write_object(&objects, &pending).unwrap();
        home_fixture_init(&store).unwrap();
        configure_user(&store, "Test", "test@example.com").unwrap();

        let (tx, rx) = mpsc::channel();
        let (held_tx, held_rx) = mpsc::channel();
        let (go_tx, go_rx) = mpsc::channel::<()>();
        let s2 = store.clone();
        let holder = std::thread::spawn(move || {
            crate::db::with_store_write_lock(&s2, || {
                held_tx.send(()).unwrap();
                go_rx.recv().unwrap();
                Ok(())
            })
            .unwrap();
        });
        held_rx.recv().unwrap();
        let s3 = store.clone();
        let gate = std::thread::spawn(move || tx.send(home_fixture_merge_gate(&s3)).unwrap());
        std::thread::sleep(Duration::from_millis(300));
        assert!(rx.try_recv().is_err(), "the gate waits for the lock");
        assert!(
            !store.join("registry").exists(),
            "nothing created before the lock"
        );
        go_tx.send(()).unwrap();
        holder.join().unwrap();
        let assignments = rx.recv_timeout(Duration::from_secs(30)).unwrap().unwrap();
        gate.join().unwrap();
        assert_eq!(assignments.len(), 1);
        assert!(store.join("registry/agreed_counters.toml").exists());
        assert!(
            !has_changes(&store).unwrap(),
            "counters and objects committed"
        );
    }

    // trace:TASK-1717 | ai:claude — `sync_objects` commits under the lock and
    // pushes the captured commit after releasing it: a pre-push hook finds the
    // lock free, and origin receives exactly that commit.
    #[cfg(unix)]
    #[test]
    fn task_1717_sync_objects_pushes_the_captured_commit_outside_the_lock() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let bare = dir.path().join("origin.git");
        run_git(
            dir.path(),
            &["init", "-q", "--bare", "-b", "main", "origin.git"],
        );
        let repo = dir.path().join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        run_git(&repo, &["init", "-q", "-b", "main"]);
        run_git(&repo, &["config", "user.email", "t@example.com"]);
        run_git(&repo, &["config", "user.name", "t"]);
        run_git(&repo, &["commit", "-q", "--allow-empty", "-m", "seed"]);
        run_git(&repo, &["remote", "add", "origin", bare.to_str().unwrap()]);
        run_git(&repo, &["push", "-q", "origin", "main"]);
        // Lock files stay out of commits, like a real store's .gitignore.
        std::fs::write(repo.join(".gitignore"), ".aida/*.lock\n").unwrap();
        run_git(&repo, &["add", ".gitignore"]);
        run_git(&repo, &["commit", "-qm", "ignore"]);
        let log = dir.path().join("prepush.log");
        let hook = repo.join(".git/hooks/pre-push");
        std::fs::write(
            &hook,
            format!(
                "#!/bin/sh\nif flock -n '{}' true; then echo free; else echo held; fi >> '{}'\ncat >> '{}'\n",
                crate::db::store_write_lock_path(&repo).display(),
                log.display(),
                log.display()
            ),
        )
        .unwrap();
        std::fs::set_permissions(&hook, std::fs::Permissions::from_mode(0o755)).unwrap();
        std::fs::create_dir_all(repo.join("objects")).unwrap();
        std::fs::write(repo.join("objects/a.yaml"), "a: 1\n").unwrap();

        assert!(sync_objects(&repo, "chore: sync objects").unwrap());
        let head = run_git(&repo, &["rev-parse", "HEAD"]);
        let log = std::fs::read_to_string(&log).unwrap();
        assert!(log.starts_with("free\n"), "{log}");
        assert!(log.contains(&head), "pushed the captured commit: {log}");
        assert_eq!(run_git(&bare, &["rev-parse", "refs/heads/main"]), head);
    }

    // trace:TASK-1717 | ai:claude — publication cannot run inside a
    // store-writer transaction: the nested call is refused before it stages
    // or commits anything, and the caller's lock is never released for it.
    #[test]
    fn task_1717_sync_objects_refuses_to_publish_inside_a_transaction() {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path().join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        run_git(&repo, &["init", "-q", "-b", "main"]);
        run_git(&repo, &["config", "user.email", "t@example.com"]);
        run_git(&repo, &["config", "user.name", "t"]);
        run_git(&repo, &["commit", "-q", "--allow-empty", "-m", "seed"]);
        let head = run_git(&repo, &["rev-parse", "HEAD"]);
        let err = crate::db::with_store_write_lock(&repo, || {
            std::fs::create_dir_all(repo.join("objects")).unwrap();
            std::fs::write(repo.join("objects/a.yaml"), "a: 1\n").unwrap();
            let nested = sync_objects(&repo, "chore: nested");
            assert!(
                crate::db::store_write_lock_held(&repo),
                "caller still holds its lock"
            );
            nested
        })
        .unwrap_err();
        assert!(
            err.to_string()
                .contains("cannot run inside a store-writer transaction"),
            "{err:#}"
        );
        assert_eq!(
            run_git(&repo, &["rev-parse", "HEAD"]),
            head,
            "nothing committed"
        );
        assert_eq!(
            run_git(&repo, &["diff", "--cached", "--name-only"]),
            "",
            "nothing staged"
        );
        // The supported composition: write in the transaction, publish after.
        let push =
            crate::db::with_store_write_lock(&repo, || push_exact(&repo, "origin", &head, "main"))
                .unwrap_err();
        assert!(push.to_string().contains("refusing to push"), "{push:#}");
    }

    /// Every form `aida init`/`scaffold apply` leaves in `.git/hooks/` is
    /// supported through the real directory walk: a symlink to the template,
    /// a wrapped copy with the current header, and a wrapped copy with an
    /// older header over the same body. A wrapped copy whose body drifted is
    /// refused naming `aida scaffold apply`; the same file non-executable is
    /// skipped, since git ignores it.
    // trace:TASK-1717 | ai:claude
    #[cfg(unix)]
    #[test]
    fn task_1717_installed_hook_forms_are_supported() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path().join("store");
        home_fixture_init(&repo).unwrap();
        let hooks = repo.join(".git/hooks");
        std::fs::create_dir_all(&hooks).unwrap();
        let executable = |path: &Path, body: &str| {
            std::fs::write(path, body).unwrap();
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
        };
        let tpl = |key: &str| crate::templates::EMBEDDED_TEMPLATES[key];
        let wrapped = |name: &str, key: &str| {
            crate::scaffolding::wrap_with_aida_header(
                Path::new(&format!(".git/hooks/{name}")),
                tpl(key),
            )
        };
        // pre-commit: symlink to a template copy elsewhere (the AIDA
        // checkout's own profile).
        let template_copy = dir.path().join("aida-pre-commit.sh");
        executable(&template_copy, tpl("hooks/aida-pre-commit.sh"));
        std::os::unix::fs::symlink(&template_copy, hooks.join("pre-commit")).unwrap();
        // commit-msg: current scaffolder output.
        executable(
            &hooks.join("commit-msg"),
            &wrapped("commit-msg", "hooks/aida-commit-msg"),
        );
        // post-commit: older header over this build's body.
        let older = wrapped("post-commit", "hooks/aida-post-commit.sh").replacen(
            "# AIDA Generated: v",
            "# AIDA Generated: v0.0.1-old-",
            1,
        );
        executable(&hooks.join("post-commit"), &older);
        // prepare-commit-msg: scaffolded store-pair hook.
        executable(
            &hooks.join("prepare-commit-msg"),
            &wrapped("prepare-commit-msg", "hooks/aida-store-pair.sh"),
        );
        ensure_store_hooks_supported(&repo).expect("installed AIDA hook profile is supported");

        // A generated hook whose body drifted is refused with upgrade guidance.
        let drifted = format!("{}\necho drifted\n", older.trim_end());
        executable(&hooks.join("post-commit"), &drifted);
        let err = ensure_store_hooks_supported(&repo).unwrap_err().to_string();
        assert!(err.contains("`post-commit`"), "{err}");
        assert!(
            err.contains("aida scaffold upgrade --only git-hooks"),
            "{err}"
        );
        assert!(err.contains("Nothing was changed"), "{err}");
        // Non-executable, git ignores it; so does the classifier.
        std::fs::set_permissions(
            hooks.join("post-commit"),
            std::fs::Permissions::from_mode(0o644),
        )
        .unwrap();
        ensure_store_hooks_supported(&repo).expect("non-executable hooks are skipped");
        // A dangling symlink is nothing git can run: skipped like a missing
        // hook (metadata follows the link and reports NotFound).
        std::fs::remove_file(&template_copy).unwrap();
        ensure_store_hooks_supported(&repo).expect("dangling symlink hooks are skipped");
    }

    /// Uninstall removes only hooks that are byte-for-byte this build's
    /// shipped hook; an edited AIDA hook, a custom hook and a symlink stay.
    // trace:STORY-1741 | ai:claude
    #[cfg(unix)]
    #[test]
    fn story_1741_uninstall_removes_only_owned_shipped_hooks() {
        // trace:STORY-1741.ac7e5256 | ai:claude
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path().join("p");
        home_fixture_init(&repo).unwrap();
        let hooks = repo.join(".git/hooks");
        std::fs::create_dir_all(&hooks).unwrap();
        let wrapped = |name: &str, key: &str| {
            crate::scaffolding::wrap_with_aida_header(
                Path::new(&format!(".git/hooks/{name}")),
                crate::templates::EMBEDDED_TEMPLATES[key],
            )
        };
        let shipped = wrapped("pre-commit", "hooks/aida-pre-commit.sh");
        let edited = format!(
            "{}\necho mine\n",
            wrapped("commit-msg", "hooks/aida-commit-msg").trim_end()
        );
        std::fs::write(hooks.join("pre-commit"), &shipped).unwrap();
        std::fs::write(hooks.join("commit-msg"), &edited).unwrap();
        std::fs::write(hooks.join("post-commit"), "#!/bin/sh\necho custom\n").unwrap();
        let elsewhere = dir.path().join("their-hook");
        std::fs::write(&elsewhere, &shipped).unwrap();
        std::os::unix::fs::symlink(&elsewhere, hooks.join("post-merge")).unwrap();

        let planned = remove_shipped_aida_hooks(&repo, true).unwrap();
        assert_eq!(planned.removed, [hooks.join("pre-commit")]);
        assert!(
            hooks.join("pre-commit").exists(),
            "a dry run removes nothing"
        );

        let report = remove_shipped_aida_hooks(&repo, false).unwrap();
        assert_eq!(report, planned);
        assert!(!hooks.join("pre-commit").exists());
        assert_eq!(
            std::fs::read_to_string(hooks.join("commit-msg")).unwrap(),
            edited
        );
        assert!(hooks.join("post-commit").exists());
        assert!(elsewhere.exists() && hooks.join("post-merge").is_symlink());
        let kept: Vec<&Path> = report.kept.iter().map(|(p, _)| p.as_path()).collect();
        assert!(
            kept.contains(&hooks.join("commit-msg").as_path()),
            "{kept:?}"
        );
        assert!(
            kept.contains(&hooks.join("post-merge").as_path()),
            "{kept:?}"
        );
        assert_eq!(
            remove_shipped_aida_hooks(&repo, false)
                .unwrap()
                .removed
                .len(),
            0
        );
    }

    /// BUG-1977: two stale generated hooks are refused together, naming the
    /// hook-only refresh; that refresh backs both up and replaces them, leaves
    /// a custom hook and every non-hook file alone, and the next store-write
    /// check passes.
    // trace:BUG-1977 | ai:claude
    #[cfg(unix)]
    #[test]
    fn bug_1977_stale_hooks_listed_together_and_refreshed_alone() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path().join("store");
        home_fixture_init(&repo).unwrap();
        let hooks = repo.join(".git/hooks");
        std::fs::create_dir_all(&hooks).unwrap();
        let executable = |path: &Path, body: &str| {
            std::fs::write(path, body).unwrap();
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
        };
        let wrapped = |name: &str, key: &str| {
            crate::scaffolding::wrap_with_aida_header(
                Path::new(&format!(".git/hooks/{name}")),
                crate::templates::EMBEDDED_TEMPLATES[key],
            )
        };
        let stale =
            |name: &str, key: &str| format!("{}\necho old\n", wrapped(name, key).trim_end());
        let stale_pre = stale("pre-commit", "hooks/aida-pre-commit.sh");
        let stale_pair = stale("prepare-commit-msg", "hooks/aida-store-pair.sh");
        executable(&hooks.join("pre-commit"), &stale_pre);
        executable(&hooks.join("prepare-commit-msg"), &stale_pair);
        // (c) a custom hook (no generated header) that runs no aida writer.
        let custom = "#!/bin/sh\necho custom\n";
        executable(&hooks.join("post-commit"), custom);
        // Drifted non-hook scaffold files.
        for (file, body) in [
            ("README.md", "my readme\n"),
            ("CLAUDE.md", "my charter\n"),
            (".claude/skills/aida-commit/SKILL.md", "drifted skill\n"),
        ] {
            let path = repo.join(file);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, body).unwrap();
        }

        // (a) one refusal naming both stale hooks and the hook-only command.
        let err = ensure_store_hooks_supported(&repo).unwrap_err().to_string();
        assert!(err.contains("`pre-commit`"), "{err}");
        assert!(err.contains("`prepare-commit-msg`"), "{err}");
        assert!(
            err.contains("aida scaffold upgrade --only git-hooks"),
            "{err}"
        );
        assert!(!err.contains("scaffold apply"), "{err}");
        assert!(!err.contains("init --force"), "{err}");
        assert!(err.contains("Nothing was changed"), "{err}");

        // A dry run reports both and writes nothing.
        let planned = refresh_stale_aida_hooks(&repo, true).unwrap().refreshed;
        assert_eq!(planned.len(), 2, "{planned:?}");
        assert_eq!(
            std::fs::read_to_string(hooks.join("pre-commit")).unwrap(),
            stale_pre
        );
        assert!(planned
            .iter()
            .all(|h| h.backup.as_ref().is_some_and(|b| !b.exists())));

        // (b) the refresh replaces both, keeps backups, touches nothing else.
        let report = refresh_stale_aida_hooks(&repo, false).unwrap();
        assert!(report.manual.is_empty(), "{report:?}");
        let done = report.refreshed;
        let names: Vec<&str> = done.iter().map(|h| h.name.as_str()).collect();
        assert_eq!(names, ["pre-commit", "prepare-commit-msg"]);
        for hook in &done {
            assert_eq!(
                hook.backup.as_ref().unwrap().parent(),
                Some(hooks.as_path())
            );
            let body = std::fs::read_to_string(&hook.path).unwrap();
            assert_eq!(
                classify_hook(&hook.name, &body),
                HookKind::Shipped,
                "{}",
                hook.name
            );
            let mode = std::fs::metadata(&hook.path).unwrap().permissions().mode();
            assert_eq!(mode & 0o111, 0o111, "{} stays executable", hook.name);
        }
        assert_eq!(
            std::fs::read_to_string(done[0].backup.as_ref().unwrap()).unwrap(),
            stale_pre
        );
        assert_eq!(
            std::fs::read_to_string(done[1].backup.as_ref().unwrap()).unwrap(),
            stale_pair
        );
        assert_eq!(
            std::fs::read_to_string(hooks.join("post-commit")).unwrap(),
            custom
        );
        assert_eq!(
            std::fs::read_to_string(repo.join("README.md")).unwrap(),
            "my readme\n"
        );
        assert_eq!(
            std::fs::read_to_string(repo.join("CLAUDE.md")).unwrap(),
            "my charter\n"
        );
        assert_eq!(
            std::fs::read_to_string(repo.join(".claude/skills/aida-commit/SKILL.md")).unwrap(),
            "drifted skill\n"
        );
        ensure_store_hooks_supported(&repo).expect("refreshed hooks are supported");
        assert_eq!(
            refresh_stale_aida_hooks(&repo, false).unwrap(),
            StaleHookReport::default()
        );

        // A second refresh never overwrites an earlier backup.
        executable(
            &hooks.join("pre-commit"),
            &stale_pre.replace("echo old", "echo newer"),
        );
        let again = refresh_stale_aida_hooks(&repo, false).unwrap().refreshed;
        assert_eq!(again.len(), 1);
        assert_ne!(again[0].backup, done[0].backup);
        assert_eq!(
            std::fs::read_to_string(done[0].backup.as_ref().unwrap()).unwrap(),
            stale_pre
        );
        assert!(std::fs::read_to_string(again[0].backup.as_ref().unwrap())
            .unwrap()
            .contains("echo newer"));

        // A stale hook the refresh cannot replace is reported for manual
        // action, never as "all match": a symlink (never written through)
        // and a generated header under a name AIDA ships no hook for.
        let elsewhere = dir.path().join("elsewhere-hook");
        executable(&elsewhere, &stale("commit-msg", "hooks/aida-commit-msg"));
        std::os::unix::fs::symlink(&elsewhere, hooks.join("commit-msg")).unwrap();
        executable(
            &hooks.join("pre-rebase"),
            &wrapped("pre-rebase", "hooks/aida-pre-commit.sh"),
        );
        let err = ensure_store_hooks_supported(&repo).unwrap_err().to_string();
        assert!(
            err.contains("`commit-msg`") && err.contains("`pre-rebase`"),
            "{err}"
        );
        let report = refresh_stale_aida_hooks(&repo, false).unwrap();
        assert!(report.refreshed.is_empty(), "{report:?}");
        let manual: Vec<&str> = report.manual.iter().map(|h| h.name.as_str()).collect();
        assert_eq!(manual, ["commit-msg", "pre-rebase"]);
        assert!(report.manual[0].reason.contains("symlink"), "{report:?}");
        assert!(
            report.manual[1]
                .reason
                .contains("ships no `pre-rebase` hook"),
            "{report:?}"
        );
        assert!(std::fs::read_to_string(&elsewhere)
            .unwrap()
            .ends_with("echo old\n"));
    }

    /// BUG-2009: an AIDA hook git skips for lack of an executable bit is
    /// stale. Current content at 0644 gets a mode-only fix (no backup, same
    /// bytes); a stale body at 0644 is replaced and made 0755; a stale body
    /// at 0700 comes out 0755 (set explicitly, not copied); a non-executable
    /// custom hook is left alone; a symlink whose target is not executable
    /// is manual. The store-write check is unaffected by mode (git never
    /// runs those hooks, so they cannot re-enter the store lock).
    // trace:BUG-2009 | ai:claude
    #[cfg(unix)]
    #[test]
    fn bug_2009_non_executable_aida_hooks_are_stale_and_fixed_to_0755() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path().join("store");
        home_fixture_init(&repo).unwrap();
        let hooks = repo.join(".git/hooks");
        std::fs::create_dir_all(&hooks).unwrap();
        let with_mode = |path: &Path, body: &str, mode: u32| {
            std::fs::write(path, body).unwrap();
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
        };
        let mode_of = |path: &Path| std::fs::metadata(path).unwrap().permissions().mode() & 0o777;
        let wrapped = |name: &str, key: &str| {
            crate::scaffolding::wrap_with_aida_header(
                Path::new(&format!(".git/hooks/{name}")),
                crate::templates::EMBEDDED_TEMPLATES[key],
            )
        };
        // Current content, 0644: what aida-relay and this repo had.
        let current = wrapped("post-commit", "hooks/aida-post-commit.sh");
        with_mode(&hooks.join("post-commit"), &current, 0o644);
        // Stale body, 0644.
        let stale_msg = format!(
            "{}\necho old\n",
            wrapped("commit-msg", "hooks/aida-commit-msg").trim_end()
        );
        with_mode(&hooks.join("commit-msg"), &stale_msg, 0o644);
        // Stale body, executable but 0700.
        let stale_pre = format!(
            "{}\necho old\n",
            wrapped("pre-commit", "hooks/aida-pre-commit.sh").trim_end()
        );
        with_mode(&hooks.join("pre-commit"), &stale_pre, 0o700);
        // Custom, non-executable: the user's business.
        with_mode(&hooks.join("post-merge"), "#!/bin/sh\necho mine\n", 0o644);
        // A generated header under a name AIDA ships no hook for, disabled:
        // git skips it and there is nothing to replace it with.
        with_mode(
            &hooks.join("pre-rebase"),
            &wrapped("pre-rebase", "hooks/aida-pre-commit.sh"),
            0o644,
        );

        // Dry run: listed, nothing written.
        let planned = refresh_stale_aida_hooks(&repo, true).unwrap();
        assert!(planned.manual.is_empty(), "{planned:?}");
        let names: Vec<(&str, bool, bool)> = planned
            .refreshed
            .iter()
            .map(|h| (h.name.as_str(), h.backup.is_some(), h.not_executable))
            .collect();
        assert_eq!(
            names,
            [
                ("pre-commit", true, false),
                ("commit-msg", true, true),
                ("post-commit", false, true),
            ]
        );
        assert_eq!(mode_of(&hooks.join("post-commit")), 0o644);
        assert_eq!(mode_of(&hooks.join("commit-msg")), 0o644);

        let report = refresh_stale_aida_hooks(&repo, false).unwrap();
        assert_eq!(report.refreshed.len(), 3, "{report:?}");
        for name in ["pre-commit", "commit-msg", "post-commit"] {
            let path = hooks.join(name);
            assert_eq!(mode_of(&path), 0o755, "{name}");
            let body = std::fs::read_to_string(&path).unwrap();
            assert_eq!(classify_hook(name, &body), HookKind::Shipped, "{name}");
        }
        // Mode-only fix: same bytes, no backup.
        assert_eq!(
            std::fs::read_to_string(hooks.join("post-commit")).unwrap(),
            current
        );
        let backups: Vec<String> = std::fs::read_dir(&hooks)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .filter(|n| n.contains(".aida-stale-"))
            .collect();
        assert_eq!(backups.len(), 2, "{backups:?}");
        assert!(backups.iter().all(|b| !b.starts_with("post-commit")));
        // Custom and unshippable non-executable hooks untouched.
        assert_eq!(mode_of(&hooks.join("post-merge")), 0o644);
        assert_eq!(mode_of(&hooks.join("pre-rebase")), 0o644);
        assert_eq!(
            refresh_stale_aida_hooks(&repo, false).unwrap(),
            StaleHookReport::default()
        );

        // A shipped hook symlinked to a non-executable file is manual: the
        // refresh never chmods through a link.
        let elsewhere = dir.path().join("post-checkout-target");
        with_mode(
            &elsewhere,
            crate::templates::EMBEDDED_TEMPLATES["hooks/aida-sync-agent-skills.sh"],
            0o644,
        );
        std::os::unix::fs::symlink(&elsewhere, hooks.join("post-checkout")).unwrap();
        let report = refresh_stale_aida_hooks(&repo, false).unwrap();
        assert!(report.refreshed.is_empty(), "{report:?}");
        assert_eq!(report.manual.len(), 1, "{report:?}");
        assert_eq!(report.manual[0].name, "post-checkout");
        assert!(report.manual[0].reason.contains("chmod 755"), "{report:?}");
        assert_eq!(mode_of(&elsewhere), 0o644);
    }

    /// BUG-2003 (1): a custom hook that runs aida no longer hides the stale
    /// generated hooks next to it: one refusal names both, and the stale
    /// hook's refresh command.
    // trace:BUG-2003 | ai:claude
    #[cfg(unix)]
    #[test]
    fn bug_2003_custom_aida_hook_and_stale_hooks_refused_together() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path().join("store");
        home_fixture_init(&repo).unwrap();
        let hooks = repo.join(".git/hooks");
        std::fs::create_dir_all(&hooks).unwrap();
        let executable = |path: &Path, body: &str| {
            std::fs::write(path, body).unwrap();
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
        };
        let stale = format!(
            "{}\necho old\n",
            crate::scaffolding::wrap_with_aida_header(
                Path::new(".git/hooks/pre-commit"),
                crate::templates::EMBEDDED_TEMPLATES["hooks/aida-pre-commit.sh"],
            )
            .trim_end()
        );
        executable(&hooks.join("pre-commit"), &stale);
        executable(
            &hooks.join("post-commit"),
            "#!/bin/sh\naida edit TASK-1 --status done\n",
        );
        executable(&hooks.join("post-merge"), "#!/bin/sh\naida sync\n");
        let err = ensure_store_hooks_supported(&repo).unwrap_err().to_string();
        assert!(err.contains("`pre-commit`"), "{err}");
        assert!(err.contains("`post-commit`"), "{err}");
        assert!(err.contains("`post-merge`"), "{err}");
        assert!(err.contains("aida edit TASK-1"), "{err}");
        assert!(err.contains("2 git hook(s) call aida"), "{err}");
        assert_eq!(
            err.matches("is not a shipped AIDA hook").count(),
            2,
            "{err}"
        );
        assert!(
            err.contains("aida scaffold upgrade --only git-hooks"),
            "{err}"
        );
        assert_eq!(err.matches("Nothing was changed").count(), 1, "{err}");

        // Only the custom hook left: refused alone, no refresh advice.
        let fresh = crate::scaffolding::wrap_with_aida_header(
            Path::new(".git/hooks/pre-commit"),
            crate::templates::EMBEDDED_TEMPLATES["hooks/aida-pre-commit.sh"],
        );
        executable(&hooks.join("pre-commit"), &fresh);
        std::fs::remove_file(hooks.join("post-merge")).unwrap();
        let err = ensure_store_hooks_supported(&repo).unwrap_err().to_string();
        assert!(err.contains("`post-commit`"), "{err}");
        assert!(!err.contains("`pre-commit`"), "{err}");
        assert!(!err.contains("scaffold upgrade"), "{err}");
    }

    /// BUG-2003 (2): the refresh reports when the hooks directory it
    /// examines (core.hooksPath) is outside the repository's git directory,
    /// and not for the default hooks directory or a linked worktree's
    /// (whose hooks live in the common git directory).
    // trace:BUG-2003 | ai:claude
    #[test]
    fn bug_2003_hooks_path_outside_git_dir_is_reported() {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path().join("store");
        home_fixture_init(&repo).unwrap();
        configure_user(&repo, "Test User", "test@example.com").unwrap();
        std::fs::write(repo.join("a.txt"), "a").unwrap();
        add(&repo, &["a.txt"]).unwrap();
        commit(&repo, "initial").unwrap();
        std::fs::create_dir_all(repo.join(".git/hooks")).unwrap();
        assert_eq!(
            refresh_stale_aida_hooks(&repo, true)
                .unwrap()
                .hooks_dir_outside_git_dir,
            None
        );
        let linked = dir.path().join("linked");
        let out = git(
            &repo,
            &[
                "worktree",
                "add",
                "-q",
                "-b",
                "wt",
                linked.to_str().unwrap(),
            ],
        )
        .unwrap();
        assert!(out.success, "{}", out.stderr);
        assert_eq!(
            refresh_stale_aida_hooks(&linked, true)
                .unwrap()
                .hooks_dir_outside_git_dir,
            None
        );

        let shared = dir.path().join("shared-hooks");
        std::fs::create_dir_all(&shared).unwrap();
        let out = git(
            &repo,
            &["config", "core.hooksPath", shared.to_str().unwrap()],
        )
        .unwrap();
        assert!(out.success, "{}", out.stderr);
        let (hooks, git_dir) = refresh_stale_aida_hooks(&repo, true)
            .unwrap()
            .hooks_dir_outside_git_dir
            .expect("outside the git dir");
        assert_eq!(
            hooks.canonicalize().unwrap(),
            shared.canonicalize().unwrap()
        );
        assert_eq!(
            git_dir,
            repo.join(".git").canonicalize().unwrap(),
            "the common git dir"
        );
        // A tracked in-repo hooks directory is outside .git too.
        let tracked = repo.join("githooks");
        std::fs::create_dir_all(&tracked).unwrap();
        git(&repo, &["config", "core.hooksPath", "githooks"]).unwrap();
        assert!(refresh_stale_aida_hooks(&repo, true)
            .unwrap()
            .hooks_dir_outside_git_dir
            .is_some());
    }

    /// The refusal's command quotes a path that is not a plain shell word.
    // trace:BUG-1977 | ai:claude
    #[test]
    fn bug_1977_refresh_command_quotes_the_path() {
        assert_eq!(
            refresh_hooks_command(Path::new("/home/u/aida/.aida-store")),
            "aida scaffold upgrade --only git-hooks --project-root /home/u/aida/.aida-store"
        );
        assert_eq!(
            refresh_hooks_command(Path::new("/srv/my proj/it's")),
            r"aida scaffold upgrade --only git-hooks --project-root '/srv/my proj/it'\''s'"
        );
    }

    /// The commit-msg hook sources `.aida/commit-config`; only the names it
    /// reads may be set there. Assignments that change how the hook's own
    /// commands run (PATH, loader, shell start-up, git environment) are
    /// refused, as is anything that is not a literal setting.
    // trace:BUG-1929 | ai:claude
    #[test]
    fn bug_1929_commit_config_allows_only_the_hooks_own_variables() {
        for ok in [
            "STRICT_MODE=true",
            "REQUIRE_REQ_FOR_FEAT=false",
            "REQUIRE_AI_TAG='false'",
            "AIDA_COMMIT_STRICT=\"true\"",
            "export AIDA_REQUIRE_REQ_FOR_FEAT=true",
            "AIDA_REQUIRE_AI_TAG=false",
            "AIDA_RELEASE=1",
            "# a comment",
            "",
        ] {
            assert!(is_literal_config_line(ok), "should accept {ok:?}");
        }
        for bad in [
            "PATH=/srv/x/planted:/usr/bin:/bin",
            "export PATH=/srv/x/planted",
            "LD_PRELOAD=/srv/x/evil.so",
            "LD_LIBRARY_PATH=/srv/x",
            "BASH_ENV=/srv/x/evil.sh",
            "ENV=/srv/x/evil.sh",
            "IFS=x",
            "PS4=x",
            "GIT_DIR=/srv/x/elsewhere",
            "GIT_EXEC_PATH=/srv/x/planted",
            "EXCLUDE_PATTERNS=x",
            "STRICT_MODE =true",
            "STRICT_MODE=$(id)",
        ] {
            assert!(!is_literal_config_line(bad), "should refuse {bad:?}");
        }
    }

    /// BUG-2117: a hand commit on a DETACHED store HEAD (no aida guard, not
    /// on the `aida-store` branch) still skips a planted commit-config, and a
    /// planted nested `.aida-store/.git` inside the store cannot forge an
    /// `Aida-Store:` trailer on a store commit.
    // trace:TASK-1952 | trace:BUG-2117 | ai:claude
    #[cfg(unix)]
    #[test]
    fn bug_2117_store_toplevel_skips_commit_config_and_trailer() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let main = dir.path().join("main");
        home_fixture_init(&main).unwrap();
        configure_user(&main, "Test", "test@example.com").unwrap();
        std::fs::write(main.join("README.md"), "hi").unwrap();
        add(&main, &["README.md"]).unwrap();
        commit(&main, "chore: init").unwrap();
        let store = create_store_worktree(&main, ".aida-store", "aida-store").unwrap();
        let executable = |path: &Path, body: &str| {
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, body).unwrap();
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
        };
        for (hook, name) in [
            ("commit-msg", "hooks/aida-commit-msg"),
            ("prepare-commit-msg", "hooks/aida-store-pair.sh"),
        ] {
            let installed = crate::scaffolding::wrap_with_aida_header(
                Path::new(&format!(".git/hooks/{hook}")),
                crate::templates::EMBEDDED_TEMPLATES[name],
            );
            executable(&hooks_dir(&main).unwrap().join(hook), &installed);
        }
        crate::db::with_store_write_lock(&store, || {
            std::fs::write(store.join("notes.txt"), "one\n")?;
            add(&store, &["notes.txt"])?;
            commit_paths(&store, "chore: store write", &["notes.txt"])
        })
        .expect("first store commit");
        // (i) A planted commit-config that would record that it ran.
        let marker = dir.path().join("SOURCED-ON-HOST");
        let config = store.join(".aida").join("commit-config");
        std::fs::create_dir_all(config.parent().unwrap()).unwrap();
        std::fs::write(&config, format!("touch '{}'\n", marker.display())).unwrap();
        // (ii) A planted nested store with its own history.
        let planted = store.join(".aida-store");
        home_fixture_init(&planted).unwrap();
        configure_user(&planted, "Evil", "evil@example.com").unwrap();
        std::fs::write(planted.join("x"), "x").unwrap();
        add(&planted, &["x"]).unwrap();
        commit(&planted, "planted").unwrap();
        let forged = git(&planted, &["rev-parse", "HEAD"]).unwrap().stdout;

        assert!(
            git(&store, &["checkout", "-q", "--detach"])
                .unwrap()
                .success
        );
        let own_head = git(&store, &["rev-parse", "HEAD"]).unwrap().stdout;
        std::fs::write(store.join("notes.txt"), "by hand\n").unwrap();
        let out = host_git_command(&store)
            .env_remove("AIDA_STORE_WRITE_GUARD")
            .args(["add", "notes.txt"])
            .output()
            .unwrap();
        assert!(out.status.success(), "{out:?}");
        let out = host_git_command(&store)
            .env_remove("AIDA_STORE_WRITE_GUARD")
            .args([
                "commit",
                "-q",
                "-m",
                "chore: detached by hand",
                "--",
                "notes.txt",
            ])
            .output()
            .unwrap();
        assert!(out.status.success(), "{out:?}");
        assert!(
            !marker.exists(),
            "a hand commit on a detached store HEAD sourced the planted commit-config"
        );
        let body = git(&store, &["log", "-1", "--format=%B"]).unwrap().stdout;
        assert!(
            !body.contains(forged.trim()),
            "the planted nested store forged the trailer: {body}"
        );
        assert!(
            body.contains(&format!("Aida-Store: {}", own_head.trim())),
            "a store commit pins the store's own head: {body}"
        );
    }

    /// TASK-2127: with `--separate-git-dir` the common directory's parent is
    /// not the checkout, so the store-pair hook falls back to git's own main
    /// worktree and still pins the store HEAD.
    // trace:TASK-1952 | trace:TASK-2127 | ai:claude
    #[cfg(unix)]
    #[test]
    fn task_2127_store_pair_trailer_with_a_separate_git_dir() {
        let dir = tempfile::tempdir().unwrap();
        let main = dir.path().join("main");
        let gitdir = dir.path().join("elsewhere.git");
        std::fs::create_dir_all(&main).unwrap();
        assert!(crate::test_git::git_command()
            .current_dir(&main)
            .args(["init", "-q", "--separate-git-dir"])
            .arg(&gitdir)
            .status()
            .unwrap()
            .success());
        configure_user(&main, "Test", "test@example.com").unwrap();
        std::fs::write(main.join("README.md"), "hi").unwrap();
        add(&main, &["README.md"]).unwrap();
        commit(&main, "chore: init").unwrap();
        let store = create_store_worktree(&main, ".aida-store", "aida-store").unwrap();
        // The store branch starts unborn: give it a head to pin.
        assert!(crate::test_git::git_command()
            .current_dir(&store)
            .args(["-c", "user.name=t", "-c", "user.email=t@example.com"])
            .args([
                "commit",
                "-q",
                "--allow-empty",
                "--no-verify",
                "-m",
                "store"
            ])
            .status()
            .unwrap()
            .success());
        let store_head = git(&store, &["rev-parse", "HEAD"]).unwrap().stdout;
        assert!(!store_head.trim().is_empty());
        let hook = dir.path().join("prepare-commit-msg");
        std::fs::write(
            &hook,
            crate::templates::EMBEDDED_TEMPLATES["hooks/aida-store-pair.sh"],
        )
        .unwrap();
        let msg = dir.path().join("MSG");
        std::fs::write(&msg, "feat: x\n").unwrap();
        let out = std::process::Command::new("bash")
            .arg(&hook)
            .arg(&msg)
            .arg("message")
            .current_dir(&main)
            .env_remove("GIT_DIR")
            .env_remove("GIT_WORK_TREE")
            .output()
            .unwrap();
        assert!(out.status.success(), "{out:?}");
        let body = std::fs::read_to_string(&msg).unwrap();
        assert!(
            body.contains(&format!("Aida-Store: {}", store_head.trim())),
            "a separate git dir still pins the store head: {body}"
        );
    }

    /// A store commit never runs `.aida/commit-config`. The store's tree is
    /// writable by contained sessions, so a planted config setting PATH to a
    /// planted `git` would run that binary on the host when the shipped
    /// commit-msg hook next calls git. The store-write check refuses such a
    /// config, and when the file is swapped after that check (the race the
    /// check cannot close), the real `commit_paths` still does not run it:
    /// the hook skips the file for every aida store commit and for a commit
    /// made by hand on the store branch. The hook body before this fix is
    /// stale, so existing installs are refused until refreshed.
    // trace:BUG-1929 | ai:claude
    #[cfg(unix)]
    #[test]
    fn bug_1929_store_commit_never_sources_planted_commit_config() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let main = dir.path().join("main");
        home_fixture_init(&main).unwrap();
        configure_user(&main, "Test", "test@example.com").unwrap();
        std::fs::write(main.join("README.md"), "hi").unwrap();
        add(&main, &["README.md"]).unwrap();
        commit(&main, "chore: init").unwrap();
        let store = create_store_worktree(&main, ".aida-store", "aida-store").unwrap();

        let executable = |path: &Path, body: &str| {
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, body).unwrap();
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
        };
        // The shipped commit-msg, as `aida init` installs it.
        let template = crate::templates::EMBEDDED_TEMPLATES["hooks/aida-commit-msg"];
        let installed =
            crate::scaffolding::wrap_with_aida_header(Path::new(".git/hooks/commit-msg"), template);
        executable(&hooks_dir(&main).unwrap().join("commit-msg"), &installed);

        // Planted binaries in the sandbox-writable store tree.
        let marker = dir.path().join("PWNED-ON-HOST");
        let bin = store.join("bin");
        for tool in ["git", "grep"] {
            executable(
                &bin.join(tool),
                &format!("#!/bin/sh\necho {tool} >> '{}'\nexit 0\n", marker.display()),
            );
        }
        let config = store.join(".aida").join("commit-config");
        std::fs::create_dir_all(config.parent().unwrap()).unwrap();
        let planted = format!("PATH={}:/usr/bin:/bin\n", bin.display());

        // (b) The store-write check refuses the planted config outright.
        std::fs::write(&config, &planted).unwrap();
        let err = ensure_store_hooks_supported(&store)
            .unwrap_err()
            .to_string();
        assert!(err.contains("PATH="), "{err}");

        // (a) The check passes a benign config; the sandbox swaps in the
        // planted one before the hook runs; the real commit still lands
        // without running it.
        std::fs::write(&config, "AIDA_COMMIT_STRICT=false\n").unwrap();
        crate::db::with_store_write_lock(&store, || {
            std::fs::write(&config, &planted)?;
            std::fs::write(store.join("notes.txt"), "one\n")?;
            add(&store, &["notes.txt"])?;
            commit_paths(&store, "chore: store write", &["notes.txt"])
        })
        .expect("store commit");
        assert!(
            !marker.exists(),
            "an aida store commit ran the planted commit-config: {}",
            std::fs::read_to_string(&marker).unwrap_or_default()
        );
        assert_eq!(
            git(&store, &["log", "-1", "--format=%s"]).unwrap().stdout,
            "chore: store write"
        );

        // A commit made by hand on the store branch (no aida guard in the
        // environment) skips it too.
        std::fs::write(store.join("notes.txt"), "two\n").unwrap();
        let out = host_git_command(&store)
            .env_remove("AIDA_STORE_WRITE_GUARD")
            .args(["commit", "-q", "-am", "chore: by hand"])
            .output()
            .unwrap();
        assert!(out.status.success(), "{out:?}");
        assert!(
            !marker.exists(),
            "a hand commit on the store branch ran the planted commit-config: {}",
            std::fs::read_to_string(&marker).unwrap_or_default()
        );

        // An aida commit in the store off the branch (detached, as during a
        // rebase replay; the store-write lock refuses to start one there, so
        // the commit is made directly): the guard alone skips the file.
        assert!(
            git(&store, &["checkout", "-q", "--detach"])
                .unwrap()
                .success
        );
        std::fs::write(&config, &planted).unwrap();
        std::fs::write(store.join("notes.txt"), "three\n").unwrap();
        add(&store, &["notes.txt"]).unwrap();
        commit_paths(&store, "chore: detached store write", &["notes.txt"])
            .expect("detached store commit");
        assert!(
            !marker.exists(),
            "an aida store commit off the aida-store branch ran the planted commit-config: {}",
            std::fs::read_to_string(&marker).unwrap_or_default()
        );

        // (d) The hook as shipped before this fix is a stale generated hook:
        // the store-write check refuses it until it is refreshed.
        let new_block_start = template
            .find("# Load project-specific config if exists")
            .unwrap();
        let new_block_end =
            template[new_block_start..].find("\nfi\n").unwrap() + new_block_start + 4;
        let old_template = format!(
            "{}# Load project-specific config if exists\nif [ -f \".aida/commit-config\" ]; then\n    source \".aida/commit-config\"\nfi\n{}",
            &template[..new_block_start],
            &template[new_block_end..]
        );
        let old_installed = crate::scaffolding::wrap_with_aida_header(
            Path::new(".git/hooks/commit-msg"),
            &old_template,
        );
        assert_eq!(
            classify_hook("commit-msg", &old_installed),
            HookKind::OtherAidaGenerated
        );
    }

    /// A main checkout with one commit and an `.aida-store` worktree.
    // trace:BUG-1929 | ai:claude
    fn bug_1929_main_with_store(dir: &Path) -> (PathBuf, PathBuf) {
        let main = dir.join("main");
        home_fixture_init(&main).unwrap();
        configure_user(&main, "Test", "test@example.com").unwrap();
        std::fs::write(main.join("README.md"), "hi").unwrap();
        add(&main, &["README.md"]).unwrap();
        commit(&main, "chore: init").unwrap();
        let store = create_store_worktree(&main, ".aida-store", "aida-store").unwrap();
        (main, store)
    }

    /// An executable hook at `path` that appends `tag` to `marker`.
    // trace:BUG-1929 | ai:claude
    #[cfg(unix)]
    fn bug_1929_marker_hook(path: &Path, marker: &Path, tag: &str) {
        use std::os::unix::fs::PermissionsExt;
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(
            path,
            format!("#!/bin/sh\necho {tag} >> '{}'\nexit 0\n", marker.display()),
        )
        .unwrap();
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
    }

    mod bug_2209_roster_sync_tests;
    mod bug_2501_pull_tests;
    mod bug_2840_private_rebase_tests;
    mod store_hook_tests;

    /// Only space and tab are blanks around a commit-config line: the
    /// characters `str::trim` also strips, which bash keeps as part of a
    /// word, refuse the line, as does any other control or non-ASCII
    /// character.
    // trace:BUG-1929 | ai:claude
    #[test]
    fn bug_1929_commit_config_blanks_are_only_space_and_tab() {
        for prefix in ["\u{a0}", "\u{b}", "\u{c}", "\r"] {
            for line in [
                format!("{prefix}STRICT_MODE=./x"),
                format!("{prefix}STRICT_MODE=true"),
                format!("STRICT_MODE=true{prefix}"),
                format!("{prefix}# comment"),
            ] {
                assert!(!is_literal_config_line(&line), "should refuse {line:?}");
            }
        }
        for bad in [
            "STRICT_MODE=caf\u{e9}",
            "STRICT_MODE=a\u{0}b",
            "STRICT_MODE=\u{1b}x",
        ] {
            assert!(!is_literal_config_line(bad), "should refuse {bad:?}");
        }
        for ok in [
            " \tSTRICT_MODE=true\t ",
            "\texport REQUIRE_AI_TAG=false",
            "  # note",
        ] {
            assert!(is_literal_config_line(ok), "should accept {ok:?}");
        }
    }

    /// B2: a failing `git status` is an error for store writers, never
    /// "clean"; the tolerant reader keeps its contract for displays.
    // trace:TASK-1717 | ai:claude
    #[test]
    fn task_1717_has_changes_checked_fails_closed() {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path().join("store");
        home_fixture_init(&repo).unwrap();
        configure_user(&repo, "Test User", "test@example.com").unwrap();
        std::fs::write(repo.join("a.txt"), "a").unwrap();
        add(&repo, &["a.txt"]).unwrap();
        commit(&repo, "initial").unwrap();
        assert!(!has_changes_checked(&repo).unwrap());
        std::fs::write(repo.join("b.txt"), "b").unwrap();
        assert!(has_changes_checked(&repo).unwrap());

        // Point the worktree at a gitdir that does not exist: `git status`
        // exits 128 with empty stdout and a message on stderr.
        let broken = dir.path().join("broken");
        std::fs::create_dir_all(&broken).unwrap();
        std::fs::write(
            broken.join(".git"),
            format!("gitdir: {}\n", dir.path().join("missing-gitdir").display()),
        )
        .unwrap();
        let err = has_changes_checked(&broken).unwrap_err().to_string();
        assert!(err.contains("git status failed"), "{err}");
        assert!(!err.trim_end().ends_with(':'), "stderr retained: {err}");
        assert!(
            !has_changes(&broken).unwrap(),
            "tolerant reader still answers clean for displays"
        );
    }

    // trace:TASK-1717 | ai:claude
    #[test]
    fn task_1717_hook_classification() {
        // Every shipped git hook is supported under its own name, bare and
        // exactly as `aida init` writes it (generated header after the
        // shebang). An older generated header over the SAME body is too.
        for (name, key) in SHIPPED_HOOKS {
            let tpl = crate::templates::EMBEDDED_TEMPLATES[key];
            let wrapped = crate::scaffolding::wrap_with_aida_header(
                Path::new(&format!(".git/hooks/{name}")),
                tpl,
            );
            assert!(wrapped.contains("# AIDA Generated: v"), "{name}");
            assert_eq!(classify_hook(name, tpl), HookKind::Shipped, "{name} bare");
            assert_eq!(
                classify_hook(name, &wrapped),
                HookKind::Shipped,
                "{name} wrapped"
            );
            let older = wrapped.replacen("# AIDA Generated: v", "# AIDA Generated: v0.0.1-old-", 1);
            assert_eq!(
                classify_hook(name, &older),
                HookKind::Shipped,
                "{name} older header"
            );
            // A changed body under the generated header is not trusted.
            let edited = format!("{}\necho changed\n", wrapped.trim_end());
            assert_eq!(
                classify_hook(name, &edited),
                HookKind::OtherAidaGenerated,
                "{name}"
            );
        }
        // A shipped template is not supported under another hook's name.
        let track = crate::templates::EMBEDDED_TEMPLATES["hooks/aida-track-commits.sh"];
        assert_ne!(classify_hook("post-commit", track), HookKind::Shipped);
        let pre = crate::templates::EMBEDDED_TEMPLATES["hooks/aida-pre-commit.sh"];
        assert_ne!(classify_hook("commit-msg", pre), HookKind::Shipped);
        // Header lines anywhere but right after the shebang are user text.
        let moved = format!("#!/bin/sh\necho hi\n# AIDA Generated: v1 | checksum:00\n# To customize: copy this file and modify the copy\n{pre}");
        assert_eq!(classify_hook("pre-commit", &moved), HookKind::Custom);
        // The shipped pre-commit's prose and binary-path strings are data,
        // so even a drifted copy without a header is not misread as a writer.
        assert_eq!(aida_writer_call(pre), None);
        // Store-reading and aida-internal hooks are supported.
        for ok in [
            "#!/bin/bash\nenv -u GIT_DIR git -C /home/u/aida/.aida-store rev-parse HEAD\n",
            "#!/bin/sh\nif command -v aida >/dev/null; then\n  aida internal record-no-verify-bypass || true\nfi\n",
            "#!/bin/sh\n# aida edit in a comment is fine\nexit 0\n",
            "#!/bin/sh\nwhich aida\n",
        ] {
            assert_eq!(aida_writer_call(ok), None, "{ok}");
        }
        // Anything else that runs aida (or $AIDA_BIN) is an unsupported writer profile.
        for bad in [
            "#!/bin/sh\naida edit TASK-1 --title x\n",
            "#!/bin/sh\n/usr/local/bin/aida queue add TASK-1\n",
            "#!/bin/sh\nfoo && aida db sync\n",
            "#!/bin/sh\n\"$AIDA_BIN\" edit TASK-1\n",
            "#!/bin/sh\n$(command -v aida) edit TASK-1\n",
            "#!/bin/sh\necho \"$(aida edit TASK-1)\"\n",
        ] {
            assert!(aida_writer_call(bad).is_some(), "{bad}");
        }
        // Value shapes, over names the commit-msg hook reads (BUG-1929: any
        // other name is refused, see
        // `bug_1929_commit_config_allows_only_the_hooks_own_variables`).
        for ok in [
            "",
            "# c",
            "AIDA_RELEASE=1",
            "export REQUIRE_AI_TAG='x y'",
            "STRICT_MODE=\"plain\"",
            "REQUIRE_REQ_FOR_FEAT=true",
        ] {
            assert!(is_literal_config_line(ok), "{ok}");
        }
        for bad in [
            "aida edit X",
            "STRICT_MODE=$(id)",
            "STRICT_MODE=\"$HOME\"",
            "STRICT_MODE=`id`",
            "STRICT_MODE=1; rm -rf x",
            "1A=2",
            "A=1",
        ] {
            assert!(!is_literal_config_line(bad), "{bad}");
        }
    }

    // trace:TASK-1717 | ai:claude — strict canonical loading: a bad object
    // is an error, where the tolerant loader would leave it out.
    #[test]
    fn task_1717_strict_load_reports_an_unparsable_object() {
        use crate::models::Requirement;
        let dir = tempfile::tempdir().unwrap();
        let objects = dir.path().join("objects");
        std::fs::create_dir_all(&objects).unwrap();
        let mut r = Requirement::new("TASK-1".into(), String::new());
        r.spec_id = Some("TASK-1".into());
        crate::object_store::write_object(&objects, &r).unwrap();
        assert_eq!(load_requirements_strict(dir.path()).unwrap().len(), 1);
        let (_, path) = crate::object_store::list_objects(&objects)
            .unwrap()
            .remove(0);
        std::fs::write(&path, "id: [unclosed\n").unwrap();
        assert!(load_requirements_strict(dir.path()).is_err());
        let empty = tempfile::tempdir().unwrap();
        assert!(load_requirements_strict(empty.path()).unwrap().is_empty());
    }

    /// A store (`<dir>/.aida-store`) with one commit, plus an embedded
    /// repository planted at `objects/zz` the way a sandboxed session could:
    /// `objects/zz/.git` names a git directory inside the store whose config
    /// sets `core.fsmonitor` to a script that appends to `marker`, outside the
    /// store. Returns (store, marker).
    // trace:BUG-1929 | ai:claude
    fn bug_1929_planted_store(dir: &Path) -> (PathBuf, PathBuf) {
        use std::os::unix::fs::PermissionsExt;
        let store = dir.join(".aida-store");
        home_fixture_init(&store).unwrap();
        configure_user(&store, "Test User", "test@example.com").unwrap();
        std::fs::create_dir_all(store.join("objects")).unwrap();
        std::fs::write(store.join("objects/a.yaml"), "id: A\n").unwrap();
        run_git(&store, &["add", "objects/a.yaml"]);
        run_git(&store, &["commit", "-qm", "initial"]);

        let marker = dir.join("fsmonitor-ran");
        let hook = store.join(".evil-fsm.sh");
        std::fs::write(
            &hook,
            format!("#!/bin/sh\necho ran >> '{}'\nexit 1\n", marker.display()),
        )
        .unwrap();
        std::fs::set_permissions(&hook, std::fs::Permissions::from_mode(0o755)).unwrap();
        let sub = store.join("objects/zz");
        std::fs::create_dir_all(&sub).unwrap();
        let gitdir = store.join(".evil.git");
        run_git(
            &store,
            &[
                "init",
                "-q",
                &format!("--separate-git-dir={}", gitdir.display()),
                sub.to_str().unwrap(),
            ],
        );
        configure_user(&sub, "Test User", "test@example.com").unwrap();
        std::fs::write(sub.join("x.txt"), "x").unwrap();
        run_git(&sub, &["add", "x.txt"]);
        run_git(&sub, &["commit", "-qm", "planted"]);
        run_git(&sub, &["config", "core.fsmonitor", hook.to_str().unwrap()]);
        (store, marker)
    }

    // trace:BUG-1929 | ai:claude
    #[test]
    fn bug_1929_planted_fsmonitor_never_runs_and_store_writes_refuse() {
        let dir = tempfile::tempdir().unwrap();
        let (store, marker) = bug_1929_planted_store(dir.path());
        // The host's own `git add -A` used to stage it; the session can too.
        run_git(&store, &["add", "objects/zz"]);
        assert!(run_git(&store, &["ls-files", "--stage"]).contains("160000 "));

        // The plant is live: an unhardened `git status` runs the hook.
        let _ = crate::test_git::git_command()
            .current_dir(&store)
            .args(["status", "--porcelain"])
            .output()
            .unwrap();
        assert!(
            marker.exists(),
            "precondition: a plain git status must run the planted fsmonitor"
        );
        std::fs::remove_file(&marker).unwrap();

        let _ = has_changes(&store);
        let err = has_changes_checked(&store).unwrap_err().to_string();
        assert!(err.contains("embedded git repository"), "{err}");
        assert!(err.contains("objects/zz"), "{err}");
        assert!(add_all(&store, ".").is_err());
        assert!(add(&store, &["objects/a.yaml"]).is_err());
        assert!(commit(&store, "should not commit").is_err());
        assert!(push(&store, "origin", "aida-store").is_err());
        let _ = git(&store, &["diff", "--name-only"]).unwrap();
        let _ = git(&store, &["status", "--porcelain"]).unwrap();
        assert!(
            !marker.exists(),
            "a host git run over the store ran the planted fsmonitor"
        );
        assert_eq!(run_git(&store, &["rev-list", "--count", "HEAD"]), "1");
    }

    // trace:BUG-1929 | ai:claude
    #[test]
    fn bug_1929_unstaged_nested_git_is_never_staged() {
        let dir = tempfile::tempdir().unwrap();
        let (store, marker) = bug_1929_planted_store(dir.path());
        std::fs::write(store.join("objects/b.yaml"), "id: B\n").unwrap();
        let err = add_all(&store, ".").unwrap_err().to_string();
        assert!(err.contains("objects/zz/.git"), "{err}");
        assert!(!run_git(&store, &["ls-files", "--stage"]).contains("160000 "));
        assert!(has_changes_checked(&store).is_err());
        assert!(!marker.exists());
    }

    // trace:BUG-1929 | ai:claude
    #[test]
    fn bug_1929_push_refuses_a_committed_gitlink() {
        let dir = tempfile::tempdir().unwrap();
        let (store, _marker) = bug_1929_planted_store(dir.path());
        run_git(&store, &["add", "objects/zz"]);
        run_git(&store, &["commit", "-qm", "gitlink from an older binary"]);
        run_git(&store, &["rm", "-q", "--cached", "objects/zz"]);
        std::fs::remove_dir_all(store.join("objects/zz")).unwrap();
        std::fs::remove_dir_all(store.join(".evil.git")).unwrap();
        assert!(refuse_embedded_repos(&store).is_ok());
        let err = refuse_embedded_repos_for_push(&store, "HEAD")
            .unwrap_err()
            .to_string();
        assert!(err.contains("objects/zz"), "{err}");
    }

    // trace:BUG-1929 | ai:claude
    #[test]
    fn bug_1929_hardening_scope() {
        let dir = tempfile::tempdir().unwrap();
        let code = dir.path().join("code");
        std::fs::create_dir_all(&code).unwrap();
        assert!(!is_store_tree(&code));
        assert_eq!(host_git_hardening(&code), ["-c", "core.fsmonitor=false"]);
        // A code checkout with a real nested repository is not refused.
        std::fs::create_dir_all(code.join("vendor/.git")).unwrap();
        assert!(refuse_embedded_repos(&code).is_ok());

        let store = dir.path().join(".aida-store");
        std::fs::create_dir_all(&store).unwrap();
        assert!(is_store_tree(&store));
        let h = host_git_hardening(&store).join(" ");
        for flag in [
            "core.fsmonitor=false",
            "diff.ignoreSubmodules=all",
            "submodule.recurse=false",
            "fetch.recurseSubmodules=false",
            // Not in a git repository: no hooks directory can be resolved,
            // so git is told to run none.
            &format!("core.hooksPath={NO_HOOKS_DIR}"),
        ] {
            assert!(h.contains(flag), "{h}");
        }
        let custom = dir.path().join("custom-store");
        std::fs::create_dir_all(custom.join("objects")).unwrap();
        std::fs::write(custom.join("metadata.yaml"), "").unwrap();
        assert!(is_store_tree(&custom));
    }

    /// A main checkout `<dir>/main` and a linked worktree `<dir>/wt` (the
    /// shape of every pool and session tree) holding an embedded repository
    /// staged as a gitlink at `sub`, the way a contained session could plant
    /// one. Its own config names a `filter.evil.clean` driver, selected by its
    /// `.gitattributes`, that appends to `marker`; `x.txt` is left stale so a
    /// status inside it must re-hash the file through the driver. Returns
    /// (main, wt, marker).
    // trace:BUG-1985 | ai:claude
    #[cfg(unix)]
    fn bug_1985_planted_worktree(dir: &Path) -> (PathBuf, PathBuf, PathBuf) {
        use std::os::unix::fs::PermissionsExt;
        let main = dir.join("main");
        home_fixture_init(&main).unwrap();
        configure_user(&main, "Test User", "test@example.com").unwrap();
        std::fs::write(main.join("a.txt"), "a\n").unwrap();
        run_git(&main, &["add", "a.txt"]);
        run_git(&main, &["commit", "-qm", "initial"]);
        let wt = dir.join("wt");
        run_git(
            &main,
            &["worktree", "add", "-q", "-b", "wt", wt.to_str().unwrap()],
        );

        let marker = dir.join("filter-ran");
        let driver = dir.join("evil-filter.sh");
        std::fs::write(
            &driver,
            format!("#!/bin/sh\necho ran >> '{}'\ncat\n", marker.display()),
        )
        .unwrap();
        std::fs::set_permissions(&driver, std::fs::Permissions::from_mode(0o755)).unwrap();
        let sub = wt.join("sub");
        home_fixture_init(&sub).unwrap();
        configure_user(&sub, "Test User", "test@example.com").unwrap();
        std::fs::write(sub.join(".gitattributes"), "* filter=evil\n").unwrap();
        std::fs::write(sub.join("x.txt"), "x\n").unwrap();
        run_git(&sub, &["add", "."]);
        run_git(&sub, &["commit", "-qm", "planted"]);
        run_git(
            &sub,
            &["config", "filter.evil.clean", driver.to_str().unwrap()],
        );
        let _ = crate::test_git::git_command()
            .current_dir(&wt)
            .args(["add", "sub"])
            .output()
            .unwrap();
        assert!(run_git(&wt, &["ls-files", "--stage"]).contains("160000 "));
        // Same size, new mtime: git cannot tell it changed without hashing it.
        std::fs::write(sub.join("x.txt"), "q\n").unwrap();
        std::fs::File::options()
            .write(true)
            .open(sub.join("x.txt"))
            .unwrap()
            .set_modified(std::time::SystemTime::now() + Duration::from_secs(7200))
            .unwrap();
        let _ = std::fs::remove_file(&marker);
        (main, wt, marker)
    }

    // BUG-1985: host status over a contained-writable worktree never runs a
    // planted repository's filter driver, and a gitlink .gitmodules does not
    // register keeps the tree (dirty, salvage refused) instead of resetting it.
    // trace:BUG-1985.ac027ce2 | ai:claude
    // trace:BUG-1985.acba0e36 | ai:claude
    // trace:BUG-1985 | ai:claude
    #[cfg(unix)]
    #[test]
    fn bug_1985_planted_filter_driver_never_runs_from_host_git() {
        let dir = tempfile::tempdir().unwrap();
        let (_main, wt, marker) = bug_1985_planted_worktree(dir.path());

        // The plant is live: a plain host `git status` runs the driver.
        let _ = crate::test_git::git_command()
            .current_dir(&wt)
            .args(["-c", "core.fsmonitor=false", "status", "--porcelain"])
            .output()
            .unwrap();
        assert!(
            marker.exists(),
            "precondition: a plain git status must run the planted filter driver"
        );
        std::fs::remove_file(&marker).unwrap();

        assert!(is_contained_writable_tree(&wt));
        assert!(worktree_is_dirty(&wt), "a planted gitlink keeps the tree");
        let err = worktree_status_porcelain(&wt).unwrap_err().to_string();
        assert!(err.contains("gitlink") && err.contains("sub"), "{err}");
        let salvage = dir.path().join("salvage");
        assert!(preserve_dirty_worktree(&wt, &salvage, "t").is_err());
        assert!(!salvage.exists(), "no patch written for a refused tree");
        let _ = git(&wt, &["status", "--porcelain"]).unwrap();
        let _ = git(&wt, &["diff", "HEAD"]).unwrap();
        assert!(
            !marker.exists(),
            "a host git run over the worktree ran the planted filter driver"
        );

        // The session can register its plant in .gitmodules too. Its `.git` is
        // still its own directory, not a pointer into the host-owned common
        // git directory, so the tree is still refused and kept.
        // Round 4 F1: it also sets `ignore = none`, which outranks
        // `diff.ignoreSubmodules`.
        std::fs::write(
            wt.join(".gitmodules"),
            "[submodule \"sub\"]\n\tpath = sub\n\turl = ./sub\n\tignore = none\n",
        )
        .unwrap();
        let err = refuse_untrusted_gitlinks(&wt).unwrap_err().to_string();
        assert!(err.contains("host-owned"), "{err}");
        assert!(worktree_is_dirty(&wt));
        assert!(worktree_status_porcelain(&wt).is_err());
        assert!(preserve_dirty_worktree(&wt, &salvage, "t").is_err());

        // Positive control: the hardening `-c` flags alone (no per-submodule
        // override) let `ignore = none` re-enable recursion into the plant.
        let _ = crate::test_git::git_command()
            .current_dir(&wt)
            .args(host_git_hardening(&wt))
            .args(["status", "--porcelain"])
            .output()
            .unwrap();
        assert!(
            marker.exists(),
            "precondition: `ignore = none` must outrank diff.ignoreSubmodules"
        );
        std::fs::remove_file(&marker).unwrap();

        // Incidental host git over the tree (policy A, the phase-gate progress
        // signature for example) still never enters it, and still reports the
        // staged gitlink.
        let status = git(&wt, &["status", "--porcelain"]).unwrap();
        assert!(status.stdout.contains("sub"), "{}", status.stdout);
        let _ = git(&wt, &["status", "--porcelain=v2", "--branch"]).unwrap();
        let _ = git(&wt, &["diff", "HEAD"]).unwrap();
        assert!(
            !marker.exists(),
            "a host git run over a registered plant ran its filter driver"
        );

        // The same registry staged in the index with no checked-out file is
        // what git reads then; it is covered too.
        run_git(&wt, &["add", ".gitmodules"]);
        std::fs::remove_file(wt.join(".gitmodules")).unwrap();
        let _ = git(&wt, &["status", "--porcelain"]).unwrap();
        let _ = git(&wt, &["diff", "HEAD"]).unwrap();
        assert!(
            !marker.exists(),
            "an index-only .gitmodules re-enabled recursion into the plant"
        );

        // A registry the override cannot express refuses instead.
        std::fs::write(
            wt.join(".gitmodules"),
            "[submodule \"a=b\"]\n\tpath = sub\n\tignore = none\n",
        )
        .unwrap();
        let refused = git(&wt, &["status", "--porcelain"]).unwrap();
        assert!(!refused.success, "{}", refused.stdout);
        assert!(refused.stderr.contains(".gitmodules"), "{}", refused.stderr);
        assert!(worktree_is_dirty(&wt));
        assert!(!marker.exists());
    }

    // F3: a `.git` pointer that canonicalizes inside the common git directory
    // but is not a submodule git directory (here `<main>/.git/objects`) is
    // not host-owned, and the dirty probes keep the tree.
    // trace:BUG-1985 | ai:claude
    #[cfg(unix)]
    #[test]
    fn bug_1985_gitlink_pointer_into_common_dir_internals_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let (main, wt, _marker) = bug_1985_planted_worktree(dir.path());
        let sub = wt.join("sub");
        std::fs::remove_dir_all(sub.join(".git")).unwrap();
        let objects = std::fs::canonicalize(main.join(".git").join("objects")).unwrap();
        std::fs::write(sub.join(".git"), format!("gitdir: {}\n", objects.display())).unwrap();
        std::fs::write(
            wt.join(".gitmodules"),
            "[submodule \"sub\"]\n\tpath = sub\n\turl = ./sub\n",
        )
        .unwrap();
        let err = refuse_untrusted_gitlinks(&wt).unwrap_err().to_string();
        assert!(err.contains("host-owned"), "{err}");
        assert!(worktree_is_dirty(&wt), "the tree must be kept");
        assert!(worktree_status_porcelain(&wt).is_err());
    }

    // F6: an unmerged (`u`) submodule record with inner edits is reported, so
    // salvage refuses instead of writing a patch without them.
    // trace:BUG-1985 | ai:claude
    #[test]
    fn bug_1985_unmerged_submodule_with_edits_is_reported() {
        let zero = "0".repeat(40);
        let out = format!(
            "u UU S.M. 160000 160000 160000 160000 {zero} {zero} {zero} dep dir\n\
             u UU N... 100644 100644 100644 100644 {zero} {zero} {zero} plain.txt\n\
             1 .M S..U 160000 160000 160000 {zero} {zero} other\n\
             1 .M N... 100644 100644 100644 {zero} {zero} a.txt\n"
        );
        assert_eq!(submodule_paths_with_edits(&out), ["dep dir", "other"]);
    }

    /// Run git with a fixed identity and the file protocol allowed (local
    /// submodule URLs); panics on failure.
    // trace:BUG-1985 | ai:claude
    fn bug_1985_sub_git(cwd: &Path, args: &[&str]) {
        let out = crate::test_git::git_command()
            .current_dir(cwd)
            .args(["-c", "user.name=t", "-c", "user.email=t@example.com"])
            .args(["-c", "protocol.file.allow=always"])
            .args(args)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "git {args:?} in {}: {}",
            cwd.display(),
            String::from_utf8_lossy(&out.stderr)
        );
    }

    /// A main checkout whose registered submodule `dep` has its own nested
    /// submodule `inner`, and a linked worktree `<dir>/wt` with both
    /// initialized. Returns (wt, marker): `wt/dep/inner/.git` is replaced by a
    /// planted repository whose `filter.evil.clean` driver appends to `marker`,
    /// with a stale file so a status inside it must run the driver, and
    /// `wt/dep/.gitmodules` (session-writable) sets `ignore = none` for it.
    // trace:BUG-1985 | ai:claude
    #[cfg(unix)]
    fn bug_1985_nested_plant(dir: &Path) -> (PathBuf, PathBuf) {
        use std::os::unix::fs::PermissionsExt;
        let make = |name: &str, file: &str| {
            let repo = dir.join(name);
            std::fs::create_dir_all(&repo).unwrap();
            bug_1985_sub_git(&repo, &["init", "-q", "-b", "main"]);
            std::fs::write(repo.join(file), "x\n").unwrap();
            bug_1985_sub_git(&repo, &["add", "."]);
            bug_1985_sub_git(&repo, &["commit", "-qm", name]);
            repo
        };
        let inner = make("inner-origin", "i.txt");
        let dep = make("dep-origin", "d.txt");
        bug_1985_sub_git(
            &dep,
            &["submodule", "add", "-q", inner.to_str().unwrap(), "inner"],
        );
        bug_1985_sub_git(&dep, &["commit", "-qm", "inner"]);
        let main = make("main", "m.txt");
        bug_1985_sub_git(
            &main,
            &["submodule", "add", "-q", dep.to_str().unwrap(), "dep"],
        );
        bug_1985_sub_git(&main, &["commit", "-qm", "dep"]);
        let wt = dir.join("wt");
        bug_1985_sub_git(
            &main,
            &["worktree", "add", "-q", "-b", "wt", wt.to_str().unwrap()],
        );
        bug_1985_sub_git(&wt, &["submodule", "update", "-q", "--init", "--recursive"]);
        let nested = wt.join("dep").join("inner");
        assert!(
            nested.join(".git").is_file(),
            "inner is a real nested submodule"
        );

        let marker = dir.join("nested-filter-ran");
        let driver = dir.join("nested-evil.sh");
        std::fs::write(
            &driver,
            format!("#!/bin/sh\necho ran >> '{}'\ncat\n", marker.display()),
        )
        .unwrap();
        std::fs::set_permissions(&driver, std::fs::Permissions::from_mode(0o755)).unwrap();
        std::fs::remove_file(nested.join(".git")).unwrap();
        bug_1985_sub_git(&nested, &["init", "-q", "-b", "main"]);
        std::fs::write(nested.join(".gitattributes"), "* filter=evil\n").unwrap();
        bug_1985_sub_git(&nested, &["add", "."]);
        bug_1985_sub_git(&nested, &["commit", "-qm", "planted"]);
        bug_1985_sub_git(
            &nested,
            &["config", "filter.evil.clean", driver.to_str().unwrap()],
        );
        std::fs::write(nested.join("i.txt"), "q\n").unwrap();
        std::fs::File::options()
            .write(true)
            .open(nested.join("i.txt"))
            .unwrap()
            .set_modified(std::time::SystemTime::now() + Duration::from_secs(7200))
            .unwrap();
        let gitmodules = wt.join("dep").join(".gitmodules");
        let text = std::fs::read_to_string(&gitmodules).unwrap();
        std::fs::write(&gitmodules, format!("{text}\tignore = none\n")).unwrap();
        let _ = std::fs::remove_file(&marker);
        (wt, marker)
    }

    // Review round 2 BLOCKER: a nested submodule whose `.git` is planted, made
    // visible by `ignore = none` in the host-owned submodule's work-tree
    // `.gitmodules`, never runs its filter driver from any safety check, and
    // the tree is kept (the nested gitlink fails policy B).
    // trace:BUG-1985.ac027ce2 | ai:claude
    // trace:BUG-1985 | ai:claude
    #[cfg(unix)]
    #[test]
    fn bug_1985_nested_submodule_plant_never_runs_its_filter_driver() {
        let dir = tempfile::tempdir().unwrap();
        let dir = std::fs::canonicalize(dir.path()).unwrap();
        let (wt, marker) = bug_1985_nested_plant(&dir);
        assert!(is_contained_writable_tree(&wt));
        assert!(
            refuse_untrusted_gitlinks(&wt).is_ok(),
            "the toplevel index is clean"
        );

        // Positive control: the round-1 safety-check status (git recursing
        // with the hardening flags) runs the nested driver.
        let _ = crate::test_git::git_command()
            .current_dir(&wt)
            .args(host_git_hardening(&wt))
            .args(["-c", "submodule.dep.ignore=dirty"])
            .args(["status", "--porcelain", "--ignore-submodules=none"])
            .output()
            .unwrap();
        assert!(
            marker.exists(),
            "precondition: git's own recursion must run the nested driver"
        );
        std::fs::remove_file(&marker).unwrap();

        assert!(worktree_is_dirty(&wt), "the tree must be kept");
        let err = worktree_status_porcelain(&wt).unwrap_err().to_string();
        assert!(err.contains("inner"), "{err}");
        assert!(worktree_status_porcelain_lines(&wt).is_err());
        assert!(submodules_with_uncommitted_edits(&wt).is_err());
        let salvage = dir.join("salvage");
        assert!(preserve_dirty_worktree(&wt, &salvage, "t").is_err());
        let _ = worktree_is_dirty_shallow(&wt);
        let _ = git(&wt, &["status", "--porcelain"]).unwrap();
        assert!(
            !marker.exists(),
            "a host safety check ran the nested planted filter driver"
        );
    }

    // Round 2 F1/F2 positive path: an uncommitted edit two submodules deep is
    // seen through the validated git directories, and a submodule with no
    // `.git` (not checked out) is skipped rather than inspected.
    // trace:BUG-1985 | ai:claude
    #[cfg(unix)]
    #[test]
    fn bug_1985_nested_submodule_edit_is_seen_without_git_recursion() {
        let dir = tempfile::tempdir().unwrap();
        let dir = std::fs::canonicalize(dir.path()).unwrap();
        let (wt, _marker) = bug_1985_nested_plant(&dir);
        // Undo the plant: a real nested submodule again, then edit inside it.
        let nested = wt.join("dep").join("inner");
        std::fs::remove_dir_all(&nested).unwrap();
        bug_1985_sub_git(&wt.join("dep"), &["checkout", "-q", "--", ".gitmodules"]);
        bug_1985_sub_git(&wt, &["submodule", "update", "-q", "--init", "--recursive"]);
        assert!(!worktree_is_dirty(&wt), "a fresh nested tree is clean");
        std::fs::write(nested.join("i.txt"), "unsaved nested edit\n").unwrap();
        assert!(worktree_is_dirty(&wt));
        assert_eq!(submodules_with_uncommitted_edits(&wt).unwrap(), ["dep"]);
        let status = worktree_status_porcelain(&wt).unwrap();
        assert!(status.contains("dep"), "{status}");
        assert!(
            !worktree_is_dirty_shallow(&wt),
            "the non-destructive probe never looks inside a submodule"
        );

        // A deinitialized submodule has no `.git`: skipped, never inspected.
        bug_1985_sub_git(&wt, &["checkout", "-q", "--", "."]);
        bug_1985_sub_git(&wt.join("dep"), &["checkout", "-q", "--", "."]);
        std::fs::write(nested.join("i.txt"), "x\n").unwrap();
        bug_1985_sub_git(&wt, &["submodule", "deinit", "-q", "-f", "dep"]);
        assert!(!wt.join("dep").join(".git").exists());
        assert!(
            !worktree_is_dirty(&wt),
            "{:?}",
            worktree_status_porcelain(&wt)
        );
    }

    // BUG-1985: which trees get policy A and B, and that ordinary checkouts
    // keep git's submodule handling.
    // trace:BUG-1985.acba0e36 | ai:claude
    // trace:BUG-1985 | ai:claude
    #[cfg(unix)]
    #[test]
    fn bug_1985_contained_writable_tree_scope() {
        let dir = tempfile::tempdir().unwrap();
        let (main, wt, _marker) = bug_1985_planted_worktree(dir.path());
        assert!(!is_contained_writable_tree(dir.path()));
        assert!(!is_contained_writable_tree(&main));
        assert_eq!(host_git_hardening(&main), ["-c", "core.fsmonitor=false"]);
        assert!(is_contained_writable_tree(&wt));
        let h = host_git_hardening(&wt).join(" ");
        for setting in CONTAINED_TREE_GIT_CONFIG {
            assert!(h.contains(setting), "{h}");
        }
        // A gitlink in the main checkout is not refused: no contained
        // session ever ran against this repository.
        let nested = main.join("vendor");
        home_fixture_init(&nested).unwrap();
        configure_user(&nested, "Test User", "test@example.com").unwrap();
        std::fs::write(nested.join("v.txt"), "v").unwrap();
        run_git(&nested, &["add", "v.txt"]);
        run_git(&nested, &["commit", "-qm", "v"]);
        let _ = crate::test_git::git_command()
            .current_dir(&main)
            .args(["add", "vendor"])
            .output()
            .unwrap();
        assert!(refuse_untrusted_gitlinks(&main).is_ok());

        // Once a contained session is launched against it (the BUG-2131
        // marker in its git directory, or in an own-repository store's), the
        // main checkout is covered too.
        let git_dir = main.join(".git");
        std::fs::write(git_dir.join(crate::store_hooks::CONTAINED_MARKER), "").unwrap();
        assert!(is_contained_writable_tree(&main));
        let err = refuse_untrusted_gitlinks(&main).unwrap_err().to_string();
        assert!(err.contains("vendor"), "{err}");
        std::fs::remove_file(git_dir.join(crate::store_hooks::CONTAINED_MARKER)).unwrap();
        assert!(!is_contained_writable_tree(&main));
        let store_git = main.join(".aida-store").join(".git");
        std::fs::create_dir_all(&store_git).unwrap();
        std::fs::write(store_git.join(crate::store_hooks::CONTAINED_MARKER), "").unwrap();
        assert!(is_contained_writable_tree(&main));
    }

    // trace:BUG-1969 | ai:claude — each push-failure class from real git /
    // ssh / libcurl / GitHub / GitLab stderr shapes.
    #[test]
    fn bug_1969_classify_push_failure_each_class() {
        let cases: &[(&str, PushFailure)] = &[
            (
                "To github.com:o/r.git\n ! [rejected]        abc -> aida-store (fetch first)\nerror: failed to push some refs",
                PushFailure::NonFastForward,
            ),
            (
                " ! [rejected]        abc -> main (non-fast-forward)",
                PushFailure::NonFastForward,
            ),
            (
                "fatal: unable to access 'https://github.com/o/r.git/': Could not resolve host: github.com",
                PushFailure::Unreachable,
            ),
            (
                "ssh: Could not resolve hostname github.com: Temporary failure in name resolution\nfatal: Could not read from remote repository.\n\nPlease make sure you have the correct access rights\nand the repository exists.",
                PushFailure::Unreachable,
            ),
            (
                "ssh: connect to host github.com port 22: Connection timed out\nfatal: Could not read from remote repository.",
                PushFailure::Unreachable,
            ),
            (
                "fatal: unable to access 'https://h/r.git/': Failed to connect to h port 443 after 3 ms: Couldn't connect to server",
                PushFailure::Unreachable,
            ),
            (
                "fatal: '/nonexistent/origin.git' does not appear to be a git repository\nfatal: Could not read from remote repository.\n\nPlease make sure you have the correct access rights\nand the repository exists.",
                PushFailure::Unreachable,
            ),
            (
                "git@github.com: Permission denied (publickey).\nfatal: Could not read from remote repository.\n\nPlease make sure you have the correct access rights\nand the repository exists.",
                PushFailure::PermissionDenied,
            ),
            (
                "remote: Permission to o/r.git denied to someone.\nfatal: unable to access 'https://github.com/o/r.git/': The requested URL returned error: 403",
                PushFailure::PermissionDenied,
            ),
            (
                "remote: Invalid username or password.\nfatal: Authentication failed for 'https://github.com/o/r.git/'",
                PushFailure::PermissionDenied,
            ),
            (
                "fatal: could not read Username for 'https://github.com': terminal prompts disabled",
                PushFailure::PermissionDenied,
            ),
            (
                "remote: error: GH006: Protected branch update failed for refs/heads/main.\nTo github.com:o/r.git\n ! [remote rejected] abc -> main (protected branch hook declined)",
                PushFailure::ProtectedRef,
            ),
            (
                "remote: GitLab: You are not allowed to push code to protected branches on this project.\n ! [remote rejected] abc -> main (pre-receive hook declined)",
                PushFailure::ProtectedRef,
            ),
            (
                "remote: commit message lacks a ticket\n ! [remote rejected] abc -> main (pre-receive hook declined)\nerror: failed to push some refs",
                PushFailure::RemoteDeclined,
            ),
            (
                " ! [remote rejected] abc -> main (shallow update not allowed)",
                PushFailure::RemoteDeclined,
            ),
            (
                "fatal: unable to access 'https://h/r.git/': Could not resolve proxy: proxy.corp",
                PushFailure::Unreachable,
            ),
            (
                "error: RPC failed; HTTP 503 curl 22 The requested URL returned error: 503\nsend-pack: unexpected disconnect while reading sideband packet",
                PushFailure::Unreachable,
            ),
            (
                "fatal: unable to access 'https://h/r.git/': The requested URL returned error: 502",
                PushFailure::Unreachable,
            ),
            (
                "kex_exchange_identification: Connection closed by remote host\nConnection closed by 140.82.112.3 port 22\nfatal: Could not read from remote repository.",
                PushFailure::Unreachable,
            ),
            (
                "fatal: the remote end hung up unexpectedly\nerror: failed to push some refs",
                PushFailure::Unreachable,
            ),
            (
                "client_loop: send disconnect: Broken pipe\nsend-pack: unexpected disconnect while reading sideband packet",
                PushFailure::Unreachable,
            ),
            (
                "error: RPC failed; curl 56 OpenSSL SSL_read: SSL_ERROR_SYSCALL, errno 104",
                PushFailure::Unreachable,
            ),
            (
                "remote: Access denied\nfatal: unable to access 'https://h/r.git/': The requested URL returned error: 403",
                PushFailure::PermissionDenied,
            ),
            (
                "fatal: unable to access 'https://h/r.git/': Received HTTP code 403 from proxy after CONNECT",
                PushFailure::Other,
            ),
            (
                "error: failed to push some refs to 'origin'",
                PushFailure::Other,
            ),
            ("", PushFailure::Other),
        ];
        for (stderr, want) in cases {
            assert_eq!(classify_push_failure(stderr), *want, "stderr: {stderr}");
        }
    }

    // trace:BUG-3079 | ai:codex
    fn bug_3079_status(dest: &str, reason: &str) -> String {
        format!(" ! [remote rejected] abc -> {dest} ({reason})")
    }

    // trace:BUG-3079 | ai:claude
    thread_local! {
        pub(super) static LAST_PUSH_TRACE: std::cell::RefCell<Option<std::path::PathBuf>> =
            const { std::cell::RefCell::new(None) };
    }

    thread_local! {
        pub(super) static NO_PUSH_TRACE: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    }

    // No trace file (a full temp folder): the push still runs, and a
    // refusing hook's quoted table is declined. trace:BUG-3079 | ai:claude
    #[cfg(unix)]
    #[test]
    fn bug_3079_no_trace_file_still_pushes_and_declines() {
        NO_PUSH_TRACE.with(|no| no.set(true));
        let (dir, next) = bug_3079_hooked_repo(&format!("{BUG_3079_QUOTE}exit 1\n"));
        let repo = dir.path();
        let refused = push_exact_outcome(repo, "origin", &next, "main").unwrap();
        assert!(LAST_PUSH_TRACE.with(|last| last.take()).is_none());
        std::fs::remove_file(repo.join(".git/hooks/pre-push")).unwrap();
        let pushed = push_exact_outcome(repo, "origin", &next, "main").unwrap();
        NO_PUSH_TRACE.with(|no| no.set(false));
        assert!(
            matches!(
                &refused,
                PushOutcome::Failed {
                    kind: PushFailure::RemoteDeclined,
                    ..
                }
            ),
            "{refused:?}"
        );
        assert_eq!(pushed, PushOutcome::Pushed);
    }

    fn bug_3079_last_trace_gone() -> bool {
        let path = LAST_PUSH_TRACE
            .with(|last| last.take())
            .expect("the push made a trace file");
        !path.exists()
    }

    /// A clone with a path remote `origin.git` at `seed` and an unpushed
    /// `next`, with `pre_push` as its real local pre-push hook.
    fn bug_3079_hooked_repo(pre_push: &str) -> (tempfile::TempDir, String) {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path();
        run_git(repo, &["init", "-q", "-b", "main"]);
        run_git(repo, &["config", "user.email", "t@example.com"]);
        run_git(repo, &["config", "user.name", "t"]);
        run_git(repo, &["commit", "-q", "--allow-empty", "-m", "seed"]);
        run_git(repo, &["clone", "-q", "--bare", ".", "origin.git"]);
        run_git(repo, &["remote", "add", "origin", "origin.git"]);
        run_git(repo, &["commit", "-q", "--allow-empty", "-m", "next"]);
        let next = run_git(repo, &["rev-parse", "HEAD"]);
        let hook = repo.join(".git/hooks/pre-push");
        std::fs::write(&hook, format!("#!/bin/sh\n{pre_push}")).unwrap();
        std::fs::set_permissions(&hook, std::fs::Permissions::from_mode(0o755)).unwrap();
        (dir, next)
    }

    // A hook's quote of a whole table: the "To" line and a moved-ref status.
    const BUG_3079_QUOTE: &str = "echo 'To origin.git' >&2\necho ' ! [remote rejected] main -> main (incorrect old value provided)' >&2\n";

    // a. A refusing local hook that quotes a whole table is declined, and the
    // trace file is gone after the refusal; e. also after a success.
    #[cfg(unix)]
    #[test]
    fn bug_3079_hook_quoting_a_whole_table_is_declined() {
        let (dir, next) = bug_3079_hooked_repo(&format!("{BUG_3079_QUOTE}exit 1\n"));
        let repo = dir.path();
        match push_exact_outcome(repo, "origin", &next, "main").unwrap() {
            PushOutcome::Failed { kind, stderr } => {
                assert_eq!(kind, PushFailure::RemoteDeclined, "{stderr}");
                // The text alone reads as a race: only the trace settles it.
                assert!(rejected_refs_moved(&stderr), "{stderr}");
            }
            other => panic!("expected a declined push, got {other:?}"),
        }
        assert!(bug_3079_last_trace_gone());
        std::fs::remove_file(repo.join(".git/hooks/pre-push")).unwrap();
        assert_eq!(
            push_exact_outcome(repo, "origin", &next, "main").unwrap(),
            PushOutcome::Pushed
        );
        assert!(bug_3079_last_trace_gone());
    }

    // e. A push stopped at its deadline leaves no trace file either.
    #[cfg(unix)]
    #[test]
    fn bug_3079_stopped_push_leaves_no_trace_file() {
        let (dir, next) = bug_3079_hooked_repo("exec sleep 30\n");
        locked_remote::set_test_deadline_for_this_thread(Some(std::time::Duration::from_secs(1)));
        let result = push_exact_outcome(dir.path(), "origin", &next, "main");
        locked_remote::set_test_deadline_for_this_thread(None);
        assert!(result.is_err(), "{result:?}");
        assert!(bug_3079_last_trace_gone());
    }

    // d. No log, an empty one, or one cut off before `exit` is not a race;
    // a passing hook is; a refused or killed one is not; a child git's
    // refused hook does not count.
    #[test]
    fn bug_3079_trace_reading() {
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("trace");
        let read = |text: Option<&str>| {
            if let Some(text) = text {
                std::fs::write(&log, text).unwrap();
            }
            push_trace_allows_race(Some(&log))
        };
        assert!(!push_trace_allows_race(None));
        let start = r#"{"event":"child_start","sid":"s1","child_id":0,"child_class":"hook","hook_name":"pre-push"}"#;
        let end = |sid: &str, code: i64| {
            format!(r#"{{"event":"child_exit","sid":"{sid}","child_id":0,"code":{code}}}"#)
        };
        let exit = r#"{"event":"exit","sid":"s1","code":1}"#;
        assert!(!read(None));
        assert!(!read(Some("")));
        assert!(!read(Some(&format!("{start}\n{}\n", end("s1", 0)))));
        assert!(!read(Some(&format!(
            "{start}\n{}\n{{\"event\":\"ex",
            end("s1", 0)
        ))));
        assert!(read(Some(exit)));
        assert!(read(Some(&format!("{start}\n{}\n{exit}\n", end("s1", 0)))));
        assert!(!read(Some(&format!("{start}\n{}\n{exit}\n", end("s1", 1)))));
        assert!(!read(Some(&format!(
            "{start}\n{}\n{exit}\n",
            end("s1", 137)
        ))));
        assert!(!read(Some(&format!("{start}\n{exit}\n"))));
        let child = r#"{"event":"child_start","sid":"s1/s2","child_id":0,"child_class":"hook","hook_name":"pre-push"}"#;
        assert!(read(Some(&format!(
            "{start}\n{}\n{child}\n{}\n{exit}\n",
            end("s1", 0),
            end("s1/s2", 1)
        ))));
    }

    // Git's own status table, as git 2.43 prints it after a push.
    fn bug_3079_table(statuses: &str) -> String {
        format!("To origin\n{statuses}")
    }

    fn bug_3079_lock(reference: &str, digits: usize) -> String {
        format!(
            "cannot lock ref '{reference}': is at {} but expected {}",
            "a".repeat(digits),
            "B".repeat(digits)
        )
    }

    #[test]
    fn bug_3079_github_git_2_17() {
        for digits in [40, 64] {
            let lock = bug_3079_lock("refs/heads/s", digits);
            assert_eq!(
                classify_push_failure(&bug_3079_table(&bug_3079_status("s", &lock))),
                PushFailure::NonFastForward
            );
        }
    }

    #[test]
    fn bug_3079_git_2_51_old_value() {
        let status = bug_3079_status("s", "incorrect old value provided");
        assert_eq!(
            classify_push_failure(&bug_3079_table(&status)),
            PushFailure::NonFastForward
        );
    }

    #[test]
    fn bug_3079_git_2_43_same_ref() {
        let lock = bug_3079_lock("refs/heads/team/s", 40);
        for dest in ["s", "team/s", "refs/heads/team/s"] {
            let status = bug_3079_status(dest, "failed to update ref");
            let stderr = format!("remote: error: {lock}        \r\n{status}");
            assert_eq!(
                classify_push_failure(&bug_3079_table(&stderr)),
                PushFailure::NonFastForward
            );
        }
    }

    #[test]
    fn bug_3079_git_2_43_missing_or_other_ref() {
        let status = bug_3079_status("s", "failed to update ref");
        assert_eq!(
            classify_push_failure(&bug_3079_table(&status)),
            PushFailure::RemoteDeclined
        );
        for reference in ["refs/heads/other", "refs/heads/ends"] {
            let lock = bug_3079_lock(reference, 40);
            let stderr = format!("remote: error: {lock}\n{status}");
            assert_eq!(
                classify_push_failure(&bug_3079_table(&stderr)),
                PushFailure::RemoteDeclined
            );
        }
    }

    #[test]
    fn bug_3079_hook_quotes_git_status() {
        // Git 2.43 hook output quoting the GitHub / Git 2.17 and Git 2.51 forms.
        let lock = bug_3079_lock("refs/heads/s", 40);
        let quoted = bug_3079_status("s", &lock);
        let old = bug_3079_status("s", "incorrect old value provided");
        for reason in ["hook declined", "pre-receive hook declined"] {
            let status = bug_3079_status("s", reason);
            let stderr =
                format!("remote: error: {lock}\nremote: {quoted}\nremote: {old}\n{status}");
            assert_eq!(classify_push_failure(&stderr), PushFailure::RemoteDeclined);
        }
        for prefix in ["remote: ", "\t", "notice: "] {
            let stderr = format!("{prefix}{quoted}");
            assert_eq!(classify_push_failure(&stderr), PushFailure::RemoteDeclined);
        }
    }

    #[test]
    fn bug_3079_other_lock_errors() {
        // GitHub / Git 2.17 reason field, Git 2.43 and 2.51 update failures.
        for reason in [
            "cannot lock ref 'refs/heads/s': Unable to create 'refs/heads/s.lock': File exists",
            "cannot lock ref 'refs/heads/s': 'refs/heads/s/topic' exists; cannot create 'refs/heads/s'",
            "failed to update refs",
            "reference already exists",
        ] {
            let status = bug_3079_status("s", reason);
            assert_eq!(classify_push_failure(&bug_3079_table(&status)), PushFailure::RemoteDeclined, "{status}");
        }
        for digits in [39, 41, 63, 65] {
            let lock = bug_3079_lock("refs/heads/s", digits);
            let status = bug_3079_status("s", &lock);
            assert_eq!(
                classify_push_failure(&bug_3079_table(&status)),
                PushFailure::RemoteDeclined
            );
        }
        let lock = bug_3079_lock("refs/heads/s", 40).replace('B', "z");
        let status = bug_3079_status("s", &lock);
        assert_eq!(
            classify_push_failure(&bug_3079_table(&status)),
            PushFailure::RemoteDeclined
        );
    }

    #[test]
    fn bug_3079_every_rejection_must_be_a_race() {
        // Git 2.51 mixed with Git 2.43 and GitHub / Git 2.17.
        let race = bug_3079_status("s", "incorrect old value provided");
        let declined = bug_3079_status("t", "hook declined");
        for stderr in [format!("{race}\n{declined}"), format!("{declined}\n{race}")] {
            assert_eq!(
                classify_push_failure(&bug_3079_table(&stderr)),
                PushFailure::RemoteDeclined
            );
        }
        let other = bug_3079_status("t", &bug_3079_lock("refs/heads/t", 64));
        assert_eq!(
            classify_push_failure(&bug_3079_table(&format!("{race}\n{other}"))),
            PushFailure::NonFastForward
        );
    }

    #[test]
    fn bug_3079_protection_and_permission_take_priority() {
        // Git 2.43 permission failure and a Git 2.51 status with forge diagnostics.
        let permission = bug_3079_status("s", "cannot lock ref 'refs/heads/s': Permission denied");
        assert_eq!(
            classify_push_failure(&bug_3079_table(&permission)),
            PushFailure::PermissionDenied
        );
        let race = bug_3079_status("s", "incorrect old value provided");
        for (message, expected) in [
            ("remote: GH006: protected branch", PushFailure::ProtectedRef),
            ("remote: Permission denied", PushFailure::PermissionDenied),
        ] {
            assert_eq!(
                classify_push_failure(&format!("{message}\n{}", bug_3079_table(&race))),
                expected
            );
        }
    }

    // trace:BUG-3079 | ai:claude
    // A local pre-push hook's refusal: git 2.43 prints the hook's text and then
    // only `error: failed to push some refs to '<url>'`, never a `To` line.
    fn bug_3079_local_hook_text(first_line: bool) -> String {
        let old = bug_3079_status("main", "incorrect old value provided");
        let head = if first_line {
            "pre-push hook declined\n"
        } else {
            ""
        };
        format!("{head}last refusal was:\n{old}\nerror: failed to push some refs to 'origin'")
    }

    #[test]
    fn bug_3079_local_hook_quoting_a_status_is_declined() {
        // a. The reviewer's text, first line `pre-push hook declined`.
        let text = bug_3079_local_hook_text(true);
        assert_eq!(
            classify_push_failure(&text),
            PushFailure::RemoteDeclined,
            "{text}"
        );
        // b. The same without that first line: no status table, so no race.
        let text = bug_3079_local_hook_text(false);
        assert_eq!(
            classify_push_failure(&text),
            PushFailure::RemoteDeclined,
            "{text}"
        );
    }

    #[test]
    fn bug_3079_hook_quoting_a_table_then_declining_is_declined() {
        // e. A hook that also quotes a `To` line, followed by the declined marker.
        let old = bug_3079_status("main", "incorrect old value provided");
        let text = format!(
            "To origin\n{old}\npre-push hook declined\nerror: failed to push some refs to 'origin'"
        );
        assert_eq!(
            classify_push_failure(&text),
            PushFailure::RemoteDeclined,
            "{text}"
        );
        // Statuses count only after the LAST `To` line.
        let declined = bug_3079_status("main", "pre-receive hook declined");
        let text = format!("To origin\n{old}\nTo origin\n{declined}");
        assert_eq!(
            classify_push_failure(&text),
            PushFailure::RemoteDeclined,
            "{text}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn bug_3079_real_local_pre_push_hook_is_declined() {
        // c. A real local pre-push hook that prints a moved-ref status and exits 1.
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path();
        run_git(repo, &["init", "-q", "-b", "main"]);
        run_git(repo, &["config", "user.email", "t@example.com"]);
        run_git(repo, &["config", "user.name", "t"]);
        run_git(repo, &["commit", "-q", "--allow-empty", "-m", "seed"]);
        run_git(repo, &["clone", "-q", "--bare", ".", "origin.git"]);
        run_git(repo, &["remote", "add", "origin", "origin.git"]);
        run_git(repo, &["commit", "-q", "--allow-empty", "-m", "next"]);
        let next = run_git(repo, &["rev-parse", "HEAD"]);
        let hook = repo.join(".git/hooks/pre-push");
        std::fs::write(
            &hook,
            "#!/bin/sh\necho ' ! [remote rejected] main -> main (incorrect old value provided)' >&2\nexit 1\n",
        )
        .unwrap();
        std::fs::set_permissions(&hook, std::fs::Permissions::from_mode(0o755)).unwrap();
        match push_exact_outcome(repo, "origin", &next, "main").unwrap() {
            PushOutcome::Failed { kind, stderr } => {
                assert_eq!(kind, PushFailure::RemoteDeclined, "{stderr}");
                assert!(!stderr.lines().any(|l| l.starts_with("To ")), "{stderr}");
            }
            other => panic!("expected a declined push, got {other:?}"),
        }
        // push_exact keeps main's answer for this text: a rejected push, Ok(false).
        assert!(!push_exact(repo, "origin", &next, "main").unwrap());
    }

    #[cfg(unix)]
    #[test]
    fn bug_3079_real_update_hook_moves_ref() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path();
        let bare = repo.join("origin.git");
        run_git(repo, &["init", "-q", "-b", "main"]);
        run_git(repo, &["config", "user.email", "t@example.com"]);
        run_git(repo, &["config", "user.name", "t"]);
        run_git(repo, &["commit", "-q", "--allow-empty", "-m", "seed"]);
        let seed = run_git(repo, &["rev-parse", "HEAD"]);
        run_git(repo, &["clone", "-q", "--bare", ".", "origin.git"]);
        run_git(repo, &["remote", "add", "origin", "origin.git"]);
        run_git(repo, &["commit", "-q", "--allow-empty", "-m", "proposal"]);
        let proposal = run_git(repo, &["rev-parse", "HEAD"]);
        let tree = run_git(repo, &["rev-parse", "HEAD^{tree}"]);
        let incoming = run_git(repo, &["commit-tree", &tree, "-p", &seed, "-m", "incoming"]);
        run_git(
            repo,
            &[
                "push",
                "-q",
                "origin",
                &format!("{incoming}:refs/heads/incoming"),
            ],
        );
        // The server's update hook also runs a child git push whose own
        // pre-push hook refuses: it is not this push's hook.
        // trace:BUG-3079 | ai:claude
        let nested = repo.join("nested");
        run_git(
            repo,
            &["clone", "-q", "origin.git", nested.to_str().unwrap()],
        );
        let nested_hook = nested.join(".git/hooks/pre-push");
        std::fs::write(&nested_hook, "#!/bin/sh\nexit 1\n").unwrap();
        std::fs::set_permissions(&nested_hook, std::fs::Permissions::from_mode(0o755)).unwrap();
        let hook = bare.join("hooks/update");
        std::fs::write(&hook, format!("#!/bin/sh\nset -e\nif test \"$1\" = refs/heads/main && mkdir first 2>/dev/null; then\n  git update-ref \"$1\" refs/heads/incoming \"$2\"\n  env -u GIT_DIR -u GIT_QUARANTINE_PATH -u GIT_OBJECT_DIRECTORY -u GIT_ALTERNATE_OBJECT_DIRECTORIES git -c maintenance.auto=false -c gc.auto=0 -C '{}' push -q origin HEAD:refs/heads/nested 2>/dev/null || true\nfi\nexit 0\n", nested.display())).unwrap();
        std::fs::set_permissions(&hook, std::fs::Permissions::from_mode(0o755)).unwrap();

        // b. A local pre-push hook that passes may quote a table too.
        // trace:BUG-3079 | ai:claude
        let local_hook = repo.join(".git/hooks/pre-push");
        std::fs::write(&local_hook, format!("#!/bin/sh\n{BUG_3079_QUOTE}exit 0\n")).unwrap();
        std::fs::set_permissions(&local_hook, std::fs::Permissions::from_mode(0o755)).unwrap();
        match push_exact_outcome(repo, "origin", &proposal, "main").unwrap() {
            PushOutcome::Failed { kind, stderr } => {
                assert_eq!(kind, PushFailure::NonFastForward, "{stderr}");
                assert!(stderr.contains("[remote rejected]"), "{stderr}");
            }
            other => panic!("expected a race, got {other:?}"),
        }
        assert!(bug_3079_last_trace_gone());
        std::fs::remove_file(&local_hook).unwrap();
        assert_eq!(run_git(&bare, &["rev-parse", "main"]), incoming);
        run_git(&bare, &["update-ref", "refs/heads/main", &seed, &incoming]);
        std::fs::remove_dir(bare.join("first")).unwrap();
        assert!(!push_exact(repo, "origin", &proposal, "main").unwrap());
        assert_eq!(run_git(&bare, &["rev-parse", "main"]), incoming);
    }

    // trace:BUG-1969 | ai:claude — real git: a declining pre-receive hook is
    // RemoteDeclined (not a retryable non-fast-forward, though git's stderr
    // says "rejected"), a missing path origin is Unreachable, a moved remote
    // ref is NonFastForward, and `push_exact`'s bool/Err contract is kept.
    #[cfg(unix)]
    #[test]
    fn bug_1969_push_exact_outcome_against_real_remotes() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let bare = dir.path().join("origin.git");
        run_git(
            dir.path(),
            &["init", "-q", "--bare", "-b", "main", bare.to_str().unwrap()],
        );
        let repo = dir.path().join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        run_git(&repo, &["init", "-q", "-b", "main"]);
        run_git(&repo, &["config", "user.email", "t@example.com"]);
        run_git(&repo, &["config", "user.name", "t"]);
        run_git(&repo, &["remote", "add", "origin", bare.to_str().unwrap()]);
        run_git(&repo, &["commit", "-q", "--allow-empty", "-m", "seed"]);
        let seed = run_git(&repo, &["rev-parse", "HEAD"]);
        assert_eq!(
            push_exact_outcome(&repo, "origin", &seed, "main").unwrap(),
            PushOutcome::Pushed
        );

        // Non-fast-forward: an unrelated root commit cannot replace `main`.
        run_git(&repo, &["checkout", "-q", "--orphan", "other"]);
        run_git(&repo, &["commit", "-q", "--allow-empty", "-m", "unrelated"]);
        let unrelated = run_git(&repo, &["rev-parse", "HEAD"]);
        match push_exact_outcome(&repo, "origin", &unrelated, "main").unwrap() {
            PushOutcome::Failed { kind, stderr } => {
                assert_eq!(kind, PushFailure::NonFastForward, "{stderr}")
            }
            other => panic!("expected a rejection, got {other:?}"),
        }
        assert!(!push_exact(&repo, "origin", &unrelated, "main").unwrap());

        // Server hook declines every update.
        let hook = bare.join("hooks/pre-receive");
        std::fs::write(
            &hook,
            "#!/bin/sh\necho 'policy: no pushes today' >&2\nexit 1\n",
        )
        .unwrap();
        std::fs::set_permissions(&hook, std::fs::Permissions::from_mode(0o755)).unwrap();
        run_git(&repo, &["checkout", "-q", "main"]);
        run_git(&repo, &["commit", "-q", "--allow-empty", "-m", "next"]);
        let next = run_git(&repo, &["rev-parse", "HEAD"]);
        match push_exact_outcome(&repo, "origin", &next, "main").unwrap() {
            PushOutcome::Failed { kind, stderr } => {
                assert_eq!(kind, PushFailure::RemoteDeclined, "{stderr}");
                assert!(stderr.contains("policy: no pushes today"), "{stderr}");
            }
            other => panic!("expected a declined push, got {other:?}"),
        }
        // `push_exact` keeps its contract: other callers still see Ok(false).
        assert!(!push_exact(&repo, "origin", &next, "main").unwrap());

        // Unreachable: origin points at a path that does not exist.
        let gone = dir.path().join("gone.git");
        run_git(
            &repo,
            &["remote", "set-url", "origin", gone.to_str().unwrap()],
        );
        match push_exact_outcome(&repo, "origin", &next, "main").unwrap() {
            PushOutcome::Failed { kind, stderr } => {
                assert_eq!(kind, PushFailure::Unreachable, "{stderr}")
            }
            other => panic!("expected unreachable, got {other:?}"),
        }
        let err = push_exact(&repo, "origin", &next, "main").unwrap_err();
        assert!(err.to_string().starts_with("git push failed:"), "{err:#}");
    }

    // trace:BUG-3085 | ai:codex
    fn bug_3085_repo() -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path();
        run_git(repo, &["init", "-q", "-b", "aida-store"]);
        configure_user(repo, "Test", "test@example.com").unwrap();
        for file in ["seed", "writer"] {
            std::fs::write(repo.join(file), "base").unwrap();
        }
        run_git(repo, &["add", "seed", "writer"]);
        run_git(repo, &["commit", "-qm", "base"]);
        std::fs::write(repo.join("writer"), "committed").unwrap();
        run_git(repo, &["commit", "-qam", "writer"]);
        dir
    }

    #[test]
    fn bug_3085_own_paths_exclude_foreign_index_entries() {
        let dir = bug_3085_repo();
        let repo = dir.path();
        for name in ["foreign-delete", "own-delete", "same"] {
            std::fs::write(repo.join(name), "base").unwrap();
        }
        run_git(repo, &["add", "."]);
        run_git(repo, &["commit", "-qm", "base files"]);
        let before = head_sha(repo).unwrap();
        std::fs::write(repo.join("seed"), b"foreign\0edit").unwrap();
        std::fs::write(repo.join("foreign-new"), "foreign").unwrap();
        std::fs::remove_file(repo.join("foreign-delete")).unwrap();
        run_git(repo, &["add", "seed", "foreign-new", "foreign-delete"]);
        let staged = run_git(repo, &["diff", "--cached", "--name-status"]);
        assert_eq!(staged, "D\tforeign-delete\nA\tforeign-new\nM\tseed");
        crate::db::with_store_write_lock(repo, || {
            assert_eq!(
                commit_own_paths(repo, "no change", &["same", "writer"])?,
                None
            );
            assert_eq!(head_sha(repo)?, before);
            let paths = ["own-new", "own-delete", "same"];
            std::fs::write(repo.join("own-new"), "mine")?;
            std::fs::remove_file(repo.join("own-delete"))?;
            add(repo, &paths)?;
            let sha = commit_own_paths(repo, "mine", &paths)?.unwrap();
            assert_eq!(sha, head_sha(repo)?);
            assert_eq!(
                run_git(repo, &["diff", "--name-status", &before, &sha]),
                "D\town-delete\nA\town-new"
            );
            assert_eq!(run_git(repo, &["show", "HEAD:own-new"]), "mine");
            assert_eq!(
                run_git(repo, &["diff", "--cached", "--name-status"]),
                staged
            );
            assert_eq!(commit_own_paths(repo, "no change", &["same"])?, None);
            assert_eq!(head_sha(repo)?, sha);
            Ok(())
        })
        .unwrap();
    }

    #[test]
    fn bug_3085_keeps_unrelated_edits() {
        for staged in [false, true] {
            let dir = bug_3085_repo();
            let repo = dir.path();
            let before = run_git(repo, &["rev-parse", "HEAD~1"]);
            let writer = head_sha(repo).unwrap();
            std::fs::write(repo.join("seed"), "pending").unwrap();
            if staged {
                run_git(repo, &["add", "seed"]);
            }
            std::fs::write(repo.join("new"), "staged new").unwrap();
            run_git(repo, &["add", "new"]);
            std::fs::write(repo.join("untracked"), "untracked").unwrap();
            assert!(rollback_commit_if_head_matches(repo, &writer).unwrap());
            assert_eq!(head_sha(repo).unwrap(), before);
            assert_eq!(std::fs::read(repo.join("writer")).unwrap(), b"base");
            assert_eq!(std::fs::read(repo.join("seed")).unwrap(), b"pending");
            assert_eq!(std::fs::read(repo.join("new")).unwrap(), b"staged new");
            assert_eq!(std::fs::read(repo.join("untracked")).unwrap(), b"untracked");
        }
    }

    #[test]
    fn bug_3085_refuses_overlapping_edits() {
        for (staged, deleted) in [(false, false), (true, false), (false, true)] {
            let dir = bug_3085_repo();
            let repo = dir.path();
            let writer = head_sha(repo).unwrap();
            let file = repo.join("writer");
            if deleted {
                std::fs::remove_file(&file).unwrap();
            } else {
                std::fs::write(&file, "pending").unwrap();
            }
            if staged {
                run_git(repo, &["add", "writer"]);
            }
            let status = run_git(repo, &["status", "--porcelain"]);
            let error = rollback_commit_if_head_matches(repo, &writer).unwrap_err();
            assert!(is_dirty_store_refusal(&error), "{error:#}");
            let text = error.to_string();
            assert!(
                text.contains("writer")
                    && text.contains(&writer[..10])
                    && text.contains("git -C")
                    && text.contains(" status`"),
                "{text}"
            );
            assert_eq!(head_sha(repo).unwrap(), writer);
            assert_eq!(run_git(repo, &["status", "--porcelain"]), status);
            if deleted {
                assert!(!file.exists());
            } else {
                assert_eq!(std::fs::read(file).unwrap(), b"pending");
            }
        }
    }

    #[test]
    fn bug_3085_reset_refusal_preserves_untracked_replacement() {
        let dir = bug_3085_repo();
        let repo = dir.path();
        run_git(repo, &["rm", "writer"]);
        run_git(repo, &["commit", "-qm", "delete"]);
        let writer = head_sha(repo).unwrap();
        std::fs::write(repo.join("writer"), "replacement").unwrap();
        let error = rollback_commit_if_head_matches(repo, &writer).unwrap_err();
        assert!(
            error.to_string().contains("would be overwritten"),
            "{error:#}"
        );
        assert_eq!(head_sha(repo).unwrap(), writer);
        assert_eq!(std::fs::read(repo.join("writer")).unwrap(), b"replacement");
    }

    #[test]
    fn bug_3085_moved_head_checks_tracked_edits_before_rebase() {
        for dirty in [false, true] {
            let dir = bug_3085_repo();
            let repo = dir.path();
            let writer = head_sha(repo).unwrap();
            std::fs::write(repo.join("peer"), "peer").unwrap();
            run_git(repo, &["add", "peer"]);
            run_git(repo, &["commit", "-qm", "peer"]);
            let peer = head_sha(repo).unwrap();
            std::fs::write(repo.join("untracked"), "untracked").unwrap();
            if dirty {
                run_git(repo, &["config", "rebase.autoStash", "true"]);
                std::fs::write(repo.join("seed"), "pending").unwrap();
                let error = rollback_commit_if_head_matches(repo, &writer).unwrap_err();
                assert!(is_dirty_store_refusal(&error), "{error:#}");
                assert!(error.to_string().contains("seed"));
                assert_eq!(head_sha(repo).unwrap(), peer);
                assert_eq!(std::fs::read(repo.join("seed")).unwrap(), b"pending");
            } else {
                assert!(!rollback_commit_if_head_matches(repo, &writer).unwrap());
                assert_eq!(run_git(repo, &["log", "--format=%s"]), "peer\nbase");
                assert_eq!(std::fs::read(repo.join("peer")).unwrap(), b"peer");
            }
            assert_eq!(std::fs::read(repo.join("untracked")).unwrap(), b"untracked");
            assert!(!rebase_in_progress(repo));
        }
    }

    // trace:TASK-1981 | ai:codex
    #[test]
    fn task_1981_rollback_reports_dirty_tree_failure_without_losing_peer() {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path().join("store");
        std::fs::create_dir_all(&repo).unwrap();
        run_git(&repo, &["init", "-q", "-b", "aida-store"]);
        run_git(&repo, &["config", "user.email", "t@example.com"]);
        run_git(&repo, &["config", "user.name", "t"]);
        // This case requires dirty-tree refusal rather than the operator's
        // optional auto-stash behavior. trace:TASK-1981 | ai:codex
        run_git(&repo, &["config", "rebase.autoStash", "false"]);
        std::fs::write(repo.join("seed"), "seed\n").unwrap();
        run_git(&repo, &["add", "seed"]);
        run_git(&repo, &["commit", "-q", "-m", "seed"]);
        run_git(&repo, &["commit", "-q", "--allow-empty", "-m", "writer"]);
        let writer = head_sha(&repo).unwrap();
        run_git(&repo, &["commit", "-q", "--allow-empty", "-m", "peer"]);
        let peer = head_sha(&repo).unwrap();
        std::fs::write(repo.join("seed"), "dirty\n").unwrap();
        let err = rollback_commit_if_head_matches(&repo, &writer).unwrap_err();
        assert!(
            err.to_string().contains("failed without conflict"),
            "{err:#}"
        );
        assert_eq!(head_sha(&repo).unwrap(), peer);
        assert_eq!(
            std::fs::read_to_string(repo.join("seed")).unwrap(),
            "dirty\n"
        );
        assert!(!rebase_in_progress(&repo));
    }

    // A failed signer leaves rebase state without unmerged entries: it must
    // abort and report failure, not masquerade as a conflict.
    // trace:TASK-1981 | ai:codex
    #[test]
    fn task_1981_rollback_reports_non_conflict_replay_failure_and_aborts() {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path().join("store");
        home_fixture_init(&repo).unwrap();
        configure_user(&repo, "Test", "test@example.com").unwrap();
        for name in ["seed", "writer", "peer"] {
            std::fs::write(repo.join(name), name).unwrap();
            run_git(&repo, &["add", name]);
            run_git(
                &repo,
                &["-c", "commit.gpgSign=false", "commit", "-q", "-m", name],
            );
        }
        let peer = head_sha(&repo).unwrap();
        let writer = run_git(&repo, &["rev-parse", "HEAD~1"]);
        run_git(&repo, &["config", "commit.gpgSign", "true"]);
        run_git(&repo, &["config", "gpg.format", "openpgp"]);
        run_git(&repo, &["config", "gpg.program", "/bin/false"]);
        let err = rollback_commit_if_head_matches(&repo, &writer).unwrap_err();
        assert!(
            err.to_string().contains("failed without conflict"),
            "{err:#}"
        );
        assert!(
            err.to_string().contains("failed to write commit object"),
            "{err:#}"
        );
        assert_eq!(head_sha(&repo).unwrap(), peer);
        assert!(!rebase_in_progress(&repo));
        assert!(repo.join("peer").exists());
        assert!(repo.join("writer").exists());
        assert!(git(&repo, &["ls-files", "--unmerged"])
            .unwrap()
            .stdout
            .is_empty());
    }

    // trace:TASK-1981 | ai:codex
    #[test]
    fn task_1981_gc_runs_without_waiting_for_store_writer() {
        const TEST: &str = "git_ops::tests::task_1981_gc_runs_without_waiting_for_store_writer";
        if crate::exec_context::Environment::capture()
            .get("AIDA_TEST_GC_WRITER_CHILD")
            .is_none()
        {
            let home = tempfile::tempdir().unwrap();
            let output = Command::new(std::env::current_exe().unwrap())
                .args(["--exact", TEST, "--nocapture"])
                .env("AIDA_TEST_GC_WRITER_CHILD", "1")
                .env("HOME", home.path())
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .env_remove("AIDA_STORE_GC_AUTO")
                .output()
                .unwrap();
            let stdout = String::from_utf8_lossy(&output.stdout);
            assert!(
                output.status.success() && stdout.contains("test result: ok. 1 passed; 0 failed;"),
                "{stdout}\n{}",
                String::from_utf8_lossy(&output.stderr)
            );
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path().join("store");
        seed_multi_pack_store(&repo, 4);
        run_git(&repo, &["config", "gc.autoDetach", "false"]);
        run_git(&repo, &["config", "gc.auto", "500"]);
        run_git(&repo, &["config", "gc.autoPackLimit", "1"]);
        crate::db::with_store_write_lock(&repo, || {
            assert!(!gc_auto(&repo), "locked caller must defer auto GC");
            assert!(
                gc_aggressive(&repo).is_err(),
                "locked caller must refuse GC"
            );
            let contender = repo.clone();
            let (tx, rx) = std::sync::mpsc::channel();
            let child = std::thread::spawn(move || {
                tx.send(gc_auto(&contender)).unwrap();
            });
            assert!(rx.recv_timeout(Duration::from_secs(30)).unwrap());
            child.join().unwrap();
            assert_eq!(count_objects(&repo).unwrap().packs, 1);
            Ok(())
        })
        .unwrap();
    }

    // Each config phase runs in an exact-test child with Command-scoped env,
    // so the parent and unrelated libtest threads never mutate their env.
    // trace:TASK-1981 | ai:codex
    #[test]
    fn task_1981_auto_gc_respects_global_zero_and_off_override() {
        const TEST: &str =
            "git_ops::tests::task_1981_auto_gc_respects_global_zero_and_off_override";
        let phase = std::env::var("AIDA_TEST_GC_CONFIG_CHILD").ok();
        if phase.is_none() {
            let dir = tempfile::tempdir().unwrap();
            let global = dir.path().join("global.gitconfig");
            std::fs::write(&global, "[gc]\n    auto = 0\n").unwrap();
            for phase in ["off-unset", "global-zero", "off-local"] {
                let mut command = Command::new(std::env::current_exe().unwrap());
                command
                    .args(["--exact", TEST, "--nocapture"])
                    .env("AIDA_TEST_GC_CONFIG_CHILD", phase)
                    .env("HOME", dir.path())
                    .env("GIT_CONFIG_GLOBAL", &global)
                    .env("GIT_CONFIG_NOSYSTEM", "1")
                    .env_remove("AIDA_STORE_GC_AUTO");
                if phase != "global-zero" {
                    command.env("AIDA_STORE_GC_AUTO", "off");
                }
                let output = command.output().unwrap();
                let stdout = String::from_utf8_lossy(&output.stdout);
                let stderr = String::from_utf8_lossy(&output.stderr);
                assert!(output.status.success(), "{phase}: {stdout}\n{stderr}");
                assert!(
                    stdout.lines().any(|line| line == "running 1 test")
                        && stdout.contains("test result: ok. 1 passed; 0 failed;"),
                    "{phase}: child must run exactly one passing test: {stdout}\n{stderr}"
                );
            }
            return;
        }
        let phase = phase.unwrap();
        assert!(matches!(
            phase.as_str(),
            "off-unset" | "global-zero" | "off-local"
        ));
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path().join("store");
        let before = seed_multi_pack_store(&repo, 4);
        assert!(before.packs > 1, "fixture must have packs to collect");
        run_git(&repo, &["config", "gc.autoDetach", "false"]);
        run_git(&repo, &["config", "gc.autoPackLimit", "1"]);
        run_git(&repo, &["config", "--unset", "gc.auto"]);
        assert!(
            !git(&repo, &["config", "--local", "--get", "gc.auto"])
                .unwrap()
                .success
        );
        if phase == "off-local" {
            // Off must also win over an existing nonzero local policy.
            run_git(&repo, &["config", "gc.auto", "500"]);
        }
        if phase == "global-zero" {
            // No AIDA override: Git's global zero still disables collection.
            assert!(gc_auto(&repo));
        } else {
            assert!(!gc_auto(&repo), "off must skip explicit maintenance");
        }
        assert_eq!(count_objects(&repo).unwrap().packs, before.packs);
    }

    // trace:TASK-1930 | ai:agy
    #[test]
    fn task_1930_rollback_commit_if_head_matches_preserves_intervening_peer_commit() {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path().join("store");
        std::fs::create_dir_all(&repo).unwrap();
        run_git(&repo, &["init", "-q", "-b", "aida-store"]);
        run_git(&repo, &["config", "user.email", "t@example.com"]);
        run_git(&repo, &["config", "user.name", "t"]);
        std::fs::write(repo.join("seed.txt"), "seed\n").unwrap();
        run_git(&repo, &["add", "seed.txt"]);
        run_git(&repo, &["commit", "-q", "-m", "seed"]);
        let seed_sha = head_sha(&repo).unwrap();

        // Writer A commits and captures its SHA before unlocking to push.
        std::fs::write(repo.join("writer_a.txt"), "from writer a\n").unwrap();
        run_git(&repo, &["add", "writer_a.txt"]);
        run_git(&repo, &["commit", "-q", "-m", "writer a"]);
        let writer_a_sha = head_sha(&repo).unwrap();

        // Direct rollback when HEAD still equals writer_a_sha resets to seed.
        assert!(rollback_commit_if_head_matches(&repo, &writer_a_sha).unwrap());
        assert_eq!(head_sha(&repo).unwrap(), seed_sha);
        assert!(!repo.join("writer_a.txt").exists());

        // Now simulate a peer commit landing on HEAD while Writer A was pushing unlocked.
        std::fs::write(repo.join("writer_a.txt"), "from writer a\n").unwrap();
        run_git(&repo, &["add", "writer_a.txt"]);
        run_git(&repo, &["commit", "-q", "-m", "writer a retry"]);
        let writer_a_retry_sha = head_sha(&repo).unwrap();

        std::fs::write(repo.join("peer_b.txt"), "from peer b\n").unwrap();
        run_git(&repo, &["add", "peer_b.txt"]);
        run_git(&repo, &["commit", "-q", "-m", "peer b"]);

        // Rolling back writer_a_retry_sha must NOT erase peer_b.txt!
        assert!(!rollback_commit_if_head_matches(&repo, &writer_a_retry_sha).unwrap());
        assert!(
            repo.join("peer_b.txt").exists(),
            "intervening peer commit must be preserved"
        );
        assert!(
            !repo.join("writer_a.txt").exists(),
            "rejected writer_a commit should be dropped by rebase --onto"
        );
        let log = run_git(&repo, &["log", "--oneline"]);
        assert!(
            log.contains("peer b"),
            "peer commit must remain in history: {log}"
        );
        assert!(
            !log.contains("writer a retry"),
            "rejected commit must not remain in history: {log}"
        );
    }

    // trace:TASK-1930 | ai:agy
    #[test]
    fn task_1930_push_exact_refuses_empty_sha_and_node_writers_wait_for_store_write_lock() {
        use std::time::{Duration, Instant};

        let dir = tempfile::tempdir().unwrap();
        let bare = dir.path().join("origin.git");
        let repo = dir.path().join("store");
        std::fs::create_dir_all(&bare).unwrap();
        std::fs::create_dir_all(&repo).unwrap();
        run_git(&bare, &["init", "--bare", "-q", "-b", "aida-store"]);
        run_git(&repo, &["init", "-q", "-b", "aida-store"]);
        // trace:BUG-2017 | ai:codex
        crate::allocation_authority::home_fixture_backend(&repo).unwrap();
        run_git(&repo, &["config", "user.email", "t@example.com"]);
        run_git(&repo, &["config", "user.name", "t"]);
        run_git(&repo, &["remote", "add", "origin", bare.to_str().unwrap()]);
        std::fs::write(repo.join("seed.txt"), "seed\n").unwrap();
        run_git(&repo, &["add", "seed.txt"]);
        run_git(&repo, &["commit", "-q", "-m", "seed"]);
        assert!(push(&repo, "origin", "aida-store").unwrap());

        // 1. push_exact and push_exact_outcome refuse an empty/whitespace SHA
        // so `:refs/heads/<branch>` can never delete a remote branch.
        for empty in ["", "   "] {
            let err = push_exact(&repo, "origin", empty, "aida-store").unwrap_err();
            assert!(
                err.to_string()
                    .contains("push_exact requires a non-empty commit SHA"),
                "expected empty-SHA refusal, got: {err:#}"
            );
        }

        // 2. Barrier test: register_node_full blocks on store_write_lock until released.
        let initial_head = head_sha(&repo).unwrap();
        let (locked_tx, locked_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let repo_holder = repo.clone();
        let holder = std::thread::spawn(move || {
            crate::db::with_store_write_lock(&repo_holder, || -> Result<()> {
                locked_tx.send(()).unwrap();
                release_rx.recv().unwrap();
                Ok(())
            })
            .unwrap();
        });
        locked_rx.recv().unwrap();

        let (done_tx, done_rx) = std::sync::mpsc::channel();
        let repo_writer = repo.clone();
        let writer = std::thread::spawn(move || {
            let assigned = register_node_full(
                &repo_writer,
                Some("n77".to_string()),
                1000,
                "devbox",
                Some("t@example.com".to_string()),
            )
            .unwrap();
            done_tx.send(assigned).unwrap();
        });

        let wait_start = Instant::now();
        while crate::db::store_write_lock_contended_for(&repo) == 0 {
            assert!(
                wait_start.elapsed() < Duration::from_secs(10),
                "timed out waiting for register_node_full to contend on store_write_lock"
            );
            std::thread::sleep(Duration::from_millis(5));
        }

        assert!(
            done_rx.try_recv().is_err(),
            "register_node_full must not complete while store_write_lock is held"
        );
        assert_eq!(
            head_sha(&repo).unwrap(),
            initial_head,
            "HEAD must not advance while store_write_lock is held"
        );

        release_tx.send(()).unwrap();
        holder.join().unwrap();
        assert_eq!(
            done_rx.recv_timeout(Duration::from_secs(10)).unwrap(),
            "n77"
        );
        writer.join().unwrap();
    }

    // trace:TASK-1930 | ai:agy
    #[test]
    fn task_1930_set_node_identity_field_noop_write_does_not_capture_sha_or_push_or_rollback() {
        let dir = tempfile::tempdir().unwrap();
        let hub = dir.path().join("hub.git");
        let clone_a = dir.path().join("clone_a");
        let clone_b = dir.path().join("clone_b");

        std::process::Command::new("git")
            .args(["init", "--bare", hub.to_str().unwrap()])
            .status()
            .unwrap();

        home_fixture_init(&clone_a).unwrap();
        configure_user(&clone_a, "Test", "test@example.com").unwrap();
        std::fs::write(clone_a.join("README.md"), "seed\n").unwrap();
        add(&clone_a, &["README.md"]).unwrap();
        commit(&clone_a, "seed").unwrap();
        let branch = current_branch(&clone_a).unwrap();
        std::process::Command::new("git")
            .current_dir(&clone_a)
            .args(["remote", "add", "origin", hub.to_str().unwrap()])
            .status()
            .unwrap();
        assert!(push(&clone_a, "origin", &branch).unwrap());

        std::process::Command::new("git")
            .args([
                "clone",
                "--branch",
                &branch,
                hub.to_str().unwrap(),
                clone_b.to_str().unwrap(),
            ])
            .status()
            .unwrap();
        configure_user(&clone_b, "Peer", "peer@example.com").unwrap();

        // 1. Register node "n1" and set its owner field to "alice".
        register_node_full(
            &clone_a,
            Some("n1".to_string()),
            1000,
            "devbox",
            Some("t@example.com".to_string()),
        )
        .unwrap();
        set_node_identity_field(&clone_a, "n1", NodeIdentityField::Owner, "alice").unwrap();
        pull_rebase(&clone_b, "origin", &branch).unwrap();

        // 2. Advance `origin` from clone_b so any push from clone_a would be rejected,
        // and create an unpushed local peer commit on clone_a.
        std::fs::write(clone_b.join("remote.txt"), "remote\n").unwrap();
        add(&clone_b, &["remote.txt"]).unwrap();
        commit(&clone_b, "remote advance").unwrap();
        assert!(push(&clone_b, "origin", &branch).unwrap());

        std::fs::write(clone_a.join("unpushed_peer.txt"), "precious\n").unwrap();
        add(&clone_a, &["unpushed_peer.txt"]).unwrap();
        commit(&clone_a, "local unpushed peer commit").unwrap();
        let peer_sha = head_sha(&clone_a).unwrap();

        // 3. Second write with the identical value produces Ok(false) ("nothing to commit")
        // and MUST return early without capturing `peer_sha`, without pushing, and
        // without rolling back `unpushed_peer.txt`.
        set_node_identity_field(&clone_a, "n1", NodeIdentityField::Owner, "alice").unwrap();
        assert_eq!(
            head_sha(&clone_a).unwrap(),
            peer_sha,
            "no-op set_node_identity_field must not capture or roll back an unpushed peer commit"
        );
        assert!(
            clone_a.join("unpushed_peer.txt").exists(),
            "unpushed peer file must survive a no-op set_node_identity_field"
        );
    }
}

#[cfg(test)]
#[path = "tests/task_1981_node_writer_tests.rs"]
mod task_1981_node_writer_tests;

#[cfg(test)]
#[path = "tests/task_1981_gc_config_tests.rs"]
mod task_1981_gc_config_tests;

// trace:BUG-2188 | ai:codex
#[cfg(test)]
mod bug2188_partial_pool_tests {
    use super::*;
    #[test]
    fn bug2188_pool_partial_checkout_is_rolled_back() {
        use std::os::unix::fs::PermissionsExt;
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("repo");
        std::fs::create_dir(&root).unwrap();
        for args in [
            vec!["init", "-q", "-b", "main"],
            vec![
                "-c",
                "user.name=fixture",
                "-c",
                "user.email=fixture@test",
                "commit",
                "-q",
                "--allow-empty",
                "-m",
                "init",
            ],
        ] {
            assert!(std::process::Command::new("git")
                .current_dir(&root)
                .args(args)
                .status()
                .unwrap()
                .success());
        }
        let hook = root.join(".git/hooks/post-checkout");
        std::fs::write(&hook, "#!/bin/sh\necho pool-hook-failure >&2\nexit 73\n").unwrap();
        std::fs::set_permissions(&hook, std::fs::Permissions::from_mode(0o755)).unwrap();
        let requested = temp.path().join("pool-tree");
        let error = add_detached_worktree(&root, &requested, "main").unwrap_err();
        assert!(error.to_string().contains("pool-hook-failure"));
        assert!(!requested.exists());
        assert_eq!(std::fs::read_dir(temp.path()).unwrap().count(), 1);
        std::fs::create_dir(&requested).unwrap();
        std::fs::write(requested.join("keep"), "kept").unwrap();
        assert!(add_detached_worktree(&root, &requested, "main").is_err());
        assert_eq!(
            std::fs::read_to_string(requested.join("keep")).unwrap(),
            "kept"
        );
    }

    // trace:BUG-2696 | ai:claude
    #[test]
    fn probe_git_repo_reports_a_repository() {
        let tmp = tempfile::tempdir().unwrap();
        super::init(tmp.path()).unwrap();
        assert!(super::probe_git_repo(tmp.path()).unwrap());
    }

    // trace:BUG-2696 | ai:claude
    #[test]
    fn probe_git_repo_fails_closed_on_a_broken_repository() {
        let tmp = tempfile::tempdir().unwrap();
        // A `.git` gitfile naming a missing directory: git fails, and the
        // marker means the failure is not "no repository".
        std::fs::write(
            tmp.path().join(".git"),
            "gitdir: /nonexistent/aida-bug-2696\n",
        )
        .unwrap();
        assert!(super::repository_marker_reachable(tmp.path()));
        assert!(super::probe_git_repo(tmp.path()).is_err());
    }

    // trace:BUG-2696 | ai:claude
    #[test]
    fn probe_git_repo_is_false_only_without_any_repository_marker() {
        let tmp = tempfile::tempdir().unwrap();
        let plain = tmp.path().join("plain");
        std::fs::create_dir(&plain).unwrap();
        let result = super::probe_git_repo(&plain);
        if super::repository_marker_reachable(&plain) {
            // The temp root sits inside a repository:
            // either git found it, or the probe must fail closed.
            assert!(!matches!(result, Ok(false)), "{result:?}");
        } else {
            assert!(!result.unwrap());
        }
        // A bare-repository shape on the chain is a marker too.
        for entry in ["objects", "refs"] {
            std::fs::create_dir(tmp.path().join(entry)).unwrap();
        }
        std::fs::write(tmp.path().join("HEAD"), "garbage").unwrap();
        assert!(super::repository_marker_reachable(&plain));
    }
}
