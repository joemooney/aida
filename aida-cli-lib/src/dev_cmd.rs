//! `aida dev` developer-workflow command cluster — the pyenv-style in-repo
//! build activation (activate / deactivate / status / serve / shell-init) plus
//! the release passthrough and the pure auto-select binary picker.
//!
//! Extracted verbatim from main.rs (SPIKE-78 — pure movement, no behavior
//! change). Shared SHA-classification helpers (`classify_sha_match`,
//! `parse_embedded_sha`, `pull_binary_is_stale`, `warn_if_pulled_binary_stale`,
//! `current_branch_head_sha`, `binary_embedded_sha`) and `eval_subcommand_hint`
//! stay in main.rs and are reached via `crate::`.

use crate::process_retry::RetryEtxtbsy;
use crate::{
    binary_embedded_sha, build_git_sha, classify_sha_match, current_branch_head_sha,
    detect_distributed_store, eval_subcommand_hint, find_aida_repo_above, handle_dev_release,
    is_aida_repo, locate_aida_server_binary, parse_embedded_sha, spawn_log_pump, DevCommand,
    ShaMatch,
};
use anyhow::{Context, Result};
use colored::Colorize;

// trace:STORY-1728 | ai:claude
#[path = "dev_cmd_args.rs"]
pub(crate) mod dev_cmd_args;
pub(crate) use dev_cmd_args::*;

pub(crate) fn handle_dev_command(cmd: &DevCommand) -> Result<()> {
    match cmd {
        DevCommand::Activate {
            repo,
            profile,
            debug,
            release,
            auto,
        } => handle_dev_activate(repo.as_deref(), profile.as_deref(), *debug, *release, *auto),
        // trace:STORY-1646 | ai:claude
        DevCommand::Build {
            if_main_green,
            autopromote_child,
            ..
        } if *if_main_green || autopromote_child.is_some() => {
            // trace:STORY-1689 | ai:claude
            match autopromote_child {
                Some(sha) => crate::dev_autopromote::handle_child(sha),
                None => crate::dev_autopromote::handle_if_main_green(),
            }
        }
        DevCommand::Build {
            clean,
            no_promote,
            allow_dirty,
            install_links,
            yes,
            after_wave,
            ..
        } => crate::dev_build::handle_dev_build(&crate::dev_build::DevBuildOptions {
            clean: *clean,
            no_promote: *no_promote,
            allow_dirty: *allow_dirty,
            install_links: *install_links,
            yes: *yes,
            after_wave: *after_wave,
            autopromote_target: None,
            green_commit: None,
        }),
        DevCommand::Rollback { after_wave, force } => {
            crate::dev_build::handle_dev_rollback(*after_wave, *force)
        }
        // trace:STORY-3148 | ai:claude
        DevCommand::Provisional {
            target,
            reason,
            expect_head,
            override_reason,
        } => crate::dev_provisional::handle(
            target,
            reason,
            expect_head.as_deref(),
            override_reason.as_deref(),
        ),
        DevCommand::BuildGuard {
            profile,
            after_wave,
        } => handle_dev_build_guard(profile, *after_wave),
        DevCommand::Deactivate => handle_dev_deactivate(),
        DevCommand::Status => handle_dev_status(),
        // trace:TASK-3812 | ai:claude
        DevCommand::CheckFresh { .. } => crate::dev_fresh::handle_check_fresh(cmd),
        DevCommand::Ps1 => handle_dev_ps1(),
        DevCommand::ShellInit { install } => handle_dev_shell_init(*install),
        DevCommand::Serve {
            rest_port,
            grpc_port,
            web_port,
            no_web,
        } => handle_dev_serve(*rest_port, *grpc_port, *web_port, *no_web),
        DevCommand::Release { bump } => handle_dev_release(bump),
        DevCommand::Patch => handle_dev_release("patch"),
    }
}

/// Where `aida dev activate` found the checkout it activates, so it can say
/// why it picked that checkout's build.
// trace:BUG-2210 | ai:claude
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ActivateRepoSource {
    /// `--repo` was passed.
    Flag,
    /// The checkout enclosing the cwd (a worktree activates its own build).
    Enclosing,
    /// `$AIDA_DEV_REPO`, because the cwd is not inside an aida checkout.
    EnvRepo,
    /// `$AIDA_DEV_HOME_REPO` (the primary checkout recorded at activation),
    /// because `$AIDA_DEV_REPO` names a path that no longer exists — a
    /// worktree activated earlier and since removed.
    // trace:TASK-2251 | ai:claude
    HomeRepo,
    /// Nothing matched; the cwd itself, so the error names it.
    Cwd,
}

impl ActivateRepoSource {
    fn label(self) -> &'static str {
        match self {
            ActivateRepoSource::Flag => "--repo",
            ActivateRepoSource::Enclosing | ActivateRepoSource::Cwd => "PWD",
            ActivateRepoSource::EnvRepo => "$AIDA_DEV_REPO",
            ActivateRepoSource::HomeRepo => "$AIDA_DEV_HOME_REPO",
        }
    }
}

/// Pure-ish core of [`resolve_aida_repo`]: `--repo`, then the aida checkout
/// enclosing `cwd`, then `$AIDA_DEV_REPO`, then `cwd` itself. The enclosing
/// checkout beats `$AIDA_DEV_REPO` because shell-init (and every previous
/// activation) exports `$AIDA_DEV_REPO` as the primary checkout, which made
/// `cd <worktree> && aida dev activate auto` — the hint `aida dev build`
/// prints in a worktree — activate the primary checkout's build instead.
/// Same order as `dev_build::resolve_build_repo`; both read the env pair
/// through [`choose_env_dev_repo`].
// trace:BUG-2210 trace:TASK-2251 | ai:claude
pub(crate) fn choose_activate_repo(
    repo_arg: Option<&str>,
    env_repo: Option<&str>,
    env_home: Option<&str>,
    cwd: &std::path::Path,
) -> (std::path::PathBuf, ActivateRepoSource) {
    if let Some(p) = repo_arg {
        return (std::path::PathBuf::from(p), ActivateRepoSource::Flag);
    }
    // Walk up from cwd so activation works from a subdirectory too.
    // trace:BUG-760 | ai:claude
    if let Some(found) = cwd.ancestors().find(|p| is_aida_repo(p)) {
        return (found.to_path_buf(), ActivateRepoSource::Enclosing);
    }
    if let Some(found) = choose_env_dev_repo(
        env_repo.map(std::ffi::OsStr::new),
        env_home.map(std::ffi::OsStr::new),
    ) {
        return found;
    }
    (cwd.to_path_buf(), ActivateRepoSource::Cwd)
}

/// The checkout `$AIDA_DEV_REPO` names, for every `aida dev` path that reads
/// it. A `$AIDA_DEV_REPO` that no longer exists (activation from a worktree
/// exports the worktree, which is later removed) gives way to `env_home` —
/// `$AIDA_DEV_HOME_REPO`, the primary checkout recorded at activation — when
/// that still exists. The fallback fires only for a set-but-missing
/// `$AIDA_DEV_REPO`: unset means "no dev checkout" and yields `None`. With
/// nothing to fall back to, the stale path is returned so an error names it.
/// Both are `OsStr` so a non-UTF-8 path is honoured, not silently dropped.
// trace:TASK-2251 | ai:claude
// trace:TASK-2272 | ai:claude
pub(crate) fn choose_env_dev_repo(
    env_repo: Option<&std::ffi::OsStr>,
    env_home: Option<&std::ffi::OsStr>,
) -> Option<(std::path::PathBuf, ActivateRepoSource)> {
    let env_repo = env_repo.filter(|p| !p.is_empty())?;
    if !std::path::Path::new(env_repo).exists() {
        if let Some(home) = env_home.filter(|p| !p.is_empty() && std::path::Path::new(p).exists()) {
            return Some((std::path::PathBuf::from(home), ActivateRepoSource::HomeRepo));
        }
    }
    Some((
        std::path::PathBuf::from(env_repo),
        ActivateRepoSource::EnvRepo,
    ))
}

/// [`choose_env_dev_repo`] over the process env, keeping only a path that
/// exists: what `aida dev build` and `aida dev release` fall back to outside
/// a checkout.
// trace:TASK-2251 | ai:claude
pub(crate) fn env_dev_repo() -> Option<std::path::PathBuf> {
    let env_repo = std::env::var_os("AIDA_DEV_REPO");
    let env_home = std::env::var_os("AIDA_DEV_HOME_REPO");
    choose_env_dev_repo(env_repo.as_deref(), env_home.as_deref())
        .map(|(path, _)| path)
        .filter(|path| path.exists())
}

/// The primary checkout of `repo`: `repo` itself, or — for a linked
/// worktree — the directory holding the shared `.git`. Recorded as
/// `$AIDA_DEV_HOME_REPO` so a later activate can fall back to it once the
/// worktree is gone.
// trace:TASK-2251 | ai:claude
pub(crate) fn primary_checkout_of(repo: &std::path::Path) -> std::path::PathBuf {
    let git_dot = repo.join(".git");
    if git_dot.is_dir() {
        return repo.to_path_buf();
    }
    let primary = std::fs::read_to_string(&git_dot).ok().and_then(|gitfile| {
        let raw = gitfile.trim().strip_prefix("gitdir:")?.trim().to_string();
        let git_dir = repo.join(raw);
        let common = std::fs::read_to_string(git_dir.join("commondir")).ok()?;
        let common = git_dir.join(common.trim()).canonicalize().ok()?;
        common.parent().map(std::path::Path::to_path_buf)
    });
    primary.unwrap_or_else(|| repo.to_path_buf())
}

/// Locate an AIDA repo (see [`choose_activate_repo`] for the order).
/// Returns the canonical path and where it came from.
fn resolve_aida_repo(repo_arg: Option<&str>) -> Result<(std::path::PathBuf, ActivateRepoSource)> {
    let cwd = std::env::current_dir()?;
    let env_repo = std::env::var("AIDA_DEV_REPO").ok();
    let env_home = std::env::var("AIDA_DEV_HOME_REPO").ok();
    let (candidate, src) =
        choose_activate_repo(repo_arg, env_repo.as_deref(), env_home.as_deref(), &cwd);
    // Track WHICH source we used so the error message can be specific about
    // what to fix.
    let source = src.label();

    let canonical = candidate.canonicalize().with_context(|| {
        // trace:TASK-2251 | ai:claude
        let hint = if src == ActivateRepoSource::EnvRepo && !candidate.exists() {
            " — it no longer exists (a removed worktree?); cd into the aida \
             checkout, or pass --repo, and activate again"
        } else {
            ""
        };
        format!(
            "Cannot resolve AIDA repo path ({}): {}{}",
            source,
            candidate.display(),
            hint
        )
    })?;

    if !is_aida_repo(&canonical) {
        // Build a context-specific error. PWD-based failure is most often a
        // shell that hasn't picked up the AIDA_DEV_REPO export yet (the
        // `aida dev shell-init --install` flow writes it to .bashrc but
        // doesn't reload the current shell). Surface that fix prominently.
        let in_bashrc = crate::home_dir()
            .map(|h| h.join(".bashrc"))
            .filter(|p| p.exists())
            .and_then(|p| std::fs::read_to_string(&p).ok())
            .map(|s| s.contains("AIDA_DEV_REPO"))
            .unwrap_or(false);

        let mut msg = format!(
            "Cannot locate the aida repo for activation:\n  \
             - {} ({}) is not a joemooney/aida checkout",
            source,
            canonical.display()
        );
        if source == "PWD" {
            msg.push_str("\n  - $AIDA_DEV_REPO is not set in this shell");
            if in_bashrc {
                msg.push_str(
                    "\n\n\
                     Your ~/.bashrc has the export, but this shell hasn't picked it up yet:\n  \
                       exec bash      (restart bash in place)\n  \
                       source ~/.bashrc",
                );
            } else {
                msg.push_str(
                    "\n\n\
                     One-time setup (from inside the aida repo):\n  \
                       aida dev shell-init --install\n  \
                       exec bash    (or: source ~/.bashrc)",
                );
            }
            msg.push_str(
                "\n\nOr pass it directly:\n  \
                 aida dev activate --repo /path/to/aida",
            );
        } else {
            msg.push_str(&format!(
                "\n\n\
                 Check that {} points at a real aida checkout (must contain a Cargo.toml \
                 with `repository = \"https://github.com/joemooney/aida\"`).",
                source
            ));
        }
        anyhow::bail!("{}", msg);
    }
    Ok((canonical, src))
}

/// Re-exec decision for `aida dev activate` — the pure core.
///
/// The first `dev activate` of a fresh shell runs whatever `aida` the
/// ORIGINAL PATH finds — usually the system-installed binary, possibly months
/// old — because the dev target dir is only prepended BY that activation. An
/// old binary applies its old pin semantics (e.g. auto/freshest-wins picking
/// a stale debug build) and prints its old message format, which a second
/// activate (now the dev binary) silently "corrects". To make a single
/// activate sufficient, the running binary delegates to the repo's own
/// freshest built binary, whose activate semantics are by definition current
/// for the source on disk.
///
/// Inputs are pre-probed by the caller: the canonicalized `<repo>/target`
/// dir, the canonicalized current executable, whether the re-exec guard env
/// is set, and each profile binary's `(path, mtime)` when built. Returns
/// `Some(binary)` when activation should be re-executed via that in-repo
/// binary, `None` to proceed in-process.
// trace:BUG-760 | ai:claude
pub(crate) fn activate_reexec_target(
    repo_target_dir: &std::path::Path,
    current_exe: Option<&std::path::Path>,
    guard_set: bool,
    release: Option<(std::path::PathBuf, std::time::SystemTime)>,
    debug: Option<(std::path::PathBuf, std::time::SystemTime)>,
) -> Option<std::path::PathBuf> {
    if guard_set {
        // A parent activate already delegated to us — never chain.
        return None;
    }
    // Which exe is running? If we can't tell, we can't prove we aren't the
    // in-repo binary already — stay conservative and don't re-exec (worst
    // case is the pre-fix behavior, not a loop).
    let exe = current_exe?;
    if exe.starts_with(repo_target_dir) {
        // Already an in-repo build (either profile): its semantics ARE the
        // repo's. Also covers exe == the chosen target.
        return None;
    }
    // Freshest built binary wins — mtime is the best proxy for "embodies the
    // current activate semantics" without spawning git. An exact tie falls to
    // release, the conventional default. The delegate then applies its own
    // pin/profile selection; this choice only decides WHOSE selector runs.
    match (release, debug) {
        (Some((rp, rm)), Some((dp, dm))) => Some(if dm > rm { dp } else { rp }),
        (Some((rp, _)), None) => Some(rp),
        (None, Some((dp, _))) => Some(dp),
        // Nothing built: let the normal path produce its helpful error.
        (None, None) => None,
    }
}

/// Filesystem/environment probe feeding [`activate_reexec_target`]:
/// resolves the guard env var, the canonicalized current executable, and
/// both profile binaries' mtimes under `<repo>/target/`.
// trace:BUG-760 | ai:claude
fn resolve_activate_reexec(repo: &std::path::Path) -> Option<std::path::PathBuf> {
    let guard_set = std::env::var_os("AIDA_DEV_ACTIVATE_REEXEC").is_some();
    let current_exe = crate::aida_exe_path().canonicalize().ok();
    let probe = |profile: &str| {
        let p = repo.join("target").join(profile).join("aida");
        let mtime = std::fs::metadata(&p).and_then(|m| m.modified()).ok()?;
        Some((p, mtime))
    };
    activate_reexec_target(
        &repo.join("target"),
        current_exe.as_deref(),
        guard_set,
        probe("release"),
        probe("debug"),
    )
}

/// TASK-221: how the binary was picked, for the activate-time banner.
/// Surfaced verbatim so `aida dev status` can show "why this binary."
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum BinarySelectionReason {
    /// User passed `--release` / `--debug` / a positional / the env pin.
    Explicit,
    /// Binary's embedded SHA matches current branch HEAD exactly.
    ShaExactMatch,
    /// Binary's embedded SHA is an ancestor of current branch HEAD
    /// (current is ahead of build — likely fine; would be more so if rebuilt).
    ShaAncestorMatch,
    /// No SHA-matching binary found; fell back to most-recently-built
    /// with a warning printed at activate time.
    RecencyFallback,
    /// Only one binary exists (no choice to make).
    OnlyOne,
}

/// Pick the build directory + profile name for activation, honoring an
/// explicit profile request (debug / release) when given, else preferring
/// the binary whose embedded git SHA matches (or is an ancestor of)
/// current branch HEAD (TASK-221). Recency is the fallback when neither
/// binary's SHA is recognizable on the current branch. Errors when the
/// requested profile isn't built, or when neither exists at all.
pub(crate) fn pick_dev_binary_dir(
    repo: &std::path::Path,
    requested: Option<&str>,
) -> Result<(std::path::PathBuf, &'static str, BinarySelectionReason)> {
    let release = repo.join("target/release/aida");
    let debug = repo.join("target/debug/aida");
    let agent = repo.join("target/agent/aida");
    let release_mtime = std::fs::metadata(&release).and_then(|m| m.modified()).ok();
    let debug_mtime = std::fs::metadata(&debug).and_then(|m| m.modified()).ok();
    let agent_mtime = std::fs::metadata(&agent).and_then(|m| m.modified()).ok();

    if let Some(req) = requested {
        return match req {
            "debug" => {
                if debug_mtime.is_none() {
                    anyhow::bail!(
                        "No debug build at {}.\nRun `cargo build` (debug) first.",
                        debug.display()
                    );
                }
                Ok((
                    repo.join("target/debug"),
                    "debug",
                    BinarySelectionReason::Explicit,
                ))
            }
            "release" => {
                if release_mtime.is_none() {
                    anyhow::bail!(
                        "No release build at {}.\nRun `cargo build --release` first.",
                        release.display()
                    );
                }
                Ok((
                    repo.join("target/release"),
                    "release",
                    BinarySelectionReason::Explicit,
                ))
            }
            "agent" => {
                if agent_mtime.is_none() {
                    anyhow::bail!(
                        "No agent build at {}.\nRun `aida dev build --no-promote` (or `make build-fast`) first.",
                        agent.display()
                    );
                }
                Ok((
                    repo.join("target/agent"),
                    "agent",
                    BinarySelectionReason::Explicit,
                ))
            }
            other => anyhow::bail!(
                "unknown profile '{}': expected debug, release, or agent",
                other
            ),
        };
    }

    let (release_cand, debug_cand, agent_cand) = dev_build_candidates(repo);
    match auto_select_dev_profile(release_cand, debug_cand, agent_cand) {
        Some((DevProfile::Release, reason)) => Ok((repo.join("target/release"), "release", reason)),
        Some((DevProfile::Debug, reason)) => Ok((repo.join("target/debug"), "debug", reason)),
        Some((DevProfile::Agent, reason)) => Ok((repo.join("target/agent"), "agent", reason)),
        None => anyhow::bail!(
            "No aida binary found at {}, {}, or {}.\n\
             Run `aida dev build --no-promote` (or `cargo build`) first.",
            release.display(),
            debug.display(),
            agent.display()
        ),
    }
}
/// True when the inactive-side build at `<repo>/target/<other>/aida` is
/// newer than the active-side build at `<repo>/target/<active>/aida`.
/// Used for the stale-build warning + PS1 marker.
// trace:FR-1-068 | ai:claude
fn alternate_build_is_newer(repo: &std::path::Path, active: &str) -> bool {
    let active_mtime = std::fs::metadata(repo.join(format!("target/{}/aida", active)))
        .and_then(|m| m.modified())
        .ok();
    let a_mtime = match active_mtime {
        Some(m) => m,
        None => return false,
    };

    for other in &["release", "debug", "agent"] {
        if *other == active {
            continue;
        }
        if let Ok(m) = std::fs::metadata(repo.join(format!("target/{}/aida", other))) {
            if let Ok(mod_time) = m.modified() {
                if mod_time > a_mtime {
                    return true;
                }
            }
        }
    }
    false
}

/// Which build profile auto-selection chose.
// trace:BUG-643 | ai:claude
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum DevProfile {
    Release,
    Debug,
    Agent,
}

impl DevProfile {
    fn as_str(self) -> &'static str {
        match self {
            DevProfile::Release => "release",
            DevProfile::Debug => "debug",
            DevProfile::Agent => "agent",
        }
    }
}

/// A built binary candidate for auto-selection: its file mtime plus how its
/// embedded SHA relates to current HEAD.
// trace:BUG-643 | ai:claude
#[derive(Debug, Clone, Copy)]
pub(crate) struct DevBuildCandidate {
    pub mtime: std::time::SystemTime,
    pub sha: ShaMatch,
}

/// Rank a SHA verdict for auto-selection. An exact match to HEAD is the
/// strongest signal the binary reflects the source on disk, an ancestor is
/// weaker, and anything else (diverged / unknown) is recency-only.
// trace:BUG-643 | ai:claude
fn sha_rank(m: ShaMatch) -> u8 {
    match m {
        ShaMatch::Exact => 2,
        ShaMatch::Ancestor => 1,
        ShaMatch::Unrelated | ShaMatch::Unknown => 0,
    }
}

/// Pure auto-mode (`pin == auto`) build picker (BUG-643). Given each profile's
/// `{mtime, sha-verdict}`, RE-PICK the freshest SHA-matched binary on every
/// call so a fresh `aida dev activate` flips to a newer build instead of
/// staying sticky on whichever build happens to be active.
///
/// Ordering:
///   1. higher SHA rank wins (exact > ancestor > diverged/unknown) — the
///      TASK-221 invariant that a HEAD-matching binary beats a stale one;
///   2. within the same rank, the freshest (highest mtime) wins — this is
///      what makes a just-rebuilt debug flip in over an older release;
///   3. an exact mtime tie falls to release (the conventional default).
///
/// The selection reason is derived from the WINNER's own SHA verdict so the
/// `dev activate` chip stays truthful. Returns `None` only when neither build
/// exists.
// trace:BUG-643 | ai:claude
pub(crate) fn auto_select_dev_profile(
    release: Option<DevBuildCandidate>,
    debug: Option<DevBuildCandidate>,
    agent: Option<DevBuildCandidate>,
) -> Option<(DevProfile, BinarySelectionReason)> {
    let mut candidates = Vec::new();
    if let Some(r) = release {
        candidates.push((DevProfile::Release, r));
    }
    if let Some(d) = debug {
        candidates.push((DevProfile::Debug, d));
    }
    if let Some(a) = agent {
        candidates.push((DevProfile::Agent, a));
    }

    if candidates.is_empty() {
        return None;
    }
    if candidates.len() == 1 {
        return Some((candidates[0].0, BinarySelectionReason::OnlyOne));
    }

    candidates.sort_by(|(p1, c1), (p2, c2)| {
        let r1 = sha_rank(c1.sha);
        let r2 = sha_rank(c2.sha);
        r2.cmp(&r1)
            .then_with(|| c2.mtime.cmp(&c1.mtime))
            .then_with(|| match (p1, p2) {
                (DevProfile::Agent, _) => std::cmp::Ordering::Less,
                (_, DevProfile::Agent) => std::cmp::Ordering::Greater,
                (DevProfile::Release, _) => std::cmp::Ordering::Less,
                (_, DevProfile::Release) => std::cmp::Ordering::Greater,
                _ => std::cmp::Ordering::Equal,
            })
    });
    let (pick, winner) = candidates[0];
    let reason = match winner.sha {
        ShaMatch::Exact => BinarySelectionReason::ShaExactMatch,
        ShaMatch::Ancestor => BinarySelectionReason::ShaAncestorMatch,
        ShaMatch::Unrelated | ShaMatch::Unknown => BinarySelectionReason::RecencyFallback,
    };
    Some((pick, reason))
}

/// Probe `<repo>/target/{release,debug}/aida`: file mtime + embedded-SHA
/// verdict vs current HEAD, packaged for [`auto_select_dev_profile`]. Shared
/// by `pick_dev_binary_dir`'s auto branch and `dev status`'s flip advice so
/// the two always agree on what auto would pick.
// trace:BUG-643 | ai:claude
fn dev_build_candidates(
    repo: &std::path::Path,
) -> (
    Option<DevBuildCandidate>,
    Option<DevBuildCandidate>,
    Option<DevBuildCandidate>,
) {
    let release = repo.join("target/release/aida");
    let debug = repo.join("target/debug/aida");
    let agent = repo.join("target/agent/aida");
    let release_mtime = std::fs::metadata(&release).and_then(|m| m.modified()).ok();
    let debug_mtime = std::fs::metadata(&debug).and_then(|m| m.modified()).ok();
    let agent_mtime = std::fs::metadata(&agent).and_then(|m| m.modified()).ok();
    let head_sha = current_branch_head_sha(repo);
    let verdict = |mtime: Option<std::time::SystemTime>, bin: &std::path::Path| {
        mtime.map(|m| {
            let sha = binary_embedded_sha(bin);
            let verdict = head_sha
                .as_ref()
                .zip(sha.as_ref())
                .map(|(h, s)| classify_sha_match(repo, s, h))
                .unwrap_or(ShaMatch::Unknown);
            DevBuildCandidate {
                mtime: m,
                sha: verdict,
            }
        })
    };
    (
        verdict(release_mtime, &release),
        verdict(debug_mtime, &debug),
        verdict(agent_mtime, &agent),
    )
}

/// Resolve the effective activation request from the CLI request and the
/// sticky env pin. Bare activation (no CLI request, no pin) defaults to the
/// release profile — the daily-driver build — rather than auto freshest-wins;
/// `auto` (positional or --auto) is the explicit, sticky opt-in to
/// freshest-SHA-matched-wins selection. Returns the request to feed
/// `pick_dev_binary_dir` (`None` = auto-select) plus whether the release
/// default was applied (no explicit request anywhere).
// trace:TASK-1158 | ai:claude
pub(crate) fn resolve_activation_request<'a>(
    cli_request: Option<&'a str>,
    env_pin: Option<&'a str>,
) -> (Option<&'a str>, bool) {
    match cli_request.or(env_pin) {
        Some("auto") => (None, false),
        Some(p) => (Some(p), false),
        None => (Some("release"), true),
    }
}

/// What `aida dev activate auto` (the freshest-wins pin) would select for `repo` right
/// now — used by `aida dev status` to give accurate flip advice instead of
/// promising a re-run will flip when it would not. Returns the profile name
/// ("debug"/"release"), or None if no build exists.
// trace:BUG-643 | ai:claude
fn auto_pick_profile_name(repo: &std::path::Path) -> Option<&'static str> {
    let (release_cand, debug_cand, agent_cand) = dev_build_candidates(repo);
    auto_select_dev_profile(release_cand, debug_cand, agent_cand).map(|(p, _)| p.as_str())
}

fn sha_prefix_match(a: &str, b: &str) -> bool {
    if a == "unknown" || b == "unknown" || a.is_empty() || b.is_empty() {
        return false;
    }
    let a = a.to_ascii_lowercase();
    let b = b.to_ascii_lowercase();
    a.starts_with(&b) || b.starts_with(&a)
}

/// Cheap HEAD resolver for prompt-time use. Avoids spawning `git` by reading
/// `.git/HEAD` and the referenced loose ref directly. Linked worktree gitfiles
/// are supported; packed refs intentionally fall back to `None` so the prompt
/// goes quiet rather than doing expensive work.
// trace:TASK-1157 | ai:codex
pub(crate) fn current_branch_head_sha_direct(repo: &std::path::Path) -> Option<String> {
    let git_dot = repo.join(".git");
    let git_dir = if git_dot.is_dir() {
        git_dot
    } else {
        let gitfile = std::fs::read_to_string(&git_dot).ok()?;
        let raw = gitfile.trim().strip_prefix("gitdir:")?.trim();
        let path = std::path::PathBuf::from(raw);
        if path.is_absolute() {
            path
        } else {
            repo.join(path)
        }
    };
    let common_dir = std::fs::read_to_string(git_dir.join("commondir"))
        .ok()
        .map(|s| {
            let path = std::path::PathBuf::from(s.trim());
            if path.is_absolute() {
                path
            } else {
                git_dir.join(path)
            }
        })
        .unwrap_or_else(|| git_dir.clone());
    let head = std::fs::read_to_string(git_dir.join("HEAD")).ok()?;
    let head = head.trim();
    if let Some(reference) = head.strip_prefix("ref: ") {
        let reference = reference.trim();
        if !reference
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '/' | '-' | '_' | '.'))
        {
            return None;
        }
        return std::fs::read_to_string(git_dir.join(reference))
            .or_else(|_| std::fs::read_to_string(common_dir.join(reference)))
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());
    }
    Some(head.to_string()).filter(|s| !s.is_empty())
}

/// Compact prompt token:
/// - empty: active binary matches HEAD
/// - ⇄: another built profile matches HEAD, so `aida dev activate` can flip
/// - ↻: no known build matches HEAD, so rebuild
// trace:TASK-1157 | ai:codex
pub(crate) fn ps1_staleness_token(
    active_sha: &str,
    head_sha: Option<&str>,
    other_sha: Option<&str>,
) -> &'static str {
    let Some(head_sha) = head_sha else {
        return "";
    };
    if sha_prefix_match(active_sha, head_sha) {
        ""
    } else if other_sha
        .map(|s| sha_prefix_match(s, head_sha))
        .unwrap_or(false)
    {
        "⇄"
    } else {
        "↻"
    }
}

/// One-line explanation of the prompt marker `aida dev activate` just installed.
///
/// `aida dev activate` puts a marker in the shell prompt and, before this,
/// never said what it meant. The legend does exist — `aida dev status` prints
/// it — but nothing connected the glyph in front of you to the command that
/// explains it, so the first encounter was a guess.
///
/// Deliberately NOT a generic legend: it names the marker actually being shown
/// and the remedy for that one, so the line is actionable rather than a lookup
/// table. Empty marker returns `None` — a current build has nothing to explain,
/// and activate must stay quiet in the common case.
///
/// Pure so the wording is testable without a repository or a shell.
// trace:TASK-1180 | ai:claude
pub(crate) fn activate_marker_hint(marker: &str, other_profile: Option<&str>) -> Option<String> {
    match marker {
        "⇄" => {
            // Only reachable when the OTHER profile matched HEAD, so it is
            // present; fall back to the bare verb rather than printing
            // "activate None" if that ever stops holding.
            let switch = match other_profile {
                Some(p) => format!("`aida dev activate {p}`"),
                None => "`aida dev activate`".to_string(),
            };
            Some(format!(
                "prompt marker ⇄ — this build is behind HEAD, but the {} build matches; {} to switch (no rebuild)",
                other_profile.unwrap_or("other"),
                switch
            ))
        }
        "↻" => {
            Some("prompt marker ↻ — no build matches HEAD; `aida dev build` to rebuild".to_string())
        }
        _ => None,
    }
}

fn handle_dev_ps1() -> Result<()> {
    let repo = match std::env::var("AIDA_DEV_REPO") {
        Ok(p) => std::path::PathBuf::from(p),
        Err(_) => return Ok(()),
    };
    let active_profile = std::env::var("AIDA_DEV_PROFILE").unwrap_or_default();
    let pinned_binary = std::env::var("AIDA_DEV_BIN")
        .ok()
        .map(|dir| std::path::PathBuf::from(dir).join("aida"));
    if classify_dev_activation(
        true,
        pinned_binary.as_deref(),
        resolve_aida_on_path().as_deref(),
    ) == DevActivationState::Missing
    {
        print!("!");
        return Ok(());
    }
    let other_profile = match active_profile.as_str() {
        "debug" => Some("release"),
        "release" => Some("debug"),
        _ => None,
    };
    let head = current_branch_head_sha_direct(&repo);
    if ps1_staleness_token(build_git_sha(), head.as_deref(), None).is_empty() {
        return Ok(());
    }
    let other_sha = other_profile
        .map(|p| repo.join(format!("target/{}/aida", p)))
        .filter(|p| p.exists())
        .and_then(|p| binary_embedded_sha(&p));

    print!(
        "{}",
        ps1_staleness_token(build_git_sha(), head.as_deref(), other_sha.as_deref())
    );
    Ok(())
}

/// One line naming the build `aida dev activate` picked, why that profile,
/// and why that checkout — including when it overrode `$AIDA_DEV_REPO`.
// trace:BUG-2210 | ai:claude
pub(crate) fn activate_choice_note(
    profile: &str,
    bin_dir: &std::path::Path,
    reason: &BinarySelectionReason,
    defaulted: bool,
    repo: &std::path::Path,
    source: ActivateRepoSource,
    env_repo: Option<&str>,
) -> String {
    let why_build = match reason {
        BinarySelectionReason::Explicit if defaulted => "the default profile",
        BinarySelectionReason::Explicit => "the profile you asked for",
        BinarySelectionReason::ShaExactMatch => "its commit matches HEAD",
        BinarySelectionReason::ShaAncestorMatch => "its commit is an ancestor of HEAD",
        BinarySelectionReason::RecencyFallback => "the newest build (none matches HEAD)",
        BinarySelectionReason::OnlyOne => "the only build in this checkout",
    };
    let why_repo = match source {
        ActivateRepoSource::Flag => "named by --repo".to_string(),
        ActivateRepoSource::Enclosing => {
            let overridden = env_repo
                .filter(|e| !e.is_empty())
                .map(std::path::PathBuf::from)
                .filter(|e| e.canonicalize().unwrap_or_else(|_| e.clone()) != repo);
            match overridden {
                Some(e) => format!(
                    "the checkout you are in, not $AIDA_DEV_REPO ({})",
                    e.display()
                ),
                None => "the checkout you are in".to_string(),
            }
        }
        ActivateRepoSource::EnvRepo => "from $AIDA_DEV_REPO".to_string(),
        // trace:TASK-2251 | ai:claude
        ActivateRepoSource::HomeRepo => format!(
            "the primary checkout; $AIDA_DEV_REPO ({}) no longer exists",
            env_repo.unwrap_or("?")
        ),
        ActivateRepoSource::Cwd => "the current directory".to_string(),
    };
    format!(
        "dev activate: picked the {profile} build at {} ({why_build}); checkout {} ({why_repo})",
        bin_dir.display(),
        repo.display(),
    )
    .replace(['\n', '\r'], " ")
}

fn handle_dev_activate(
    repo_arg: Option<&str>,
    profile_pos: Option<&str>,
    debug_flag: bool,
    release_flag: bool,
    auto_flag: bool,
) -> Result<()> {
    let (repo, repo_source) = resolve_aida_repo(repo_arg)?;

    // The first activate of a fresh shell executes the INSTALLED aida (PATH
    // is only prepended by the activation itself), so an old binary's pin
    // semantics could drive it. Delegate to the repo's own freshest built
    // binary so a single activate always yields the in-repo semantics and
    // message — no second activate needed. The child carries a guard env so
    // delegation never chains. trace:BUG-760 | ai:claude
    if let Some(dev_bin) = resolve_activate_reexec(&repo) {
        // stderr: visible to the user, invisible to the eval'd stdout.
        eprintln!(
            "# dev activate: delegating to the in-repo build at {}",
            dev_bin.display()
        );
        match std::process::Command::new(&dev_bin)
            .args(std::env::args_os().skip(1))
            .env("AIDA_DEV_ACTIVATE_REEXEC", "1")
            .status_retrying_etxtbsy()
        {
            Ok(status) => std::process::exit(status.code().unwrap_or(1)),
            Err(e) => {
                // A half-built or unrunnable target binary must not brick
                // activation — fall through to this binary's own selector.
                eprintln!(
                    "{} could not run {}: {}; activating with the current binary instead.",
                    "Warning:".yellow().bold(),
                    dev_bin.display(),
                    e
                );
            }
        }
    }

    // Resolve the explicit-profile request from any of: positional `profile`,
    // --debug / --release / --auto flags, or an existing AIDA_DEV_PROFILE_PIN.
    // Precedence: explicit CLI request beats the env-var pin. `auto` is
    // itself a sticky pin value (the freshest-wins opt-in); with no request
    // and no pin, the release profile is the default.
    // trace:FR-1-068 trace:TASK-1158 | ai:claude
    let cli_request: Option<&str> = match (profile_pos, debug_flag, release_flag, auto_flag) {
        (Some("debug"), _, _, _) => Some("debug"),
        (Some("release"), _, _, _) => Some("release"),
        (Some("auto"), _, _, _) => Some("auto"),
        (_, true, _, _) => Some("debug"),
        (_, _, true, _) => Some("release"),
        (_, _, _, true) => Some("auto"),
        _ => None,
    };
    let env_pin = std::env::var("AIDA_DEV_PROFILE_PIN").ok();
    let (effective_request, defaulted) =
        resolve_activation_request(cli_request, env_pin.as_deref().filter(|s| !s.is_empty()));

    let (bin_dir, profile, reason) = pick_dev_binary_dir(&repo, effective_request)?;
    let stale = alternate_build_is_newer(&repo, profile);
    // Always say which build was picked and why — on stderr, since stdout is
    // eval'd and its `#` header never reaches anyone. trace:BUG-2210 | ai:claude
    eprintln!(
        "# {}",
        activate_choice_note(
            profile,
            &bin_dir,
            &reason,
            defaulted,
            &repo,
            repo_source,
            std::env::var("AIDA_DEV_REPO").ok().as_deref(),
        )
    );
    let ps1_marker = if stale { "*" } else { "" };

    // TASK-221: when the chosen binary doesn't match current HEAD by SHA,
    // surface a warning so the user knows in advance that aida commands
    // may behave as the binary's compile-time source, not the source on
    // disk. Print to stderr so the eval-friendly stdout shell code is
    // untouched. trace:TASK-221 | ai:claude
    if reason == BinarySelectionReason::RecencyFallback {
        let head = current_branch_head_sha(&repo);
        let bin_sha = binary_embedded_sha(&bin_dir.join("aida"));
        eprintln!(
            "{} active aida binary SHA {} does not match current HEAD {}; \
             expect parse failures or stale behavior if source diverged.",
            "Warning:".yellow().bold(),
            bin_sha.as_deref().unwrap_or("?"),
            head.as_deref().unwrap_or("?"),
        );
        eprintln!("  Recommended: `cargo build --release` (or `cargo build`) to refresh.",);
    }

    // Quote-safety: paths shouldn't contain double-quotes in practice;
    // single-quote everything we emit so shell evaluation is safe.
    let reason_chip = match reason {
        // trace:TASK-1158 | ai:claude — bare activate lands here via the
        // release default; label it as such, not as an explicit request.
        BinarySelectionReason::Explicit if defaulted => " (default profile)",
        BinarySelectionReason::Explicit => " (explicit)",
        BinarySelectionReason::ShaExactMatch => " (SHA matches HEAD)",
        BinarySelectionReason::ShaAncestorMatch => " (SHA is HEAD ancestor)",
        BinarySelectionReason::RecencyFallback => " (recency fallback)",
        BinarySelectionReason::OnlyOne => "",
    };
    // trace:TASK-1171 | ai:claude — from here to the end of the function,
    // stdout is shell code the wrapper evals; mark it as such.
    let _eval = crate::shell_eval::EvalBlock::open();
    // Paths are quoted (or kept to one comment line) in this eval'd block.
    // trace:BUG-1624 | ai:claude
    println!(
        "# aida dev activate — using {} build at {}{}{}",
        profile,
        bin_dir.display().to_string().replace(['\n', '\r'], " "),
        if stale {
            "  (alternate build is newer)"
        } else {
            ""
        },
        reason_chip,
    );
    // TASK-1180: say what the prompt marker we are about to install means.
    // stderr, because stdout is captured and eval'd by the `aida()` wrapper —
    // which is exactly why the `#` header above never reached anyone.
    {
        let other_profile = match profile {
            "debug" => Some("release"),
            "release" => Some("debug"),
            _ => None,
        };
        let active_sha = binary_embedded_sha(&bin_dir.join("aida"));
        let head = current_branch_head_sha_direct(&repo);
        let other_sha = other_profile
            .map(|p| repo.join(format!("target/{p}/aida")))
            .filter(|p| p.exists())
            .and_then(|p| binary_embedded_sha(&p));
        let marker = ps1_staleness_token(
            active_sha.as_deref().unwrap_or(""),
            head.as_deref(),
            other_sha.as_deref(),
        );
        if let Some(hint) = activate_marker_hint(marker, other_profile) {
            eprintln!("# {hint}");
        }
    }

    println!(
        "export AIDA_DEV_REPO='{}'",
        crate::sh_single_quote(&repo.display().to_string())
    );
    // A worktree's path goes stale once the worktree is removed; record its
    // primary checkout so the next activate can fall back to it.
    // trace:TASK-2251 | ai:claude
    println!(
        "export AIDA_DEV_HOME_REPO='{}'",
        crate::sh_single_quote(&primary_checkout_of(&repo).display().to_string())
    );
    println!(
        "export AIDA_DEV_BIN='{}'",
        crate::sh_single_quote(&bin_dir.display().to_string())
    );
    println!("export AIDA_DEV_PROFILE='{}'", profile);
    println!("export AIDA_DEV_ACTIVE=1");

    // Persist the pin across re-activations. Two cases:
    //   - explicit CLI request (debug / release / auto) → set the pin to
    //     that value; `auto` is stored as a pin so the freshest-wins
    //     opt-in survives re-activation
    //   - no CLI request → leave the existing pin alone (sticky)
    // trace:TASK-1158 | ai:claude
    if let Some(pin) = cli_request {
        println!("export AIDA_DEV_PROFILE_PIN='{}'", pin);
    }

    println!("if [ -z \"${{AIDA_DEV_PREV_PATH+x}}\" ]; then");
    println!("    export AIDA_DEV_PREV_PATH=\"$PATH\"");
    println!("fi");
    println!(
        "export PATH='{}':\"$PATH\"",
        crate::sh_single_quote(&bin_dir.display().to_string())
    );
    // TASK-19: splice-in semantics for PS1 instead of save/restore. We
    // record the literal prefix we're prepending in AIDA_DEV_PS1_PREFIX
    // so deactivate can strip exactly the same string regardless of what
    // else (e.g., `aida role enter`) has touched PS1 in between.
    // trace:TASK-19 | ai:claude
    //
    // BUG-70: strip ALL existing `(aida-PROFILE) ` prefixes before
    // prepending the new one. Repeated `aida dev activate` (or switching
    // debug ↔ release without a deactivate in between) would otherwise
    // stack multiple prefixes like "(aida-debug) (aida-debug) joe@…".
    // Mirrors BUG-60's loop for role-enter PS1 hygiene. The strip is
    // pattern-based (any `(aida-WORD) ` token, with optional trailing
    // `*` for the stale-marker variant) so stale prefixes from prior
    // sessions / lost env vars are cleaned up too. trace:BUG-70 | ai:claude
    let ps1_prefix = format!("(aida-{}{}) ", profile, ps1_marker);
    println!("if [ -n \"${{PS1+x}}\" ]; then");
    println!("    while case \"$PS1\" in *'(aida-'*') '*) true;; *) false;; esac; do");
    println!("        _aida_old_ps1=\"$PS1\"");
    println!("        _aida_after=\"${{PS1#*'(aida-'}}\"");
    println!("        _aida_tag=\"${{_aida_after%%') '*}}\"");
    println!("        PS1=\"${{PS1//'(aida-'$_aida_tag') '/}}\"");
    println!("        [ \"$PS1\" = \"$_aida_old_ps1\" ] && break");
    println!("    done");
    println!("    unset _aida_old_ps1 _aida_after _aida_tag");
    println!("    export AIDA_DEV_PS1_PREFIX='{}'", ps1_prefix);
    println!("    export PS1=\"$AIDA_DEV_PS1_PREFIX$PS1\"");
    println!("fi");

    // trace:TASK-1158 | ai:claude
    let pin_note = match cli_request {
        Some("auto") => ", pinned to auto (freshest-wins)".to_string(),
        Some(p) => format!(", pinned to {}", p),
        None if defaulted => ", default profile".to_string(),
        None => String::new(),
    };
    let stale_note = if stale {
        format!(
            " {} alternate build is newer — run `aida dev status` for details",
            crate::glyph(crate::glyphs::Glyph::Warning)
        )
    } else {
        String::new()
    };
    println!(
        "echo '{} aida dev activated ({} build at {}{}){}'",
        crate::glyph(crate::glyphs::Glyph::Check),
        profile,
        // Inside the eval'd single-quoted echo. trace:BUG-1624 | ai:claude
        crate::sh_single_quote(&bin_dir.display().to_string()),
        pin_note,
        stale_note
    );
    Ok(())
}

/// Refuse replacing the binary pinned by a live wave, or
/// park on the event stream until that wave emits QueueDrained.
// trace:TASK-1285 | ai:codex
pub(crate) fn guard_binary_change(
    repo: &std::path::Path,
    target: &std::path::Path,
    after_wave: bool,
) -> Result<()> {
    let main_root = crate::find_main_worktree_root().unwrap_or_else(|_| repo.to_path_buf());
    let Some(lock) = crate::drain_lock::read_pid_live_lock(&main_root) else {
        return Ok(());
    };
    let target = target
        .canonicalize()
        .unwrap_or_else(|_| target.to_path_buf());
    let pinned = std::path::PathBuf::from(&lock.binary_path)
        .canonicalize()
        .unwrap_or_else(|_| std::path::PathBuf::from(&lock.binary_path));
    if !binary_change_conflicts(&pinned, &target) {
        return Ok(());
    }
    let wave = if lock.wave_id.is_empty() {
        format!("pid-{}", lock.pid)
    } else {
        lock.wave_id.clone()
    };
    if !after_wave {
        anyhow::bail!("refusing to replace the binary pinned by live wave {wave} (pid {}); retry with --after-wave", lock.pid);
    }
    eprintln!("Waiting for live wave {wave} to emit QueueDrained before rebuilding…");
    crate::event_wait::wait_for_queue_drained(&main_root, &wave)?;
    Ok(())
}

fn binary_change_conflicts(pinned: &std::path::Path, target: &std::path::Path) -> bool {
    pinned == target
}

fn handle_dev_build_guard(profile: &str, after_wave: bool) -> Result<()> {
    let (repo, _) = resolve_aida_repo(None)?;
    guard_binary_change(
        &repo,
        &repo.join("target").join(profile).join("aida"),
        after_wave,
    )
}

#[cfg(test)]
mod task_1285_tests {
    use super::*;

    #[test]
    fn rebuild_refusal_decision_only_blocks_the_pinned_binary() {
        let pinned = std::path::Path::new("/repo/target/release/aida");
        assert!(binary_change_conflicts(pinned, pinned));
        assert!(!binary_change_conflicts(
            pinned,
            std::path::Path::new("/repo/target/debug/aida"),
        ));
    }
}

fn handle_dev_deactivate() -> Result<()> {
    // trace:TASK-1171 | ai:claude
    let _eval = crate::shell_eval::EvalBlock::open();
    println!("# aida dev deactivate — restoring PATH and splicing dev prefix out of PS1");
    println!("if [ -n \"${{AIDA_DEV_PREV_PATH+x}}\" ]; then");
    println!("    export PATH=\"$AIDA_DEV_PREV_PATH\"");
    println!("    unset AIDA_DEV_PREV_PATH");
    println!("fi");
    // TASK-19: splice-out semantics. Strip exactly the prefix we recorded
    // at activate time so any other PS1 modifiers added in between (role
    // prefix, virtualenv name, etc.) are preserved on deactivate.
    // trace:TASK-19 | ai:claude
    println!("if [ -n \"${{AIDA_DEV_PS1_PREFIX+x}}\" ] && [ -n \"${{PS1+x}}\" ]; then");
    println!("    PS1=\"${{PS1/$AIDA_DEV_PS1_PREFIX/}}\"");
    println!("    unset AIDA_DEV_PS1_PREFIX");
    println!("fi");
    // Clean up the legacy save/restore env var if any prior session set it.
    println!("unset AIDA_DEV_PREV_PS1");
    println!(
        "unset AIDA_DEV_REPO AIDA_DEV_HOME_REPO AIDA_DEV_BIN AIDA_DEV_PROFILE AIDA_DEV_ACTIVE AIDA_DEV_PROFILE_PIN"
    );
    println!(
        "echo '{} aida dev deactivated'",
        crate::glyph(crate::glyphs::Glyph::Check)
    );
    Ok(())
}

fn handle_dev_status() -> Result<()> {
    // trace:BUG-2728 | ai:codex
    if crate::BUILD_GIT_DIRTY == "1" {
        println!("Running build changes: {}", env!("AIDA_BUILD_GIT_STATUS"));
    }
    let active = std::env::var("AIDA_DEV_ACTIVE").is_ok();
    let pinned_binary = std::env::var("AIDA_DEV_BIN")
        .ok()
        .map(|dir| std::path::PathBuf::from(dir).join("aida"));
    let resolved_binary = resolve_aida_on_path();
    let activation =
        classify_dev_activation(active, pinned_binary.as_deref(), resolved_binary.as_deref());
    // trace:STORY-1646 | ai:claude — live / prev / latest-built SHAs first.
    crate::dev_build::print_live_status();
    // trace:TASK-1285 | ai:codex
    if let Ok(root) = crate::find_main_worktree_root() {
        if let Some(lock) = crate::drain_lock::read_pid_live_lock(&root) {
            println!("Live wave:    {} (pid {})", wave_label(&lock), lock.pid);
            println!(
                "Wave binary:  {} @ {}",
                short_sha(&lock.binary_sha),
                format_binary_mtime(lock.binary_mtime_secs)
            );
        }
    }
    println!(
        "Activation:   {}",
        match activation {
            DevActivationState::Active => "ACTIVE".green().to_string(),
            DevActivationState::Missing => "ACTIVATED BUT MISSING".red().bold().to_string(),
            DevActivationState::PathMismatch => {
                "ACTIVATED BUT NOT IN USE".yellow().bold().to_string()
            }
            DevActivationState::Inactive => {
                // trace:TASK-667 — wrapper-correct activate form.
                format!(
                    "(not active — `{}` to enable)",
                    eval_subcommand_hint("dev activate")
                )
                .yellow()
                .to_string()
            }
        }
    );
    if activation == DevActivationState::Missing {
        println!("Recommended:  rebuild the pinned dev binary with `aida dev build --no-promote`");
    }
    if active {
        if let Ok(p) = std::env::var("AIDA_DEV_REPO") {
            println!("Repo:         {}", p);
        }
        if let Ok(b) = std::env::var("AIDA_DEV_BIN") {
            println!("Binary dir:   {}", b);
            let aida_path = std::path::PathBuf::from(&b).join("aida");
            if let Ok(meta) = std::fs::metadata(&aida_path) {
                if let Ok(modified) = meta.modified() {
                    if let Ok(d) = modified.duration_since(std::time::UNIX_EPOCH) {
                        let dt =
                            chrono::DateTime::<chrono::Utc>::from_timestamp(d.as_secs() as i64, 0)
                                .map(|t| t.to_rfc3339())
                                .unwrap_or_else(|| "?".into());
                        println!("Built at:     {}", dt);
                    }
                }
            }
        }
        if let Ok(p) = std::env::var("AIDA_DEV_PROFILE") {
            println!("Build profile: {}", p);
        }
        // TASK-221: compare active binary's embedded SHA to current HEAD.
        // Surfaces the same classification `dev activate` used; reads as
        // "is this binary in sync with the source tree right now?"
        // trace:TASK-221 | ai:claude
        if let (Ok(bin_dir), Ok(repo)) = (
            std::env::var("AIDA_DEV_BIN"),
            std::env::var("AIDA_DEV_REPO"),
        ) {
            let aida_path = std::path::PathBuf::from(&bin_dir).join("aida");
            let repo_path = std::path::PathBuf::from(&repo);
            let head = current_branch_head_sha(&repo_path);
            let bin_sha = binary_embedded_sha(&aida_path);
            if let (Some(h), Some(b)) = (head.as_deref(), bin_sha.as_deref()) {
                let kind = classify_sha_match(&repo_path, b, h);
                let label = match kind {
                    ShaMatch::Exact => "exact match".green().to_string(),
                    ShaMatch::Ancestor => "ancestor of HEAD".cyan().to_string(),
                    ShaMatch::Unrelated => "DIVERGED from HEAD".red().bold().to_string(),
                    ShaMatch::Unknown => "(git unavailable)".dimmed().to_string(),
                };
                let bin_short = b.get(..b.len().min(8)).unwrap_or(b);
                let head_short = h.get(..h.len().min(8)).unwrap_or(h);
                println!(
                    "Binary SHA:   {} → HEAD {}  [{}]",
                    bin_short, head_short, label
                );
                // TASK-188: a behind-HEAD dev binary also gets a stderr line so
                // it survives `aida dev status > file` / piping.
                // trace:TASK-188 | ai:claude
                if matches!(kind, ShaMatch::Ancestor) {
                    eprintln!(
                        "{} your dev aida binary (build {}) is behind HEAD ({}) — run `aida dev build`",
                        crate::glyph(crate::glyphs::Glyph::Warning).yellow().bold(),
                        bin_short,
                        head_short
                    );
                }
                if matches!(kind, ShaMatch::Unrelated) {
                    println!(
                        "      {}: rebuild with `cargo build --release` (or `cargo build`)",
                        "Recommended".yellow().bold()
                    );
                }
            }
        }
        // trace:TASK-1158 | ai:claude — no pin now means the release
        // default, not freshest-wins; `auto` is a real pin value.
        match std::env::var("AIDA_DEV_PROFILE_PIN") {
            Ok(pin) if pin == "auto" => {
                println!(
                    "Pin:          auto (freshest of debug/release wins on `aida dev activate`)"
                );
            }
            Ok(pin) if !pin.is_empty() => {
                println!("Pin:          {} (sticky across re-activations)", pin);
            }
            _ => {
                println!(
                    "Pin:          {} (default — bare `aida dev activate` picks the release build; `aida dev activate auto` opts into freshest-wins)",
                    "release".dimmed()
                );
            }
        }
    }

    // Stale-build warning: when we know the active repo + profile, compare
    // the inactive-side build's mtime. If newer, surface — re-running
    // `aida dev activate` would silently flip you to the alternate.
    // trace:FR-1-068 | ai:claude
    if active {
        let repo = std::env::var("AIDA_DEV_REPO").ok();
        let profile = std::env::var("AIDA_DEV_PROFILE").ok();
        if let (Some(repo), Some(profile)) = (repo, profile) {
            let repo_path = std::path::PathBuf::from(&repo);
            if alternate_build_is_newer(&repo_path, &profile) {
                let other = if profile == "debug" {
                    "release"
                } else {
                    "debug"
                };
                println!();
                println!(
                    "{}: the {} build is newer than the active {} build.",
                    "WARN".yellow().bold(),
                    other.bold(),
                    profile.bold()
                );
                // trace:TASK-1158 | ai:claude — three pin states: an
                // explicit profile pin, the sticky `auto` pin (freshest-
                // wins opt-in), or no pin (the release default).
                let pin = std::env::var("AIDA_DEV_PROFILE_PIN")
                    .ok()
                    .filter(|p| !p.is_empty());
                match pin.as_deref() {
                    Some("auto") => {
                        // BUG-643: only promise a plain re-run flips when auto-select
                        // ACTUALLY would. A newer-by-mtime alternate that is a weaker
                        // SHA match (e.g. ancestor vs the active exact match) is NOT
                        // auto-picked, so the old "Re-run to flip" advice was false —
                        // point at the explicit override in that case instead.
                        match auto_pick_profile_name(&repo_path) {
                            Some(pick) if pick != profile => {
                                println!(
                                    "      Re-run `aida dev activate` to flip to {}, or pin with",
                                    pick
                                );
                                println!(
                                    "      `aida dev activate {}` to keep working on {}.",
                                    profile, profile
                                );
                            }
                            _ => {
                                println!(
                                    "      Auto-select keeps {} (it matches HEAD more closely).",
                                    profile
                                );
                                println!(
                                    "      To switch anyway, run `aida dev activate {}`.",
                                    other
                                );
                            }
                        }
                    }
                    Some(_) => {
                        println!(
                            "      Pin keeps you on {}. Run `aida dev activate {}` to switch,",
                            profile, other
                        );
                        println!("      or `aida dev activate auto` for freshest-wins.");
                    }
                    None => {
                        println!(
                            "      Bare `aida dev activate` picks the release build (the default)."
                        );
                        println!(
                            "      Run `aida dev activate {}` to switch, or `aida dev activate auto` for freshest-wins.",
                            other
                        );
                    }
                }
            }
        }
    }
    println!(
        "PS1 marker:   {} current, {} missing, {} activate matching other build, {} rebuild",
        "empty".dimmed(),
        "!".red().bold(),
        "⇄".cyan(),
        "↻".yellow()
    );
    print_shell_wrapper_status();

    // trace:BUG-1305 | ai:codex — report the executable that actually won
    // PATH resolution, not merely the directory activation intended to use.
    if let Some(resolved) = resolved_binary {
        println!("Resolved aida: {}", resolved.display());
        if let Ok(out) = std::process::Command::new(&resolved)
            .arg("--version")
            .output_retrying_etxtbsy()
        {
            let banner = String::from_utf8_lossy(&out.stdout).trim().to_string();
            if !banner.is_empty() {
                println!("Resolved version: {}", banner);
                println!(
                    "Resolved SHA: {}",
                    parse_embedded_sha(&banner).unwrap_or_else(|| "unknown".into())
                );
            }
        }
    }
    Ok(())
}

/// Truthful state of a requested dev activation. The environment records the
/// request; the binary file and PATH winner establish whether it is real.
// trace:BUG-1305 | ai:codex
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum DevActivationState {
    Inactive,
    Active,
    Missing,
    PathMismatch,
}

pub(crate) fn classify_dev_activation(
    requested: bool,
    pinned_binary: Option<&std::path::Path>,
    resolved_binary: Option<&std::path::Path>,
) -> DevActivationState {
    if !requested {
        return DevActivationState::Inactive;
    }
    let Some(pinned) = pinned_binary else {
        return DevActivationState::Missing;
    };
    if !pinned.is_file() {
        return DevActivationState::Missing;
    }
    if resolved_binary != Some(pinned) {
        return DevActivationState::PathMismatch;
    }
    DevActivationState::Active
}

fn resolve_aida_on_path() -> Option<std::path::PathBuf> {
    let out = std::process::Command::new("which")
        .arg("aida")
        .output()
        .ok()?;
    out.status
        .success()
        .then(|| std::path::PathBuf::from(String::from_utf8_lossy(&out.stdout).trim()))
        .filter(|p| !p.as_os_str().is_empty())
}

fn wave_label(lock: &crate::drain_lock::DrainLock) -> String {
    if lock.wave_id.is_empty() {
        format!("pid-{}", lock.pid)
    } else {
        lock.wave_id.clone()
    }
}

fn short_sha(sha: &str) -> &str {
    sha.get(..sha.len().min(8)).unwrap_or(sha)
}

fn format_binary_mtime(mtime_secs: Option<u64>) -> String {
    mtime_secs
        .and_then(|secs| std::time::UNIX_EPOCH.checked_add(std::time::Duration::from_secs(secs)))
        .map(|time| {
            let local: chrono::DateTime<chrono::Local> = time.into();
            local.format("%Y-%m-%d %H:%M:%S").to_string()
        })
        .unwrap_or_else(|| "?".into())
}

/// The three states a caller's shell wrapper can be in, from the binary's point
/// of view. Surfaced by `aida dev status` so an upgrade that outran the
/// installed wrapper is visible instead of merely degrading quietly.
// trace:TASK-1171 | ai:claude
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum WrapperState {
    /// No `aida()` wrapper is sourced in this shell.
    Absent,
    /// A wrapper is sourced, but it predates the dedicated eval channel.
    Stale,
    /// A wrapper is sourced and speaks the current protocol.
    Current,
}

/// Pure classification over the shell's `AIDA_SHELL_WRAPPER` capability marker
/// (`None` when unset) and whether the on-disk helpers file already carries the
/// current protocol. Pure so the reporting is testable without a real shell.
// trace:TASK-1171 | ai:claude
// trace:BUG-2005 | ai:antigravity
pub(crate) fn classify_wrapper(marker: Option<&str>) -> WrapperState {
    match marker {
        None => WrapperState::Absent,
        Some(m)
            if crate::shell_eval::marker_speaks_eval_block(Some(m))
                && crate::shell_eval::marker_speaks_zsh_localopts(Some(m)) =>
        {
            WrapperState::Current
        }
        Some(_) => WrapperState::Stale,
    }
}

/// Does the helpers file installed at `path` already carry the current
/// protocol? `false` for a missing/unreadable file — the caller only uses this
/// to decide whether re-running `--install` would actually change anything.
// trace:TASK-1171 | ai:claude
// trace:BUG-2005 | ai:antigravity
pub(crate) fn installed_helpers_are_current(path: &std::path::Path) -> bool {
    std::fs::read_to_string(path)
        .map(|body| {
            body.contains(crate::shell_eval::EVAL_BLOCK_CAP)
                && body.contains(crate::shell_eval::ZSH_LOCALOPTS_CAP)
                && body.contains("setopt localoptions")
        })
        .unwrap_or(false)
}

// trace:TASK-1171 | ai:claude
// trace:BUG-2005 | ai:antigravity
pub(crate) fn format_shell_wrapper_status(
    state: WrapperState,
    helpers_current: bool,
) -> Vec<String> {
    match state {
        WrapperState::Current => {
            vec![format!("Shell wrapper: {}", "current".green())]
        }
        WrapperState::Stale if helpers_current => {
            vec![format!(
                "Shell wrapper: {} — the installed helpers are already up to date; open a new shell (or re-source them) to pick them up.",
                "stale in this shell".yellow()
            )]
        }
        WrapperState::Stale => {
            vec![
                format!(
                    "Shell wrapper: {} — run `{}`, then open a new shell.",
                    "stale".yellow(),
                    "aida dev shell-init --install".cyan()
                ),
                format!(
                    "               {}",
                    "(everything still works; the shell-modifying verbs just use the older contract)"
                        .dimmed()
                ),
            ]
        }
        WrapperState::Absent => {
            vec![format!(
                "Shell wrapper: {} — install with `{}` so `role enter` / `dev activate` / `worktree enter` mutate this shell.",
                "not installed".yellow(),
                "aida dev shell-init --install".cyan()
            )]
        }
    }
}

/// Report the wrapper's protocol state, and — when this shell's wrapper is
/// stale — whether a re-install is still pending or just a new shell is needed.
// trace:TASK-1171 | ai:claude
fn print_shell_wrapper_status() {
    let state = classify_wrapper(std::env::var("AIDA_SHELL_WRAPPER").ok().as_deref());
    let helpers_current = crate::home_dir()
        .map(|h| h.join(".aida").join("shell-init.sh"))
        .map(|p| installed_helpers_are_current(&p))
        .unwrap_or(false);
    for line in format_shell_wrapper_status(state, helpers_current) {
        println!("{line}");
    }
}
/// Shell helpers emitted by `aida dev shell-init`. A single `aida()` wrapper
/// function — pyenv/rbenv style. For most subcommands it just delegates to
/// the binary. For the handful of eval-only subcommands (dev activate, dev
/// deactivate, role enter, role end, role add, worktree enter — those that
/// need to mutate the calling shell, e.g. cd into a new worktree), it wraps
/// them in an eval so they actually take effect in the user's shell instead of
/// getting lost in the subprocess.
///
/// What gets eval'd is the marker-delimited block described in
/// [`crate::shell_eval`] — never bare stdout — so a subcommand that both
/// mutates the shell AND prints prose cannot leak the prose into the eval. The
/// eval additionally fires only on exit 0.
///
/// Use `command aida ...` to bypass the wrapper and invoke the binary
/// directly (e.g., for scripting where you want raw stdout).
// `pub(crate)` so the emitted shell can be driven through a real bash in tests
// (the marker hooks are pure shell — worth exercising, not just eyeballing).
// trace:BUG-780 | ai:claude
// trace:BUG-779 | ai:claude
// trace:TASK-1171 | ai:claude
// trace:BUG-b6b1278890774ef993d2ebc327862470-149 | ai:claude
pub(crate) const SHELL_HELPERS: &str = r#"# AIDA shell wrapper.
#
# Most `aida` subcommands run as plain commands. The few that need to
# modify the calling shell (set env vars, prepend PATH, change PS1) get
# automatically eval'd so they take effect here, not in the subprocess.
#
# Bypass the wrapper with `command aida ...` if you need raw stdout.

# trace:TASK-667 — signal the wrapper's presence so the binary tailors its
# auto-eval hints. When this is set, the `aida()` function below auto-evals
# the shell-modifying subcommands, so the binary prints the BARE form
# (`aida role enter <role>`); printing `eval "$(...)"` would double-eval and
# lose the effect. The value lists the auto-evaled verb groups for any future
# wrapper-aware decisions.
#
# The trailing `eval-block` capability says this wrapper understands the
# DEDICATED EVAL CHANNEL below: shell code arrives inside a marker-delimited
# block, so ordinary stdout is never an eval candidate. A binary that does not
# see this token keeps emitting the legacy bare payload, so upgrading the binary
# under an older wrapper changes nothing. (trace:TASK-1171)
#
# `init-cd-file` says the `init` arm below reads its `cd` block from a private
# SIDE-CHANNEL FILE (handed to the binary in AIDA_INIT_CD_FILE) rather than by
# capturing stdout. The older `init-cd` token meant "slice the block out of
# captured stdout"; this wrapper deliberately does not advertise it, so a
# binary that knows only that token prints a plain copy-paste `cd` hint here
# instead of markers nobody is reading.
#
# `zsh-localopts` says the wrapper scopes options with `setopt localoptions`
# under zsh rather than bare `local -` (which leaked every parameter/API key).
# (trace:BUG-2005)
export AIDA_SHELL_WRAPPER='role,session,dev,worktree,worktree-exit,worktree-stale,eval-block,init-cd-file,zsh-localopts,deputy'

aida() {
    # trace:BUG-1811 | ai:antigravity
    # Suppress set -x trace for wrapper internals
    # trace:BUG-2000 | ai:claude
    # trace:BUG-1960 | ai:claude
    # zsh has no `local -`: there it is a bare `local`, which prints every
    # shell parameter to stdout on each call. zsh scopes options with
    # `localoptions` instead.
    if [ -n "${ZSH_VERSION:-}" ]; then
        setopt localoptions
    else
        local - 2>/dev/null || true
    fi
    set +x 2>/dev/null
    # Take the first two positional words verbatim — that's enough to
    # disambiguate every eval-required subcommand we have.
    local _aida_cmd="${1:-} ${2:-}"
    case "$_aida_cmd" in
        "dev activate"|"dev deactivate"|"role enter"|"role end"|"role add"|"session start"|"session end"|"worktree enter"|"worktree exit")
            # These subcommands mutate the CALLING shell, so their shell code
            # has to be eval'd here rather than run in the subprocess. Human
            # messages (status, prompts) go to stderr, which passes straight
            # through; stdin still reaches the binary for prompts.
            #
            # DEDICATED CHANNEL (trace:TASK-1171). The binary wraps its shell
            # payload in `#aida:eval:begin` / `#aida:eval:end` markers. We slice
            # that block out and eval ONLY it — anything else on stdout is prose
            # and gets printed. That makes it structurally impossible for a
            # subcommand's human output to be eval'd, which is the class of bug
            # that turned a failed `session end` into three `command not found`
            # lines. Both markers are shell comments, so an older wrapper (or a
            # hand-rolled `eval "$(aida …)"`) that evals the lot is inert.
            #
            # trace:BUG-1806 | ai:codex
            # Failed output is diagnostic data, including any apparent markers.
            # Keep a sentinel through capture to preserve trailing newlines.
            # Old binaries without markers are display-only: never guess that
            # unmarked stdout is shell code. Validate the entire block before
            # eval, requiring exactly one pair of standalone marker lines.
            local _aida_out _aida_rc _aida_pre='' _aida_post='' _aida_eval=''
            local _aida_line _aida_state=0 _aida_valid=1
            local _aida_b='#aida:eval:begin'
            local _aida_e='#aida:eval:end'
            local _aida_nl='
'
            if _aida_out=$(command aida "$@"; _aida_rc=$?; printf '.'; exit "$_aida_rc"); then
                _aida_rc=0
            else
                _aida_rc=$?
            fi
            _aida_out=${_aida_out%.}
            if [ "$_aida_rc" -ne 0 ]; then
                printf '%s' "$_aida_out" >&2
                return "$_aida_rc"
            fi
            while IFS= read -r _aida_line; do
                case "$_aida_line" in
                    "$_aida_b")
                        [ "$_aida_state" -eq 0 ] || _aida_valid=0
                        _aida_state=1 ;;
                    "$_aida_e")
                        [ "$_aida_state" -eq 1 ] || _aida_valid=0
                        _aida_state=2 ;;
                    *)
                        case "$_aida_state" in
                            0) _aida_pre="$_aida_pre$_aida_line$_aida_nl" ;;
                            1) _aida_eval="$_aida_eval$_aida_line$_aida_nl" ;;
                            2) _aida_post="$_aida_post$_aida_line$_aida_nl" ;;
                        esac ;;
                esac
            done <<AIDA_WRAPPER_OUTPUT
${_aida_out%"$_aida_nl"}
AIDA_WRAPPER_OUTPUT
            if [ "$_aida_valid" -eq 1 ] && [ "$_aida_state" -eq 2 ]; then
                printf '%s' "$_aida_pre"
                [ -n "$_aida_eval" ] && eval "$_aida_eval"
                printf '%s' "$_aida_post"
            else
                printf '%s' "$_aida_out"
            fi
            return 0
            ;;
        "deputy "*|"runloop "*)
            # `aida deputy` starts the operator's stand-in, which must run in
            # THIS shell so its jobs inherit this shell's grant. The marker is
            # a per-command prefix, never exported, so a bare-binary run
            # (`command aida deputy`) cannot present it and is refused.
            # trace:STORY-B6B1278890774EF993D2EBC327862470-099 | ai:claude
            AIDA_DEPUTY_VIA_WRAPPER=1 command aida "$@"
            ;;
        "init"|"init "*)
            # STORY-780: `aida init <DIR>` finishes by handing this shell a
            # `cd` into the new project. The block travels on a SIDE CHANNEL,
            # not stdout: we hand the binary a private file in
            # AIDA_INIT_CD_FILE and it writes the same marker-delimited block
            # there. The child's stdout, stderr and stdin stay attached to the
            # terminal, so an interactive init renders human output and shows
            # its prompts live. Capturing stdout here used to make the child
            # see a pipe (auto-selecting the agent format) and buffered every
            # prompt invisibly until exit, so a prompt waiting on stdin looked
            # like a hang.
            #
            # Nothing on stdout is EVER an eval candidate in this arm, and
            # there is no bare-payload fallback: only a file holding exactly
            # one marker pair and nothing else is eval'd. A failing init, an
            # empty file (older binary, in-place init) or a malformed file all
            # leave the shell where it was. The env assignment is a per-command
            # prefix, so it never leaks into this shell.
            local _aida_cd_file='' _aida_rc=0 _aida_eval=''
            local _aida_line _aida_state=0 _aida_valid=1
            local _aida_b='#aida:eval:begin'
            local _aida_e='#aida:eval:end'
            local _aida_nl='
'
            # trace:BUG-1960 | ai:claude
            # An interrupt (Ctrl-C) or TERM while init runs must not strand
            # the private file in TMPDIR, and must still interrupt. The
            # handlers only remove the file and record which signal arrived;
            # they never end the shell themselves. Once the child is done the
            # caller's own INT/TERM traps are back in place and the recorded
            # signal is re-raised at THIS shell process, so the caller's trap
            # (or the default disposition) decides what happens, as if the
            # wrapper were not there. `$$` names the top-level shell even
            # inside a subshell, background job or pipeline, so the re-raise
            # goes through `sh -c`, whose $PPID is this process. The helper
            # then dies of the same signal: bash ignores a SIGINT that arrives
            # while it waits for a foreground child unless that child was
            # also killed by it (the child is presumed to have handled it).
            # zsh: TRAPINT/TRAPTERM live in a helper under localtraps, so
            # zsh restores the caller's traps when the helper returns.
            # bash: traps are global, so save the caller's and restore them.
            # trace:TASK-1343 | ai:claude
            # The handlers are installed BEFORE mktemp creates the file, so
            # there is no window in which an interrupt strands it; a signal
            # that lands during mktemp skips the child, and the re-raise leg
            # below removes whatever file was created. No private file means
            # a plain pass-through: the binary prints the copy-paste `cd` hint.
            local _aida_traps='' _aida_sig=''
            if [ -n "${ZSH_VERSION:-}" ]; then
                _aida_init_zsh() {
                    setopt localoptions localtraps
                    TRAPINT() { rm -f "$_aida_cd_file"; _aida_sig=INT; return 0; }
                    TRAPTERM() { rm -f "$_aida_cd_file"; _aida_sig=TERM; return 0; }
                    _aida_cd_file=$(mktemp -t aida-init-cd.XXXXXX 2>/dev/null) || _aida_cd_file=''
                    [ -z "$_aida_sig" ] || return 130
                    if [ -n "$_aida_cd_file" ]; then
                        AIDA_INIT_CD_FILE="$_aida_cd_file" command aida "$@"
                    else
                        command aida "$@"
                    fi
                }
                _aida_init_zsh "$@"
                _aida_rc=$?
                # trace:TASK-1344 | ai:claude
                # Do not leave the helper defined in the caller's shell.
                unfunction _aida_init_zsh 2>/dev/null
            else
                _aida_traps=$(trap -p INT TERM)
                trap 'rm -f "$_aida_cd_file"; _aida_sig=INT' INT
                trap 'rm -f "$_aida_cd_file"; _aida_sig=TERM' TERM
                _aida_cd_file=$(mktemp -t aida-init-cd.XXXXXX 2>/dev/null) || _aida_cd_file=''
                if [ -n "$_aida_sig" ]; then
                    _aida_rc=130
                elif [ -n "$_aida_cd_file" ]; then
                    AIDA_INIT_CD_FILE="$_aida_cd_file" command aida "$@"
                    _aida_rc=$?
                else
                    command aida "$@"
                    _aida_rc=$?
                fi
                trap - INT TERM
                eval "$_aida_traps"
            fi
            if [ -n "$_aida_sig" ]; then
                rm -f "$_aida_cd_file"
                command sh -c 'kill -s "$1" "$PPID"; kill -s "$1" "$$"' aida "$_aida_sig"
                return "$_aida_rc"
            fi
            if [ -z "$_aida_cd_file" ]; then
                return "$_aida_rc"
            fi
            if [ "$_aida_rc" -ne 0 ] || ! [ -s "$_aida_cd_file" ]; then
                rm -f "$_aida_cd_file"
                return "$_aida_rc"
            fi
            while IFS= read -r _aida_line; do
                case "$_aida_line" in
                    "$_aida_b")
                        [ "$_aida_state" -eq 0 ] || _aida_valid=0
                        _aida_state=1 ;;
                    "$_aida_e")
                        [ "$_aida_state" -eq 1 ] || _aida_valid=0
                        _aida_state=2 ;;
                    *)
                        case "$_aida_state" in
                            1) _aida_eval="$_aida_eval$_aida_line$_aida_nl" ;;
                            *) _aida_valid=0 ;;
                        esac ;;
                esac
            done < "$_aida_cd_file"
            rm -f "$_aida_cd_file"
            if [ "$_aida_valid" -eq 1 ] && [ "$_aida_state" -eq 2 ] && [ -n "$_aida_eval" ]; then
                eval "$_aida_eval"
            fi
            return 0
            ;;
        "tui"|"tui "*)
            # STORY-681: `aida tui` is now self-sufficient — it dispatches
            # the launcher's chosen command IN-PROCESS and re-enters in a
            # loop, with no fd-3 pipe and no shell wrapper. So this case just
            # passes through. (BUG-612 used to route `aida tui` through the
            # `aida-tui` function to set up fd 3; that detour is no longer
            # needed. The `aida-tui` function below stays as an opt-in
            # power-user/legacy hook over the STORY-244 fd-3 protocol.)
            command aida "$@"
            ;;
        *)
            command aida "$@"
            ;;
    esac
}

_aida_dev_prompt_marker() {
    [ -n "${PS1+x}" ] || return 0
    [ -n "${AIDA_DEV_ACTIVE+x}" ] || return 0
    [ -n "${AIDA_DEV_PROFILE:-}" ] || return 0

    local _aida_marker
    _aida_marker="$(command aida dev ps1 2>/dev/null || true)"

    while case "$PS1" in *'(aida-'*') '*) true;; *) false;; esac; do
        _aida_old_ps1="$PS1"
        _aida_after="${PS1#*'(aida-'}"
        _aida_tag="${_aida_after%%') '*}"
        PS1="${PS1//'(aida-'$_aida_tag') '/}"
        [ "$PS1" = "$_aida_old_ps1" ] && break
    done
    unset _aida_old_ps1 _aida_after _aida_tag

    export AIDA_DEV_PS1_PREFIX="(aida-${AIDA_DEV_PROFILE}${_aida_marker}) "
    export PS1="$AIDA_DEV_PS1_PREFIX$PS1"
}

# Drop a DANGLING worktree marker. `aida worktree enter` records the session
# lease file backing the `(wt:...)` PS1 segment; once that lease is gone — the
# session was ended from another shell — the marker points at work that no
# longer exists, so clear it (and the session env it carried) instead of
# rendering a live-looking marker forever. Builtin-only: one file test per
# prompt, no subprocess. A shell with no recorded lease file (e.g. an
# epic-scoped worktree, or a marker spliced by an older binary) is left alone.
_aida_wt_prompt_marker() {
    [ -n "${PS1+x}" ] || return 0
    [ -n "${AIDA_WT_LEASE_FILE:-}" ] || return 0
    [ -e "$AIDA_WT_LEASE_FILE" ] && return 0

    while case "$PS1" in *'(wt:'*') '*) true;; *) false;; esac; do
        _aida_old_ps1="$PS1"
        _aida_after="${PS1#*'(wt:'}"
        _aida_tag="${_aida_after%%') '*}"
        PS1="${PS1//'(wt:'$_aida_tag') '/}"
        [ "$PS1" = "$_aida_old_ps1" ] && break
    done
    unset _aida_old_ps1 _aida_after _aida_tag
    unset AIDA_WT_PS1_PREFIX AIDA_WT_LEASE_FILE AIDA_SESSION_ID
    return 0
}

if [ -n "${ZSH_VERSION:-}" ]; then
    if ! command -v add-zsh-hook >/dev/null 2>&1; then
        autoload -Uz add-zsh-hook 2>/dev/null || true
    fi
    if command -v add-zsh-hook >/dev/null 2>&1; then
        add-zsh-hook precmd _aida_dev_prompt_marker 2>/dev/null || true
        add-zsh-hook precmd _aida_wt_prompt_marker 2>/dev/null || true
    else
        case " ${precmd_functions[*]-} " in
            *" _aida_dev_prompt_marker "*) ;;
            *) precmd_functions+=(_aida_dev_prompt_marker) ;;
        esac
        case " ${precmd_functions[*]-} " in
            *" _aida_wt_prompt_marker "*) ;;
            *) precmd_functions+=(_aida_wt_prompt_marker) ;;
        esac
    fi
else
    case ";${PROMPT_COMMAND:-};" in
        *";_aida_dev_prompt_marker;"*) ;;
        *) PROMPT_COMMAND="_aida_dev_prompt_marker${PROMPT_COMMAND:+;$PROMPT_COMMAND}" ;;
    esac
    case ";${PROMPT_COMMAND:-};" in
        *";_aida_wt_prompt_marker;"*) ;;
        *) PROMPT_COMMAND="_aida_wt_prompt_marker${PROMPT_COMMAND:+;$PROMPT_COMMAND}" ;;
    esac
fi

# STORY-244 launcher wrapper. LEGACY / power-user hook: as of STORY-681
# bare `aida tui` dispatches IN-PROCESS and re-enters on its own, so this
# function is no longer required for `aida tui` to work. It is kept for
# scripts/users that want the fd-3 wire protocol — it explicitly passes
# `--intent-fd 3` to opt into the single-shot emit mode, captures the
# intent line on fd 3, dispatches it, and re-enters. One line per run:
#
#   quit                     stop the loop
#   launch:<command>         eval <command> (typically `aida queue work …`)
#   resume:<session-id>      aida session resume <session-id>
#   shell:<command>          eval <command> (e.g. `gh pr view 42`)
#
# Pass `--once` to disable the re-entry loop (debug / scripting). All
# other args are forwarded to `aida tui --launcher`.
aida-tui() {
    local _once=0
    local -a _args=()
    while [ $# -gt 0 ]; do
        case "$1" in
            --once) _once=1; shift ;;
            *) _args+=("$1"); shift ;;
        esac
    done
    local _intent _cmd _rc
    while true; do
        # The launcher paints the real terminal (stdout/stderr) and writes
        # its single intent line to fd 3 — the redirection here moves fd 3
        # into our captured pipe and points the launcher's stdout/stderr
        # at /dev/tty so it can draw without contaminating the capture.
        _intent="$(command aida tui --launcher --intent-fd 3 "${_args[@]}" 3>&1 1>/dev/tty 2>/dev/tty)"
        case "$_intent" in
            ""|quit)
                break
                ;;
            launch:*)
                _cmd="${_intent#launch:}"
                eval "$_cmd"
                _rc=$?
                # Defensive terminal reset between Claude and the next
                # launcher entry — if the dispatched command crashed and
                # left raw mode on, this prevents the new launcher from
                # painting over garbage. trace:STORY-244 risk #3
                [ $_rc -ne 0 ] && command -v tput >/dev/null && tput reset 2>/dev/null
                ;;
            resume:*)
                # BUG-2386: resume on the vendor that recorded the session.
                command aida session resume "${_intent#resume:}"
                _rc=$?
                [ $_rc -ne 0 ] && command -v tput >/dev/null && tput reset 2>/dev/null
                ;;
            shell:*)
                eval "${_intent#shell:}"
                ;;
            *)
                printf 'aida-tui: unrecognized intent line: %s\n' "$_intent" >&2
                break
                ;;
        esac
        [ $_once -eq 1 ] && break
    done
}
"#;

/// TASK-294: the `aida-worker` autonomous-drain loop, emitted alongside the
/// `aida()` wrapper by `aida dev shell-init`. The function reads directives
/// from `.aida/worker.cmd` (a FIFO — one directive per line) and drives a
/// loop:
///
/// - bare/absent file or a `drain` line → run the queue head through a full
///   `aida queue work --auto-complete` lifecycle.
/// - `drain <args>` → run `aida queue work <args> --auto-complete`; the line
///   is consumed (popped) on success so a user can write an overnight plan
///   as a heredoc.
/// - `pause` → log and sleep 30s; line persists.
/// - `exit` → return 0.
/// - unknown verb → defensively treated as `pause`.
///
/// Each drain is wrapped in `timeout` (knob: `AIDA_WORKER_SPEC_TIMEOUT`,
/// default 1800s) so a hung session can't block the loop. The 2026-05-16
/// watchdog comment explicitly asked for this — it applies even today's
/// interactive Claude, where a walked-away user's Ctrl+D-blocked session
/// would otherwise wedge.
///
/// Empty-queue handling is *separate* from failure handling: the
/// canonical `aida queue work` error message contains the literal substring
/// `nothing to drive` for both an empty queue and an all-in-flight queue.
/// The worker greps for that and sleeps 30s (the queue may fill from another
/// session) — it does *not* auto-pause, which would wedge a productive
/// drain the moment it drained everything.
///
/// MUST call `command aida …` (not bare `aida`) so it bypasses the `aida()`
/// wrapper above and gets raw stdout/exit codes.
// trace:TASK-294 | ai:claude
const WORKER_FUNCTION: &str = r#"
# AIDA autonomous-drain worker (TASK-294).
#
# Loop: read .aida/worker.cmd, act on the head directive, re-read.
#
# Directives (one per line, blank/`#` lines skipped):
#   drain                  pick queue head; run `aida queue work --auto-complete`
#   drain <args>           run `aida queue work <args> --auto-complete`; line is
#                          consumed on success (FIFO)
#   pause                  sleep 30s; line persists (worker stays paused until edited)
#   exit                   return 0
#   <anything else>        defensively treated as `pause`
#
# An overnight plan is just a heredoc:
#   printf 'drain batch:autonomy-modes --zen\ndrain batch:cleanup\nexit\n' \
#       > .aida/worker.cmd
#   aida-worker
#
# Knob: AIDA_WORKER_SPEC_TIMEOUT (default 1800s) — per-spec watchdog.
# Exit 124 from `timeout` → log "TIMED OUT" + auto-pause; other non-zero →
# log "halted" + auto-pause; "nothing to drive" output → sleep 30s only.
aida-worker() {
    local project_root cmd_file head verb rest args raw output rc
    local sleep_short=30
    project_root="$(pwd)"
    while [ ! -d "$project_root/.aida" ] && [ "$project_root" != "/" ]; do
        project_root="$(dirname "$project_root")"
    done
    if [ ! -d "$project_root/.aida" ]; then
        echo "aida-worker: no .aida/ directory found from $(pwd); refusing to run" >&2
        return 1
    fi
    cmd_file="$project_root/.aida/worker.cmd"
    echo "aida-worker: starting; directive file = $cmd_file"
    while true; do
        head=""
        if [ -f "$cmd_file" ]; then
            # Read the first non-blank, non-comment line, normalised by
            # stripping leading/trailing whitespace so an indented directive
            # like `\tdrain batch:x` matches the trimmed form that
            # `parse_directives_from_str` produces and that
            # `_aida_worker_pop_head` compares against. trace:TASK-364 | ai:claude
            head=$(awk 'NF && $1 !~ /^#/ {sub(/^[[:space:]]+/, ""); sub(/[[:space:]]+$/, ""); print; exit}' "$cmd_file" 2>/dev/null || true)
        fi
        if [ -z "$head" ]; then
            verb="drain"
            rest=""
            raw=""
        else
            verb=$(printf '%s\n' "$head" | awk '{print $1}')
            rest=$(printf '%s\n' "$head" | awk '{$1=""; sub(/^ /, ""); print}')
            raw="$head"
        fi
        case "$verb" in
            exit)
                echo "aida-worker: exit directive — stopping (rc=0)"
                return 0
                ;;
            pause)
                echo "aida-worker: pause directive — sleeping ${sleep_short}s (edit $cmd_file to resume)"
                sleep "$sleep_short"
                continue
                ;;
            drain)
                if [ -n "$rest" ]; then
                    echo "aida-worker: drain $rest"
                else
                    echo "aida-worker: drain (head pickup)"
                fi
                # Build argv. Word-splitting `$rest` is the point — directives
                # like `drain batch:x --zen` forward each word as a separate
                # arg to `aida queue work`. Note: NO `command` prefix here —
                # `timeout` invokes its child via execvp(), bypassing shell
                # function lookup entirely, and `command` is a bash builtin
                # that execvp() cannot resolve (it would fail with rc 127).
                #
                # `--kill-after=5s` is defense in depth: if the child ignores
                # the initial SIGTERM, a SIGKILL follows 5s later.
                # (Verified: GNU `timeout` reaches normal forking children
                # and exec-chains via its process-group SIGTERM. A child that
                # `setsid()`s out of the group survives — that is the residual
                # the heartbeat followup addresses.)
                # shellcheck disable=SC2086
                output=$(timeout --kill-after=5s "${AIDA_WORKER_SPEC_TIMEOUT:-1800}" aida queue work $rest --auto-complete 2>&1)
                rc=$?
                printf '%s\n' "$output"
                case "$rc" in
                    0)
                        echo "aida-worker: drain succeeded"
                        # Pop the consumed line on a scoped drain (one
                        # whose directive was a literal line in the file).
                        # A bare/absent-file `drain` has nothing to pop.
                        if [ -n "$raw" ] && [ -f "$cmd_file" ]; then
                            _aida_worker_pop_head "$cmd_file" "$raw"
                        fi
                        ;;
                    124)
                        echo "aida-worker: TIMED OUT after ${AIDA_WORKER_SPEC_TIMEOUT:-1800}s; auto-pausing"
                        printf 'pause\n' > "$cmd_file"
                        ;;
                    *)
                        if printf '%s' "$output" | grep -q 'nothing to drive'; then
                            echo "aida-worker: queue empty — sleeping ${sleep_short}s"
                            sleep "$sleep_short"
                        else
                            echo "aida-worker: halted (exit $rc); auto-pausing"
                            printf 'pause\n' > "$cmd_file"
                        fi
                        ;;
                esac
                ;;
            *)
                echo "aida-worker: unknown directive '$verb' — treating as pause (sleeping ${sleep_short}s)"
                sleep "$sleep_short"
                ;;
        esac
    done
}

# Pop the first non-blank, non-comment line whose text matches $2 from $1.
# Re-reads the file fresh so directives the user *appended* during a multi-
# minute drain survive (overwrites mid-drain are documented as racey).
_aida_worker_pop_head() {
    local file="$1"
    local target="$2"
    local tmp
    tmp=$(mktemp "${file}.XXXXXX") || return 0
    # Trim both sides of `target` and of each candidate line so an indented
    # directive matches its own trimmed form — head extraction also trims,
    # but trimming `target` here keeps the pop defensive against any caller
    # passing a raw line. trace:TASK-364 | ai:claude
    awk -v target="$target" '
        BEGIN {
            sub(/^[[:space:]]+/, "", target)
            sub(/[[:space:]]+$/, "", target)
            popped = 0
        }
        {
            if (!popped) {
                line = $0
                t = line
                sub(/^[[:space:]]+/, "", t)
                sub(/[[:space:]]+$/, "", t)
                if (length(t) == 0 || t ~ /^#/) {
                    print line
                    next
                }
                if (t == target) {
                    popped = 1
                    next
                }
            }
            print
        }
    ' "$file" > "$tmp" 2>/dev/null && mv "$tmp" "$file" || rm -f "$tmp"
}
"#;

const HELPERS_BEGIN_MARKER: &str = "# >>> aida shell helpers >>>";
const HELPERS_END_MARKER: &str = "# <<< aida shell helpers <<<";

/// Old marker pair from before the helpers were split out into a separate
/// file. Detected during --install so we can migrate the user's rc cleanly.
const LEGACY_BEGIN_MARKER: &str = "# >>> aida dev workflow helpers >>>";
const LEGACY_END_MARKER: &str = "# <<< aida dev workflow helpers <<<";
const INTERIM_STALENESS_BEGIN_MARKER: &str = "# >>> aida-staleness-marker >>>";
const INTERIM_STALENESS_END_MARKER: &str = "# <<< aida-staleness-marker <<<";

fn handle_dev_shell_init(install: bool) -> Result<()> {
    // If we're inside the aida repo, capture its absolute path so we can
    // bake an `export AIDA_DEV_REPO=...` line into the helpers file. That
    // lets `aida dev activate` find the in-repo build from any directory
    // (e.g. while working in ~/ai/paradox), not only from inside or under
    // the aida checkout.
    let repo = std::env::current_dir()
        .ok()
        .and_then(|cwd| find_aida_repo_above(&cwd));
    let env_export = match &repo {
        // Sourced by every new shell; quote the path. trace:BUG-1624 | ai:claude
        Some(r) => format!(
            "export AIDA_DEV_REPO='{}'\n\n",
            crate::sh_single_quote(&r.display().to_string())
        ),
        None => String::new(),
    };
    let helpers_body = format!(
        "{}{}{}{}",
        "# AIDA shell helpers — generated by `aida dev shell-init --install`.\n\
         # Re-run that command to regenerate this file (e.g. after upgrading aida).\n\n",
        env_export,
        SHELL_HELPERS,
        WORKER_FUNCTION
    );

    if !install {
        // Preview mode — show what would land in the helpers file, marker-wrapped
        // so the user can also paste it directly into a shell rc if they prefer.
        print!(
            "{}\n{}{}\n",
            HELPERS_BEGIN_MARKER, helpers_body, HELPERS_END_MARKER
        );
        // Preview is stdout (paste-able); the staleness verdict is a note, so
        // it goes to stderr and never contaminates a paste.
        // trace:TASK-1171 | ai:claude
        if classify_wrapper(std::env::var("AIDA_SHELL_WRAPPER").ok().as_deref())
            == WrapperState::Stale
        {
            eprintln!(
                "{}: the wrapper sourced in THIS shell is older than the one above — re-run with `--install`, then open a new shell.",
                "Note".yellow()
            );
        }
        return Ok(());
    }

    let shell = std::env::var("SHELL").unwrap_or_default();
    let home = crate::home_dir().context("Cannot determine home directory")?;
    let rc_path = if shell.ends_with("/zsh") || shell.ends_with("zsh") {
        home.join(".zshrc")
    } else {
        home.join(".bashrc")
    };

    // The helpers file lives at ~/.aida/shell-init.sh — the rc only gets a
    // one-line `[ -f ... ] && source ...` stub. Lets us update helpers on
    // every `--install` without growing the rc.
    let helpers_path = home.join(".aida").join("shell-init.sh");
    if let Some(parent) = helpers_path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::write(&helpers_path, &helpers_body)
        .with_context(|| format!("Failed to write {}", helpers_path.display()))?;

    // Now ensure the rc has the source-stub block. Three input states:
    //   (a) rc already has the new marker pair → replace stub in place
    //   (b) rc has the old (pre-split) marker pair → migrate: drop old fat
    //       block, append the new stub
    //   (c) rc has no aida block → append the new stub
    let stub_body = format!(
        "# Auto-generated by `aida dev shell-init --install`. The actual helpers\n\
         # live at the path below; re-run that command to update them.\n\
         [ -f \"{path}\" ] && source \"{path}\"\n",
        path = helpers_path.display()
    );
    let new_block = format!(
        "{}\n{}{}\n",
        HELPERS_BEGIN_MARKER, stub_body, HELPERS_END_MARKER
    );

    let existing = std::fs::read_to_string(&rc_path).unwrap_or_default();
    let mut migration_note: Option<String> = None;

    let mut new_content = if let Some(start) = existing.find(HELPERS_BEGIN_MARKER) {
        // (a) Replace existing stub.
        let end_after = existing[start..]
            .find(HELPERS_END_MARKER)
            .map(|e| start + e + HELPERS_END_MARKER.len())
            .ok_or_else(|| {
                anyhow::anyhow!(
                    "found begin marker but no end marker in {} — please clean up manually",
                    rc_path.display()
                )
            })?;
        let end_after = if existing.as_bytes().get(end_after) == Some(&b'\n') {
            end_after + 1
        } else {
            end_after
        };
        let mut s = existing[..start].to_string();
        s.push_str(&new_block);
        s.push_str(&existing[end_after..]);
        s
    } else if let Some(start) = existing.find(LEGACY_BEGIN_MARKER) {
        // (b) Migrate from the previous fat block (helpers inlined into rc).
        let end_after = existing[start..]
            .find(LEGACY_END_MARKER)
            .map(|e| start + e + LEGACY_END_MARKER.len())
            .ok_or_else(|| {
                anyhow::anyhow!(
                    "found legacy begin marker but no legacy end marker in {} — please clean up manually",
                    rc_path.display()
                )
            })?;
        let removed_lines = existing[start..end_after].lines().count();
        let end_after = if existing.as_bytes().get(end_after) == Some(&b'\n') {
            end_after + 1
        } else {
            end_after
        };
        let mut s = existing[..start].to_string();
        s.push_str(&new_block);
        s.push_str(&existing[end_after..]);
        migration_note = Some(format!(
            "  (migrated: {} lines of inline helpers replaced with a 3-line source stub)",
            removed_lines
        ));
        s
    } else if existing.contains("# AIDA dev workflow helpers") {
        // Markerless legacy form (very early — pre-marker). Same drop-by-line
        // approach as before, then append the new stub.
        let mut kept: Vec<&str> = Vec::new();
        let mut skipping = false;
        let mut skipped = 0usize;
        for line in existing.lines() {
            if line.starts_with("# AIDA dev workflow helpers") {
                skipping = true;
                skipped += 1;
                continue;
            }
            if skipping {
                if line.starts_with("aida-on") || line.starts_with("aida-off") {
                    skipped += 1;
                    continue;
                }
                skipping = false;
            }
            kept.push(line);
        }
        migration_note = Some(format!(
            "  (migrated: removed {} lines of pre-marker legacy helpers)",
            skipped
        ));
        let mut s = kept.join("\n");
        if !s.ends_with('\n') {
            s.push('\n');
        }
        s.push('\n');
        s.push_str(&new_block);
        s
    } else {
        // (c) Fresh install.
        let mut s = existing;
        if !s.ends_with('\n') {
            s.push('\n');
        }
        s.push('\n');
        s.push_str(&new_block);
        s
    };

    if let Some(start) = new_content.find(INTERIM_STALENESS_BEGIN_MARKER) {
        let end_after = new_content[start..]
            .find(INTERIM_STALENESS_END_MARKER)
            .map(|e| start + e + INTERIM_STALENESS_END_MARKER.len())
            .ok_or_else(|| {
                anyhow::anyhow!(
                    "found interim staleness begin marker but no end marker in {} — please clean up manually",
                    rc_path.display()
                )
            })?;
        let end_after = if new_content.as_bytes().get(end_after) == Some(&b'\n') {
            end_after + 1
        } else {
            end_after
        };
        let removed_lines = new_content[start..end_after].lines().count();
        let mut s = new_content[..start].to_string();
        s.push_str(&new_content[end_after..]);
        new_content = s;
        migration_note = Some(format!(
            "  (migrated: removed {} lines of interim aida-staleness-marker hook)",
            removed_lines
        ));
    }

    std::fs::write(&rc_path, new_content)
        .with_context(|| format!("Failed to write {}", rc_path.display()))?;

    if let Some(note) = migration_note {
        eprintln!("{}", note);
    }
    eprintln!("{}: helpers installed.", "OK".green());
    eprintln!(
        "  Helpers file: {} ({} lines)",
        helpers_path.display(),
        helpers_body.lines().count()
    );
    eprintln!(
        "  Source stub:  {} (3 lines, sourced on shell startup)",
        rc_path.display()
    );
    match &repo {
        Some(r) => eprintln!(
            "  AIDA_DEV_REPO={} (baked into the helpers file)",
            r.display()
        ),
        None => {
            eprintln!(
                "  {}: not run from inside the aida repo, so AIDA_DEV_REPO was NOT set.",
                "Note".yellow()
            );
            eprintln!(
                "         `aida dev activate` will only find the dev binary when you cd into the repo."
            );
            eprintln!(
                "         To make it work everywhere, re-run from the aida repo or add manually:"
            );
            eprintln!("           export AIDA_DEV_REPO=/path/to/aida");
        }
    }
    eprintln!("  Reload: source {}", rc_path.display());
    eprintln!(
        "  Then any of: {}, {}, {}",
        "aida dev activate".cyan(),
        "aida role list".cyan(),
        "aida role enter <name>".cyan()
    );
    eprintln!("  All eval-required commands now Just Work — the wrapper handles the eval.");
    Ok(())
}

fn handle_dev_serve(
    rest_port: Option<u16>,
    grpc_port: Option<u16>,
    web_port: Option<u16>,
    no_web: bool,
) -> Result<()> {
    use std::process::Stdio;
    use tokio::process::Command as TokioCommand;
    use tokio::sync::mpsc;

    let cwd = std::env::current_dir()?;
    let repo_for_web = if !no_web && cwd.join("aida-web-react").is_dir() {
        Some(cwd.clone())
    } else {
        None
    };

    // Locate the aida-server binary: prefer the in-repo build (since dev
    // workflow), fall back to PATH.
    let server_bin = locate_aida_server_binary(&cwd)?;

    let rest = rest_port.unwrap_or(8080);
    let grpc = grpc_port.unwrap_or(50051);
    let web = web_port.unwrap_or(5173);

    let store_path = detect_distributed_store().unwrap_or_else(|| cwd.clone());

    println!("{}", "─── aida dev serve ───".bold());
    println!("  REST/HTTP:  http://localhost:{}", rest);
    println!("  gRPC:       localhost:{}", grpc);
    if repo_for_web.is_some() {
        println!("  React dev:  http://localhost:{}", web);
    } else if no_web {
        println!("  React dev:  skipped (--no-web)");
    } else {
        println!("  React dev:  skipped (no aida-web-react/ in cwd)");
    }
    println!("  Store:      {}", store_path.display());
    println!("  Press Ctrl+C to stop");
    println!();

    // Run inside a tokio runtime so we can supervise children + signals.
    let runtime = tokio::runtime::Runtime::new()?;
    runtime.block_on(async move {
        let (tx, mut rx) = mpsc::unbounded_channel::<()>();

        // Start aida-server.
        let mut server_child = TokioCommand::new(&server_bin)
            .args([
                "--host",
                "0.0.0.0",
                "--port",
                &grpc.to_string(),
                "--rest-port",
                &rest.to_string(),
                "--database",
            ])
            .arg(&store_path)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .with_context(|| format!("Failed to spawn aida-server at {}", server_bin.display()))?;

        spawn_log_pump("server", server_child.stdout.take(), tx.clone());
        spawn_log_pump("server", server_child.stderr.take(), tx.clone());

        // Optionally start vite dev server.
        let mut web_child = if let Some(repo) = repo_for_web {
            let cwd = repo.join("aida-web-react");
            if !cwd.join("node_modules").is_dir() {
                eprintln!(
                    "[web] note: aida-web-react/node_modules not found — run `npm install` first."
                );
            }
            let child = TokioCommand::new("npm")
                .args(["run", "dev", "--", "--port", &web.to_string()])
                .current_dir(&cwd)
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .kill_on_drop(true)
                .spawn()
                .context("Failed to spawn `npm run dev` for aida-web-react")?;
            Some(child)
        } else {
            None
        };

        if let Some(ref mut w) = web_child {
            spawn_log_pump("web", w.stdout.take(), tx.clone());
            spawn_log_pump("web", w.stderr.take(), tx.clone());
        }

        // Helper future: wait for a child to exit naturally.
        async fn wait_child(
            child: &mut tokio::process::Child,
        ) -> std::io::Result<std::process::ExitStatus> {
            child.wait().await
        }

        // Race Ctrl+C against either child exiting.
        tokio::select! {
            _ = tokio::signal::ctrl_c() => {
                eprintln!("\n[dev serve] Ctrl+C — stopping children...");
            }
            r = wait_child(&mut server_child) => {
                eprintln!("\n[dev serve] aida-server exited unexpectedly: {:?}", r);
            }
            r = async {
                if let Some(ref mut w) = web_child {
                    wait_child(w).await
                } else {
                    std::future::pending().await
                }
            } => {
                eprintln!("\n[dev serve] vite dev server exited unexpectedly: {:?}", r);
            }
        }

        // Send SIGTERM (kill_on_drop fires SIGKILL on drop, but we want
        // a chance for clean shutdown first).
        let _ = server_child.start_kill();
        if let Some(ref mut w) = web_child {
            let _ = w.start_kill();
        }
        let _ = server_child.wait().await;
        if let Some(mut w) = web_child {
            let _ = w.wait().await;
        }

        // Drop the sender so log-pump tasks can exit cleanly.
        drop(tx);
        while rx.recv().await.is_some() {}

        Ok::<_, anyhow::Error>(())
    })?;

    eprintln!("[dev serve] stopped.");
    Ok(())
}

/// AIDA-developer-only commands: activate the in-repo dev binary,
/// run dev servers, install shell helpers. End users don't need these.
#[derive(clap::Parser, Debug)]
#[clap(name = "dev")]
#[clap(hide = true)]
pub(crate) struct DevArgs {
    #[clap(subcommand)]
    pub inner: crate::cli::DevCommand,
}

// Handle dev commands before storage resolution — most need no DB.
// (Dev::Serve does interact with storage but spawns aida-server which
// handles that itself; the wrapper just supervises the children.)
// trace:EPIC-1-001 | ai:claude
fn run_dev(matches: &clap::ArgMatches, _ctx: &crate::cmdkit::DispatchCtx) -> anyhow::Result<()> {
    let args = <DevArgs as clap::FromArgMatches>::from_arg_matches(matches)?;
    let dev_cmd = &args.inner;
    return handle_dev_command(dev_cmd);
}

// trace:STORY-1728 | ai:claude
pub(crate) static DEV: crate::cmdkit::CommandReg = crate::cmdkit::CommandReg {
    name: "dev",
    help_after: "intent",
    command: <DevArgs as clap::CommandFactory>::command,
    policy: |_| crate::cmdkit::CmdPolicy {
        stakeholder: crate::stakeholder_role::StakeholderAction::Write,
        per_write_auto_push: false,
        skip_role_restore_prompt: false,
        team_identity_write: false,
    },
    run: crate::cmdkit::Handler::Early(run_dev),
};
