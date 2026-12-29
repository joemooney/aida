//! Checkout selection from the activation environment.
// trace:STORY-3962 | ai:codex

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
