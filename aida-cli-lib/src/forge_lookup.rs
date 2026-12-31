// trace:TASK-3428 | ai:codex
use crate::bounded_process::{command_output_with_timeout_detail, BoundedCommandOutput};
use crate::forge_calls::{record, tracks};
use crate::{command_output_with_timeout, resolve_forge_binary, RetryEtxtbsy};
use std::time::{Duration, Instant};

// trace:BUG-3162 | ai:codex
// The transports differ, but both metadata readers and both CI readers
// return the same parsed evidence. Only successful reads enter this scope.
type Answers<T> = std::collections::HashMap<(std::path::PathBuf, String), (Instant, T)>;

#[derive(Default)]
pub(crate) struct Look {
    pub metadata: Answers<crate::forge::ChangeMetadata>,
    pub changes: Answers<crate::review_watch::forge::Change>,
    pub labels: Answers<crate::merge_hold::PinnedChange>,
    pub checks: Answers<crate::forge::CommitChecks>,
}

thread_local! {
    static LOOK: std::cell::RefCell<Option<Look>> = const { std::cell::RefCell::new(None) };
}

pub(crate) struct LookScope(Option<Look>);

impl LookScope {
    pub(crate) fn enter() -> Self {
        Self(LOOK.replace(Some(Look::default())))
    }

    // trace:BUG-3162 | ai:codex
    // Recording checks must neither consume nor populate discovery answers.
    pub(crate) fn suspend() -> Self {
        Self(LOOK.take())
    }
}

impl Drop for LookScope {
    fn drop(&mut self) {
        LOOK.replace(self.0.take());
    }
}

pub(crate) fn look_read<T: Clone, E>(
    select: fn(&mut Look) -> &mut Answers<T>,
    root: &std::path::Path,
    question: impl FnOnce() -> String,
    read: impl FnOnce() -> Result<T, E>,
) -> Result<T, E> {
    if LOOK.with_borrow(Option::is_none) {
        return read();
    }
    let key = (root.to_owned(), question());
    let cached = LOOK.with_borrow_mut(|look| {
        select(look.as_mut()?)
            .get(&key)
            .filter(|(at, _)| at.elapsed() < Duration::from_secs(60))
            .map(|(_, answer)| answer.clone())
    });
    if let Some(answer) = cached {
        return Ok(answer);
    }
    let at = Instant::now();
    let answer = read()?;
    LOOK.with_borrow_mut(|look| {
        if let Some(look) = look {
            select(look).insert(key, (at, answer.clone()));
        }
    });
    Ok(answer)
}

/// BUG-1594: the message a forge lookup carries when the scoped
/// [`with_forge_lookup_timeout`] ceiling killed it. Rendered by `aida show`
/// as "timed out" rather than a generic unreachable so the output says
/// exactly why the PR/MR state is unknown (PRIN-5).
// trace:BUG-1594 | ai:claude
pub(crate) const FORGE_LOOKUP_TIMED_OUT: &str = "forge lookup timed out";

thread_local! {
    // trace:BUG-1594 | ai:claude
    pub(crate) static FORGE_LOOKUP_TIMEOUT: std::cell::Cell<Option<std::time::Duration>> =
        const { std::cell::Cell::new(None) };
}

thread_local! {
    static FORGE_LOOKUP_DEADLINE: std::cell::Cell<Option<Instant>> =
        const { std::cell::Cell::new(None) };
}

pub(crate) fn forge_lookup_deadline() -> Option<Instant> {
    FORGE_LOOKUP_DEADLINE.with(|deadline| deadline.get())
}

#[cfg(test)]
pub(crate) fn set_forge_lookup_deadline_for_test(end: Instant) {
    FORGE_LOOKUP_DEADLINE.set(Some(end));
}

// Keep one budget across aliases, pagination, and executable probes in a
// rework lookup. Existing per-command ceilings can further tighten it.
// trace:STORY-2690 | ai:codex
pub(crate) fn with_forge_lookup_deadline<T>(budget: Duration, read: impl FnOnce() -> T) -> T {
    with_forge_lookup_deadline_at(Instant::now().checked_add(budget), read)
}

// trace:TASK-3653 | ai:codex
pub(crate) fn with_forge_lookup_deadline_at<T>(
    end: Option<Instant>,
    read: impl FnOnce() -> T,
) -> T {
    let deadline = match (end, forge_lookup_deadline()) {
        (Some(inner), Some(outer)) => Some(inner.min(outer)),
        (inner, outer) => inner.or(outer),
    };
    let previous = FORGE_LOOKUP_DEADLINE.with(|cell| cell.replace(deadline));
    struct Restore(Option<Instant>);
    impl Drop for Restore {
        fn drop(&mut self) {
            FORGE_LOOKUP_DEADLINE.with(|cell| cell.set(self.0));
        }
    }
    let _restore = Restore(previous);
    // The stored-credential `git config` read a remote command makes before
    // it runs shares the same deadline. trace:TASK-3792 | ai:claude
    aida_core::git_ops::with_config_read_deadline(deadline, read)
}

/// BUG-1594: run `f` with every open-change forge lookup it makes (`gh pr
/// list` / `glab api`) bounded by `timeout`. Scoped rather than global so
/// interactive read surfaces (`aida show`) get a hard ceiling while the
/// orchestrator's phase probes keep their existing unbounded semantics.
// trace:BUG-1594 | ai:claude
pub(crate) fn with_forge_lookup_timeout<T>(
    timeout: std::time::Duration,
    f: impl FnOnce() -> T,
) -> T {
    let prev = FORGE_LOOKUP_TIMEOUT.with(|c| c.replace(Some(timeout)));
    struct Restore(Option<std::time::Duration>);
    impl Drop for Restore {
        fn drop(&mut self) {
            let prev = self.0;
            FORGE_LOOKUP_TIMEOUT.with(|c| c.set(prev));
        }
    }
    let _restore = Restore(prev);
    f()
}

// trace:BUG-2730 | ai:codex
pub(crate) fn remaining_call_budget(limit: Duration) -> std::io::Result<Duration> {
    let remaining = forge_lookup_deadline()
        .map(|end| end.saturating_duration_since(Instant::now()).min(limit))
        .unwrap_or(limit);
    if remaining.is_zero() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::TimedOut,
            "read deadline expired",
        ));
    }
    Ok(remaining)
}

/// Run a subprocess reached by a scoped read, keeping ordinary output
/// semantics for callers outside the deadline.
// trace:TASK-3792 | ai:codex
pub(crate) fn deadline_output(
    mut cmd: std::process::Command,
    unbounded: impl FnOnce(&mut std::process::Command) -> std::io::Result<std::process::Output>,
) -> std::io::Result<std::process::Output> {
    match forge_lookup_deadline() {
        Some(deadline) => output_before(cmd, deadline),
        None if tracks(&cmd) => cmd.output_at_launch(record),
        None => unbounded(&mut cmd),
    }
}

/// Run `cmd` killing its process group at `deadline`; an expired deadline
/// never spawns it.
// trace:TASK-3792 | ai:claude
fn output_before(
    mut cmd: std::process::Command,
    deadline: Instant,
) -> std::io::Result<std::process::Output> {
    let remaining = deadline.saturating_duration_since(Instant::now());
    if remaining.is_zero() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::TimedOut,
            "read deadline expired",
        ));
    }
    cmd.stdin(std::process::Stdio::null());
    match command_output_with_timeout_detail(cmd, remaining) {
        BoundedCommandOutput::Completed(out) => Ok(out),
        BoundedCommandOutput::TimedOut => Err(std::io::Error::new(
            std::io::ErrorKind::TimedOut,
            "read deadline expired",
        )),
        BoundedCommandOutput::SpawnFailed => {
            Err(std::io::Error::other("could not spawn subprocess"))
        }
    }
}

/// BUG-1594: spawn a forge-CLI lookup honoring the scoped
/// [`with_forge_lookup_timeout`] ceiling. `Ok(None)` means the call was
/// killed at the ceiling; `Err` is a spawn failure; with no scoped ceiling
/// this is exactly `Command::output()`.
// trace:BUG-1594 | ai:claude
pub(crate) fn forge_lookup_output(
    mut cmd: std::process::Command,
) -> std::io::Result<Option<std::process::Output>> {
    let per_command = FORGE_LOOKUP_TIMEOUT.with(|c| c.get());
    let remaining = forge_lookup_deadline().map(|d| d.saturating_duration_since(Instant::now()));
    let timeout = match (per_command, remaining) {
        (Some(per_command), Some(remaining)) => Some(per_command.min(remaining)),
        (per_command, remaining) => per_command.or(remaining),
    };
    match timeout {
        Some(timeout) if timeout.is_zero() => Ok(None),
        // trace:BUG-1735 | ai:claude
        None if tracks(&cmd) => cmd.output_at_launch(record).map(Some),
        None => cmd.output_retrying_etxtbsy().map(Some),
        Some(timeout) => {
            let started = std::time::Instant::now();
            match command_output_with_timeout(cmd, timeout) {
                Some(out) => Ok(Some(out)),
                None if started.elapsed() >= timeout => Ok(None),
                None => Err(std::io::Error::other("could not spawn the forge CLI")),
            }
        }
    }
}

// trace:BUG-3162 | ai:codex
#[test]
fn bug_3162_look_expires() {
    let _scope = LookScope::enter();
    let root = std::path::Path::new(".");
    let read = |id| {
        look_read(
            |look| &mut look.checks,
            root,
            || "head".into(),
            || {
                Ok::<_, ()>(crate::forge::CommitChecks {
                    sha: id,
                    checks: vec![],
                })
            },
        )
        .unwrap()
        .sha
    };
    assert_eq!(read("first".into()), "first");
    assert_eq!(read("second".into()), "first");
    LOOK.with_borrow_mut(|look| {
        let answers = &mut look.as_mut().unwrap().checks;
        answers.values_mut().next().unwrap().0 -= Duration::from_secs(60);
    });
    assert_eq!(read("third".into()), "third");
}

/// Resolve the `glab` (GitLab CLI) binary, mirroring `resolve_gh_binary`'s
/// PATH-walk + sanity-spawn (BUG-74/79). Wired into the forge call sites in
/// follow-on STORY-621 slices. trace:STORY-621 | ai:claude
#[allow(dead_code)] // wired into call sites in follow-on STORY-621 slices
pub(crate) fn resolve_glab_binary() -> Option<std::path::PathBuf> {
    resolve_forge_binary("glab", "AIDA_TEST_GLAB_BINARY", "AIDA_DEBUG_GLAB")
}

#[cfg(all(test, unix))]
mod resolve_gh_binary_tests {
    use super::*;
    use crate::{is_executable, resolve_gh_binary};
    use std::os::unix::fs::PermissionsExt;
    use tempfile::TempDir;

    // These tests run in exact single-test children. A shared writer mutex
    // alone cannot protect other tests' unlocked executable lookups.
    /// Prepend a directory only inside the isolated test child.
    // trace:BUG-1994 | ai:codex
    // trace:TASK-1532 | ai:agy
    fn scoped_prepend_path(dir: &std::path::Path) -> impl Drop {
        crate::test_env::EnvVarGuard::prepend_path(dir)
    }

    fn make_executable(path: &std::path::Path) {
        crate::test_exec::write_executable(path, "#!/bin/sh\necho gh fake\n");
    }

    fn make_non_executable(path: &std::path::Path) {
        std::fs::write(path, "not executable\n").unwrap();
        let mut perms = std::fs::metadata(path).unwrap().permissions();
        perms.set_mode(0o644);
        std::fs::set_permissions(path, perms).unwrap();
    }

    /// PATH walk picks up gh even when the system gh isn't on PATH.
    /// Critical regression guard for BUG-74. trace:BUG-74 | ai:claude
    #[test]
    fn finds_gh_via_path() {
        // trace:BUG-1994 | ai:codex
        if crate::test_env::run_path_isolated_test() {
            return;
        }
        let tmp = TempDir::new().unwrap();
        let gh = tmp.path().join("gh");
        make_executable(&gh);
        let _g = scoped_prepend_path(tmp.path());
        let resolved = resolve_gh_binary().expect("expected to find fake gh on PATH");
        assert_eq!(
            std::fs::canonicalize(&resolved).unwrap(),
            std::fs::canonicalize(&gh).unwrap()
        );
    }

    /// PATH walk ignores non-executable files named gh. trace:BUG-74
    #[test]
    fn rejects_non_executable() {
        // trace:BUG-1994 | ai:codex
        if crate::test_env::run_path_isolated_test() {
            return;
        }
        let tmp = TempDir::new().unwrap();
        let gh = tmp.path().join("gh");
        make_non_executable(&gh);
        let _g = scoped_prepend_path(tmp.path());
        let resolved = resolve_gh_binary();
        drop(_g);
        // We may still pick up a real system gh via the absolute-path
        // fallback — but we should NOT have picked up our broken fake.
        if let Some(p) = resolved {
            assert_ne!(
                std::fs::canonicalize(&p).unwrap(),
                std::fs::canonicalize(&gh).unwrap()
            );
        }
    }

    #[test]
    fn is_executable_checks_perm_bit() {
        let tmp = TempDir::new().unwrap();
        let path = tmp.path().join("x");
        make_executable(&path);
        assert!(is_executable(&path));
        make_non_executable(&path);
        assert!(!is_executable(&path));
    }

    #[test]
    fn is_executable_rejects_dirs() {
        let tmp = TempDir::new().unwrap();
        assert!(!is_executable(tmp.path()));
    }

    #[test]
    fn is_executable_rejects_missing() {
        let tmp = TempDir::new().unwrap();
        assert!(!is_executable(&tmp.path().join("nope")));
    }

    /// BUG-79: a file that passes is_executable but whose spawn fails
    /// (broken interpreter line) is not returned — we fall back to the
    /// next candidate or return None. trace:BUG-79 | ai:claude
    #[test]
    fn rejects_is_executable_but_spawn_fails() {
        // trace:BUG-1994 | ai:codex
        if crate::test_env::run_path_isolated_test() {
            return;
        }
        let tmp = TempDir::new().unwrap();
        let bad = tmp.path().join("gh");
        // Shebang points at a non-existent interpreter, so spawn errors
        // with ENOENT even though is_executable returns true.
        crate::test_exec::write_executable(
            &bad,
            "#!/this/interpreter/does/not/exist\necho should never run\n",
        );
        assert!(is_executable(&bad));

        let _g = scoped_prepend_path(tmp.path());
        let resolved = resolve_gh_binary();
        drop(_g);
        // Either None (no other gh) or some other path — never the broken one.
        if let Some(p) = resolved {
            assert_ne!(
                std::fs::canonicalize(&p).unwrap(),
                std::fs::canonicalize(&bad).unwrap()
            );
        }
    }

    /// BUG-79: when PATH has a broken candidate followed by a working one,
    /// the working one wins. trace:BUG-79 | ai:claude
    #[test]
    fn falls_back_past_broken_to_working() {
        // trace:BUG-1994 | ai:codex
        if crate::test_env::run_path_isolated_test() {
            return;
        }
        let broken_dir = TempDir::new().unwrap();
        let good_dir = TempDir::new().unwrap();

        let broken = broken_dir.path().join("gh");
        crate::test_exec::write_executable(&broken, "#!/this/does/not/exist\n");

        let good = good_dir.path().join("gh");
        make_executable(&good);

        // Prepend BOTH dirs so the broken one is hit first, then the good
        // one. Order matters: broken_dir wins on lookup order.
        let combined = std::path::PathBuf::from(format!(
            "{}:{}",
            broken_dir.path().display(),
            good_dir.path().display()
        ));
        let _g = scoped_prepend_path(&combined);
        let resolved = resolve_gh_binary().expect("should fall back to the working gh");
        drop(_g);
        assert_eq!(
            std::fs::canonicalize(&resolved).unwrap(),
            std::fs::canonicalize(&good).unwrap()
        );
    }
}
