//! Atomic file writes — stage in a sibling temp file, then `rename(2)` it
//! over the target.
//!
//! POSIX (and Windows) `rename` is atomic for the *content* the reader
//! observes: a successful read can never see a half-written or
//! byte-interleaved file. Under a write race the failure mode degrades from
//! torn, unparseable content — the corruption BUG-228 hit on a role TOML
//! file when two `aida` processes interleaved their bytes — to a clean
//! last-writer-wins.
//!
//! Use [`write_atomic`] instead of `std::fs::write` on any path that more
//! than one `aida` process (or thread) can touch at once. The autonomous
//! drain workflow runs several `aida` processes concurrently as a matter of
//! course, so the dispenser counters, session manifests, and node registry
//! are all routinely contended.
//!
//! ## Windows: the transient-open caveat
//!
//! POSIX `rename(2)` is atomic for the *open* too — a concurrent `open`
//! always sees old-or-new. Windows file replacement
//! (`MoveFileExW` / `ReplaceFileW`) has a brief window where a reader's
//! `CreateFile` racing a writer's atomic replace can fail with
//! `ERROR_ACCESS_DENIED` (`PermissionDenied`) or `ERROR_FILE_NOT_FOUND`
//! (`NotFound`). The *content* invariant still holds — these are
//! "couldn't open it at all," not "opened a torn version." A retry
//! immediately succeeds. BUG-246 surfaced this in the
//! `concurrent_writers_never_tear_the_file` test on `windows-latest`.
//!
//! Use [`read_atomic`] for reads of paths that may be racing a
//! [`write_atomic`]: on Windows it wraps `std::fs::read_to_string` in a
//! bounded retry over those two transient errors. On Linux / macOS they are
//! never transient — `NotFound` means the file is really absent and
//! `PermissionDenied` is a real permission problem — so the retry is
//! compiled out there and every error returns immediately. Production code
//! paths the autonomous drain hits — the dispenser counter,
//! agreed-counters, the node registry, object-store YAML, session
//! manifests, the workspace manifest — all read through `read_atomic`.

// trace:TASK-346 | ai:claude
// trace:TASK-331 | ai:claude
// trace:BUG-1660 | ai:claude

use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

/// Wall-clock retry budget for [`read_atomic`]. The Windows transient
/// rename-race window closes in microseconds, so this is multiple orders of
/// magnitude more than required. Exhausting it means the error is real, not
/// transient.
//
// BUG-1654: the budget used to be an attempt count (200 × 1 ms). On a loaded
// runner every `thread::sleep` overshoots, so 200 "1 ms" sleeps took over
// 2 s. The primary bound is now this deadline, measured from the first
// attempt; the attempt cap below is only a secondary ceiling.
// trace:TASK-346 | ai:claude
// trace:BUG-1654 | ai:claude
const READ_ATOMIC_BUDGET: Duration = Duration::from_millis(200);

/// Backoff between [`read_atomic`] retries.
const READ_ATOMIC_BACKOFF: Duration = Duration::from_millis(1);

/// Secondary ceiling on [`read_atomic`] attempts, so a clock that never
/// advances (or sleeps that return early) still terminates.
// trace:BUG-1654 | ai:claude
const READ_ATOMIC_MAX_ATTEMPTS: u32 = 200;

/// Process-global counter making every staging temp name unique, so two
/// threads of the *same* process racing the same target never collide on
/// the temp path (the PID alone only disambiguates across processes).
static STAGING_SEQ: AtomicU64 = AtomicU64::new(0);

/// Create a staging file for `path` that did not exist before, taking the
/// next `seq` number while a name is taken (a file or link left by an earlier
/// process with this PID), for at most 16 names. Taken names are not touched.
// trace:BUG-2795 | ai:claude
#[cfg(unix)]
fn create_staging(
    path: &Path,
    mode: u32,
    seq: &AtomicU64,
) -> std::io::Result<(std::path::PathBuf, std::fs::File)> {
    use std::os::unix::fs::OpenOptionsExt as _;
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true).mode(mode);
    let exists = std::io::ErrorKind::AlreadyExists;
    for _ in 0..16 {
        let n = seq.fetch_add(1, Ordering::Relaxed);
        let tmp = path.with_extension(format!("tmp.{}.{}", std::process::id(), n));
        match options.open(&tmp) {
            Err(e) if e.kind() == exists => {}
            opened => return opened.map(|file| (tmp, file)),
        }
    }
    let taken = format!("{}: 16 staging file names are taken", path.display());
    Err(std::io::Error::new(exists, taken))
}

/// Write `content` to `path` atomically.
///
/// Stages the content in a sibling temp file, then `rename`s it over the
/// target. The temp name carries the writer's PID plus a process-global
/// sequence number so neither two processes nor two threads racing the same
/// target collide on the staging path. On any error the temp file is cleaned
/// up so a failed write leaves no litter behind.
///
/// Drop-in replacement for [`std::fs::write`] on concurrent-writer paths —
/// same `(path, content)` shape, same `io::Result`.
// trace:TASK-331 | ai:claude
pub fn write_atomic(path: &Path, content: impl AsRef<[u8]>) -> std::io::Result<()> {
    let seq = STAGING_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp = path.with_extension(format!("tmp.{}.{}", std::process::id(), seq));
    if let Err(e) = std::fs::write(&tmp, content) {
        let _ = std::fs::remove_file(&tmp);
        return Err(e);
    }
    if let Err(e) = std::fs::rename(&tmp, path) {
        let _ = std::fs::remove_file(&tmp);
        return Err(e);
    }
    Ok(())
}

/// Permission bits for a file whose reader refuses it when anyone but its
/// owner may write it (the ID counter and its binding).
// trace:BUG-2555 | ai:claude
pub const OWNER_WRITABLE_MODE: u32 = 0o644;

/// [`write_atomic`] with the target's permission bits set to `mode`, whatever
/// the process umask is.
///
/// `std::fs::write` creates a file as `0666 & !umask`, so under a umask of
/// 002 the replacement is group-writable. Here the staging file's mode is set
/// on its open handle before it is renamed over the target, so the target
/// never exists with any other mode. Elsewhere than Unix this is
/// [`write_atomic`].
// trace:BUG-2555 | ai:claude
pub fn write_atomic_mode(path: &Path, content: impl AsRef<[u8]>, mode: u32) -> std::io::Result<()> {
    write_atomic_mode_owner(path, content, mode, None)
}

/// [`write_atomic_mode`] that also gives the staging file `owner` (uid, gid)
/// before it is renamed over the target, so the target never exists with
/// another owner and a refused `chown` leaves the original file untouched.
/// The `chown` runs only when the staged owner differs. Elsewhere than Unix
/// `owner` is ignored.
// trace:STORY-2838 | ai:claude
pub fn write_atomic_mode_owner(
    path: &Path,
    content: impl AsRef<[u8]>,
    mode: u32,
    owner: Option<(u32, u32)>,
) -> std::io::Result<()> {
    write_mode_owner_seq(path, content, mode, owner, &STAGING_SEQ)
}

/// [`write_atomic_mode_owner`] with the staging sequence as a parameter.
// trace:BUG-2795 | ai:claude
fn write_mode_owner_seq(
    path: &Path,
    content: impl AsRef<[u8]>,
    mode: u32,
    owner: Option<(u32, u32)>,
    seq: &AtomicU64,
) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        use std::io::Write as _;
        use std::os::unix::fs::MetadataExt as _;
        use std::os::unix::fs::PermissionsExt as _;
        // Permission bits only: a set-id or sticky bit is never carried over.
        let mode = mode & 0o777;
        // On error nothing was created, so there is nothing to remove.
        let (tmp, mut file) = create_staging(path, mode, seq)?;
        let staged = (|| {
            // The umask masked the mode the file was created with.
            file.set_permissions(std::fs::Permissions::from_mode(mode))?;
            file.write_all(content.as_ref())?;
            if let Some((uid, gid)) = owner {
                let staged = file.metadata()?;
                if (staged.uid(), staged.gid()) != (uid, gid) {
                    std::os::unix::fs::fchown(&file, Some(uid), Some(gid))?;
                    // chown clears set-id bits; put the asked-for mode back.
                    file.set_permissions(std::fs::Permissions::from_mode(mode))?;
                }
            }
            drop(file);
            std::fs::rename(&tmp, path)
        })();
        if staged.is_err() {
            let _ = std::fs::remove_file(&tmp);
        }
        staged
    }
    #[cfg(not(unix))]
    {
        let _ = (mode, owner, seq);
        write_atomic(path, content)
    }
}

/// [`write_atomic`] for a config file: the one writer every `.aida/`
/// config edit goes through. In an adopted worktree it refuses a file the
/// adoption projection owns (or may own, behind an unreadable manifest),
/// so an edit never overwrites shared policy; elsewhere it is
/// [`write_atomic`].
// trace:STORY-1741 | ai:claude
pub fn write_config_atomic(path: &Path, content: impl AsRef<[u8]>) -> std::io::Result<()> {
    #[cfg(all(unix, feature = "native"))]
    crate::adoption_projection::refuse_owned_write(path)
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::PermissionDenied, format!("{e:#}")))?;
    write_atomic(path, content)
}

/// `.gitignore` patterns that hide [`write_atomic`] staging files inside a
/// git requirements store.
///
/// One pattern per store subtree an atomic writer actually touches, plus the
/// store-root oplog. Deliberately NOT a bare `*.tmp.*`: these lines are the
/// single source for all three store-creation paths (`workspace::init_workspace`,
/// `aida init --sibling`, and the `aida doctor` repair for an older store), and
/// keeping them anchored means the rule can only ever describe store content —
/// a user file named `notes.tmp.txt` stays visible.
///
/// Add a line here when a new store subtree starts writing through
/// [`write_atomic`]; `workspace` has the `git check-ignore` test that proves
/// the set still covers every staging name.
// trace:BUG-1677 | ai:claude
pub const STORE_STAGING_IGNORE_PATTERNS: &[&str] = &[
    "objects/**/*.tmp.*",
    "registry/**/*.tmp.*",
    "schedule/**/*.tmp.*",
    "mailbox/**/*.tmp.*",
    "oplog.tmp.*",
    // trace:STORY-1742 | ai:claude
    "metadata.tmp.*",
];

/// [`STORE_STAGING_IGNORE_PATTERNS`] as a commented `.gitignore` block, newline
/// terminated, ready to append to a store's tracked `.gitignore`.
// trace:BUG-1677 | ai:claude
pub fn store_staging_ignore_block() -> String {
    let mut out = String::from("# Atomic-write staging files (temp+rename) — never tracked\n");
    for pattern in STORE_STAGING_IGNORE_PATTERNS {
        out.push_str(pattern);
        out.push('\n');
    }
    out
}

/// Read `path` to a `String`, retrying transient open failures that occur
/// while a concurrent [`write_atomic`] is replacing the file on Windows.
///
/// Drop-in replacement for [`std::fs::read_to_string`] on paths that may be
/// racing an atomic write — same `Path` input, same `io::Result<String>`
/// output. The retry catches the two `CreateFile` failure modes Windows
/// surfaces during the brief `MoveFileExW` / `ReplaceFileW` window
/// (`PermissionDenied` = `ERROR_ACCESS_DENIED`, `NotFound` =
/// `ERROR_FILE_NOT_FOUND`); every other error returns immediately.
///
/// On Linux / macOS `rename(2)` is atomic for the open too, so those errors
/// are never transient there: `read_atomic` returns every error, including
/// `NotFound` for a missing file, on the first attempt with no waiting.
///
/// On Windows a genuinely missing file still surfaces as `NotFound` — the
/// retry is bounded by a wall-clock deadline (about 200 ms, plus at most one
/// sleep's overshoot) and a secondary attempt cap, so an exhausted retry
/// returns the last error and callers' existing missing-file handling works
/// unchanged.
// trace:TASK-346 | ai:claude
// trace:BUG-1660 | ai:claude
pub fn read_atomic(path: &Path) -> std::io::Result<String> {
    read_atomic_with(
        path,
        RETRY_TRANSIENT_OPENS,
        Instant::now,
        std::thread::sleep,
    )
}

/// Whether this platform can surface transient `NotFound` /
/// `PermissionDenied` opens while a concurrent atomic rename is in flight.
/// Only Windows file replacement has that window.
// trace:BUG-1660 | ai:claude
const RETRY_TRANSIENT_OPENS: bool = cfg!(windows);

/// Retry policy for [`read_atomic`]: an error is worth retrying only when
/// the platform has the transient-open window and the error is one of the
/// two kinds that window produces.
// trace:BUG-1660 | ai:claude
fn is_transient_open_error(kind: std::io::ErrorKind, retry_transient_opens: bool) -> bool {
    retry_transient_opens
        && matches!(
            kind,
            std::io::ErrorKind::PermissionDenied | std::io::ErrorKind::NotFound
        )
}

/// [`read_atomic`] with an injectable retry policy, clock and sleep, so the
/// Windows wall-clock budget can be tested deterministically on every
/// platform against overshooting sleeps.
// trace:BUG-1654 | ai:claude
// trace:BUG-1660 | ai:claude
fn read_atomic_with(
    path: &Path,
    retry_transient_opens: bool,
    mut now: impl FnMut() -> Instant,
    mut sleep: impl FnMut(Duration),
) -> std::io::Result<String> {
    let deadline = now() + READ_ATOMIC_BUDGET;
    let mut attempts = 0u32;
    loop {
        match std::fs::read_to_string(path) {
            Ok(s) => return Ok(s),
            Err(e) if is_transient_open_error(e.kind(), retry_transient_opens) => {
                attempts += 1;
                let remaining = deadline.saturating_duration_since(now());
                if remaining.is_zero() || attempts >= READ_ATOMIC_MAX_ATTEMPTS {
                    return Err(e);
                }
                sleep(READ_ATOMIC_BACKOFF.min(remaining));
            }
            Err(e) => return Err(e),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{
        is_transient_open_error, read_atomic, read_atomic_with, write_atomic, READ_ATOMIC_BACKOFF,
        READ_ATOMIC_BUDGET, READ_ATOMIC_MAX_ATTEMPTS, RETRY_TRANSIENT_OPENS,
    };
    use std::cell::Cell;
    use std::collections::HashSet;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Arc;

    // write_atomic replaces content cleanly and leaves no temp file behind.
    // An existing target's mode does not survive: the replacement has exactly
    // the mode asked for.
    // trace:BUG-2555 | ai:claude
    #[cfg(unix)]
    #[test]
    fn write_atomic_mode_sets_the_mode_it_is_given() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("counter.toml");
        let mode =
            |path: &std::path::Path| std::fs::metadata(path).unwrap().permissions().mode() & 0o777;
        super::write_atomic_mode(&path, "one", 0o644).unwrap();
        assert_eq!(mode(&path), 0o644);
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o666)).unwrap();
        super::write_atomic_mode(&path, "two", 0o644).unwrap();
        assert_eq!(mode(&path), 0o644);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "two");
        super::write_atomic_mode(&path, "three", 0o600).unwrap();
        assert_eq!(mode(&path), 0o600);
        let litter: Vec<_> = std::fs::read_dir(dir.path()).unwrap().flatten().collect();
        assert_eq!(litter.len(), 1, "no staging file is left behind");
    }

    // A setuid or setgid mode comes back as its permission bits alone, with
    // the owner kept, changed (to another group of this process, when one can
    // be handed out) or not given. trace:STORY-2838 | ai:claude
    #[cfg(unix)]
    #[test]
    fn write_atomic_mode_owner_never_sets_set_id_or_sticky_bits() {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("settings.json");
        write_atomic(&path, "original").unwrap();
        let (uid, gid) = std::fs::metadata(&path)
            .map(|m| (m.uid(), m.gid()))
            .unwrap();
        let mut groups = vec![0 as libc::gid_t; 64];
        // SAFETY: the buffer holds `groups.len()` entries.
        let n = unsafe { libc::getgroups(groups.len() as i32, groups.as_mut_ptr()) };
        groups.truncate(n.max(0) as usize);
        let other = groups.into_iter().find(|g| *g != gid);
        for mode in [0o4755, 0o2644, 0o7755] {
            let mut owners = vec![None, Some((uid, gid))];
            owners.extend(other.map(|g| Some((uid, g))));
            for owner in owners {
                std::fs::set_permissions(&path, std::fs::Permissions::from_mode(mode)).unwrap();
                let changed = owner.is_some_and(|o| o.1 != gid);
                let written = super::write_atomic_mode_owner(&path, "x", mode, owner);
                if changed && written.is_err() {
                    continue; // this group cannot be handed out here
                }
                written.unwrap();
                let got = std::fs::metadata(&path).unwrap().mode() & 0o7777;
                assert_eq!(got, mode & 0o777, "mode {mode:o} owner {owner:?}");
                super::write_atomic_mode_owner(&path, "x", 0o644, Some((uid, gid))).unwrap();
            }
        }
    }

    // The owner is set on the staged copy before the rename: keeping the
    // current owner replaces the file, and an owner the process may not hand
    // out (root, from a non-root run) is refused with the original intact and
    // no staging file left. Run as root, the hand-over succeeds instead.
    // trace:STORY-2838 | ai:claude
    #[cfg(unix)]
    #[test]
    fn write_atomic_mode_owner_sets_the_owner_before_the_rename() {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("settings.json");
        write_atomic(&path, "original").unwrap();
        let meta = std::fs::metadata(&path).unwrap();
        let mine = (meta.uid(), meta.gid());
        super::write_atomic_mode_owner(&path, "kept", 0o600, Some(mine)).unwrap();
        let meta = std::fs::metadata(&path).unwrap();
        assert_eq!((meta.uid(), meta.gid()), mine);
        assert_eq!(meta.permissions().mode() & 0o7777, 0o600);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "kept");

        let result = super::write_atomic_mode_owner(&path, "root", 0o600, Some((0, 0)));
        if mine.0 == 0 {
            result.unwrap();
            assert_eq!(std::fs::metadata(&path).unwrap().uid(), 0);
        } else {
            assert!(
                result.is_err(),
                "a non-root run cannot hand the file to root"
            );
            assert_eq!(std::fs::read_to_string(&path).unwrap(), "kept");
            assert_eq!(std::fs::metadata(&path).unwrap().uid(), mine.0);
        }
        let litter: Vec<_> = std::fs::read_dir(dir.path()).unwrap().flatten().collect();
        assert_eq!(litter.len(), 1, "no staging file is left behind");
    }

    // A taken staging name is skipped and never changed or removed.
    // trace:BUG-2795 | ai:claude
    #[cfg(unix)]
    mod bug_2795 {
        use std::os::unix::fs::PermissionsExt;
        use std::{fs, io, path::Path, path::PathBuf};

        fn write(path: &Path) -> io::Result<()> {
            super::super::write_mode_owner_seq(path, "new", 0o644, None, &0.into())
        }

        fn is_old(path: &Path) -> bool {
            let mode = fs::metadata(path).unwrap().permissions().mode() & 0o777;
            mode == 0o640 && fs::read(path).unwrap() == b"old"
        }

        // A directory, its target path, and the first `taken` staging names.
        fn setup(taken: u32) -> (tempfile::TempDir, PathBuf, Vec<PathBuf>) {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("t.toml");
            let name = |n| path.with_extension(format!("tmp.{}.{n}", std::process::id()));
            let names: Vec<_> = (0..taken).map(name).collect();
            for name in &names {
                fs::write(name, "old").unwrap();
                fs::set_permissions(name, fs::Permissions::from_mode(0o640)).unwrap();
            }
            (dir, path, names)
        }

        #[test]
        fn leftover_file_is_kept() {
            let (_dir, path, names) = setup(1);
            write(&path).unwrap();
            assert_eq!(fs::read(&path).unwrap(), b"new");
            assert!(is_old(&names[0]), "the leftover file changed");
        }

        #[test]
        fn leftover_link_is_kept() {
            let (dir, path, names) = setup(1);
            let other = dir.path().join("other");
            fs::rename(&names[0], &other).unwrap();
            std::os::unix::fs::symlink(&other, &names[0]).unwrap();
            write(&path).unwrap();
            assert_eq!(fs::read(&path).unwrap(), b"new");
            assert!(is_old(&other), "the link's target changed");
            assert_eq!(fs::read_link(&names[0]).unwrap(), other);
        }

        #[test]
        fn all_names_taken_is_refused() {
            let (_dir, path, names) = setup(16);
            fs::write(&path, "target").unwrap();
            let err = write(&path).unwrap_err();
            assert_eq!(err.kind(), io::ErrorKind::AlreadyExists);
            assert!(err.to_string().contains("t.toml: 16 "), "{err}");
            assert_eq!(fs::read(&path).unwrap(), b"target");
            assert!(names.iter().all(|name| name.exists() && is_old(name)));
        }

        #[test]
        fn failed_rename_removes_only_its_own_file() {
            let (dir, path, names) = setup(1);
            fs::create_dir_all(path.join("child")).unwrap();
            let err = write(&path).unwrap_err();
            assert_ne!(err.kind(), io::ErrorKind::AlreadyExists, "no rename");
            assert!(is_old(&names[0]), "the leftover file changed");
            assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 2);
        }
    }

    #[test]
    fn replaces_content_no_leftovers() {
        let dir = tempfile::tempdir().unwrap();
        let sub = dir.path().join("state");
        std::fs::create_dir_all(&sub).unwrap();
        let path = sub.join("dispenser.toml");
        write_atomic(&path, "first").unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "first");
        write_atomic(&path, "second").unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "second");
        let leftovers: Vec<_> = std::fs::read_dir(&sub)
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| e.file_name().to_string_lossy().contains("tmp"))
            .collect();
        assert!(leftovers.is_empty(), "atomic write left a temp file behind");
    }

    // Accepts both &str and owned String / &[u8] — the same content shapes
    // the converted call sites pass (toml/yaml serialize -> String).
    #[test]
    fn accepts_str_string_and_bytes() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("f");
        write_atomic(&path, "borrowed").unwrap();
        write_atomic(&path, String::from("owned")).unwrap();
        write_atomic(&path, b"bytes".as_slice()).unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "bytes");
    }

    // read_atomic returns the file contents unchanged on the happy path —
    // it is a drop-in for fs::read_to_string when the file is stable.
    #[test]
    fn read_atomic_reads_existing_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("state.toml");
        write_atomic(&path, "key = \"value\"").unwrap();
        assert_eq!(read_atomic(&path).unwrap(), "key = \"value\"");
    }

    // A genuinely missing file surfaces NotFound on every platform. On
    // Windows that happens after the ~200 ms retry budget exhausts; the
    // deterministic budget cases are `bug_1654_*` below. The generous 2 s
    // bound keeps this portable.
    #[test]
    fn read_atomic_returns_notfound_when_missing() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("does-not-exist");
        let start = std::time::Instant::now();
        let err = read_atomic(&path).expect_err("missing file must error");
        let elapsed = start.elapsed();
        assert_eq!(
            err.kind(),
            std::io::ErrorKind::NotFound,
            "missing file should surface as NotFound after retry exhaustion"
        );
        assert!(
            elapsed < std::time::Duration::from_secs(2),
            "retry budget should be bounded, got {elapsed:?}"
        );
    }

    // BUG-1660: on Linux / macOS a missing file is never transient, so
    // read_atomic returns NotFound on the first attempt without waiting out
    // the retry budget. The real-clock bound is 50 ms — a quarter of the
    // 200 ms budget the old retry spent — leaving slack for a loaded runner;
    // the zero-sleep test below is the deterministic proof.
    // trace:BUG-1660 | ai:claude
    #[cfg(not(windows))]
    #[test]
    fn bug_1660_missing_file_returns_immediately_on_unix() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("does-not-exist");
        let start = std::time::Instant::now();
        let err = read_atomic(&path).expect_err("missing file must error");
        let elapsed = start.elapsed();
        assert_eq!(err.kind(), std::io::ErrorKind::NotFound);
        assert!(
            elapsed < std::time::Duration::from_millis(50),
            "missing-file read should not wait out the retry budget, took {elapsed:?}"
        );
    }

    // BUG-1660: the platform policy drives read_atomic. Off Windows no error
    // kind is retried, so the production path never sleeps; on Windows the
    // two transient-open kinds are retried and nothing else is.
    // trace:BUG-1660 | ai:claude
    #[test]
    fn bug_1660_retry_policy_per_platform() {
        use std::io::ErrorKind;
        assert_eq!(RETRY_TRANSIENT_OPENS, cfg!(windows));
        for kind in [ErrorKind::NotFound, ErrorKind::PermissionDenied] {
            assert!(is_transient_open_error(kind, true), "{kind:?}");
            assert!(!is_transient_open_error(kind, false), "{kind:?}");
            assert_eq!(
                is_transient_open_error(kind, RETRY_TRANSIENT_OPENS),
                cfg!(windows)
            );
        }
        for kind in [
            ErrorKind::InvalidData,
            ErrorKind::Other,
            ErrorKind::IsADirectory,
        ] {
            assert!(!is_transient_open_error(kind, true), "{kind:?}");
            assert!(!is_transient_open_error(kind, false), "{kind:?}");
        }
    }

    // BUG-1660: with the retry disabled (the Unix policy) a missing file
    // errors on the first attempt — the injected sleep is never called and
    // the clock is only read for the deadline.
    // trace:BUG-1660 | ai:claude
    #[test]
    fn bug_1660_no_retry_policy_never_sleeps() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("does-not-exist");
        let err = read_atomic_with(&path, false, std::time::Instant::now, |d| {
            panic!("no-retry policy must not sleep, asked for {d:?}")
        })
        .expect_err("missing file must error");
        assert_eq!(err.kind(), std::io::ErrorKind::NotFound);
    }

    // BUG-1654: the budget is wall-clock, not an attempt count. A fake clock
    // whose every "1 ms" sleep actually advances 50 ms (a badly loaded
    // runner) must stop at the deadline — a handful of attempts — instead of
    // running all 200 attempts (10 s of virtual time). Deterministic: no real
    // sleeping, no dependence on the host's scheduler.
    // trace:BUG-1654 | ai:claude
    #[test]
    fn bug_1654_budget_holds_when_sleeps_overshoot() {
        const OVERSHOOT: std::time::Duration = std::time::Duration::from_millis(50);
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("does-not-exist");
        let start = std::time::Instant::now();
        let virtual_elapsed = Cell::new(std::time::Duration::ZERO);
        let sleeps = Cell::new(0u32);
        let err = read_atomic_with(
            &path,
            true,
            || start + virtual_elapsed.get(),
            |requested| {
                assert!(
                    requested <= READ_ATOMIC_BACKOFF,
                    "backoff grew: {requested:?}"
                );
                sleeps.set(sleeps.get() + 1);
                virtual_elapsed.set(virtual_elapsed.get() + OVERSHOOT);
            },
        )
        .expect_err("missing file must error");
        assert_eq!(err.kind(), std::io::ErrorKind::NotFound);
        // Bounded by the deadline plus at most one overshooting sleep.
        assert!(
            virtual_elapsed.get() <= READ_ATOMIC_BUDGET + OVERSHOOT,
            "wall-clock budget exceeded: {:?}",
            virtual_elapsed.get()
        );
        // 200 ms / 50 ms per sleep = 4 sleeps, not 199.
        assert_eq!(sleeps.get(), 4, "retry should stop at the deadline");
    }

    // BUG-1654: with an accurate clock the full nominal budget is still
    // spent retrying (backoff semantics unchanged), and a clock that never
    // advances still terminates at the secondary attempt cap.
    // trace:BUG-1654 | ai:claude
    #[test]
    fn bug_1654_accurate_and_frozen_clocks_keep_backoff_semantics() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("does-not-exist");
        let start = std::time::Instant::now();

        // Accurate clock: each sleep advances exactly what was requested.
        let elapsed = Cell::new(std::time::Duration::ZERO);
        let sleeps = Cell::new(0u32);
        let err = read_atomic_with(
            &path,
            true,
            || start + elapsed.get(),
            |d| {
                sleeps.set(sleeps.get() + 1);
                elapsed.set(elapsed.get() + d);
            },
        )
        .expect_err("missing file must error");
        assert_eq!(err.kind(), std::io::ErrorKind::NotFound);
        assert_eq!(sleeps.get(), READ_ATOMIC_MAX_ATTEMPTS - 1);
        assert!(elapsed.get() <= READ_ATOMIC_BUDGET);

        // Frozen clock: the attempt cap is the backstop.
        let frozen_sleeps = Cell::new(0u32);
        let err = read_atomic_with(
            &path,
            true,
            || start,
            |_| frozen_sleeps.set(frozen_sleeps.get() + 1),
        )
        .expect_err("missing file must error");
        assert_eq!(err.kind(), std::io::ErrorKind::NotFound);
        assert_eq!(frozen_sleeps.get(), READ_ATOMIC_MAX_ATTEMPTS - 1);
    }

    // BUG-1654: a file that appears mid-retry (the Windows transient window
    // closing) is read successfully through the injected path.
    // trace:BUG-1654 | ai:claude
    #[test]
    fn bug_1654_transient_missing_file_is_read_after_retry() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("appears.toml");
        let start = std::time::Instant::now();
        let elapsed = Cell::new(std::time::Duration::ZERO);
        let got = read_atomic_with(
            &path,
            true,
            || start + elapsed.get(),
            |d| {
                elapsed.set(elapsed.get() + d);
                if elapsed.get() >= std::time::Duration::from_millis(3) {
                    write_atomic(&path, "ok").unwrap();
                }
            },
        )
        .expect("file appears within the budget");
        assert_eq!(got, "ok");
    }

    // Concurrent-writer storm against read_atomic — the helper itself, not
    // an inline retry loop in the reader. Every observed content is one of
    // the writers' payloads (no torn read), and the reader never panics on
    // a transient open (the helper's whole point on Windows). Mirrors
    // `concurrent_writers_never_tear_the_file` but exercises the public
    // helper end-to-end. trace:TASK-346 | ai:claude
    #[test]
    fn read_atomic_handles_concurrent_writes() {
        const WRITERS: usize = 6;
        const ROUNDS: usize = 50;
        let dir = tempfile::tempdir().unwrap();
        let path = Arc::new(dir.path().join("racy.toml"));

        let payloads: Vec<String> = (0..WRITERS)
            .map(|i| format!("writer-{:02}-", i).repeat(128))
            .collect();
        let valid: HashSet<String> = payloads.iter().cloned().collect();
        write_atomic(&path, payloads[0].as_str()).unwrap();

        let stop = Arc::new(AtomicBool::new(false));
        let reader = {
            let path = Arc::clone(&path);
            let stop = Arc::clone(&stop);
            std::thread::spawn(move || {
                while !stop.load(Ordering::Relaxed) {
                    let observed = read_atomic(&path)
                        .expect("read_atomic must absorb transient open failures");
                    assert!(
                        valid.contains(&observed),
                        "reader observed a torn write ({} bytes)",
                        observed.len()
                    );
                }
            })
        };

        let writers: Vec<_> = (0..WRITERS)
            .map(|i| {
                let path = Arc::clone(&path);
                let payload = payloads[i].clone();
                std::thread::spawn(move || {
                    for _ in 0..ROUNDS {
                        write_atomic(&path, payload.as_str()).unwrap();
                    }
                })
            })
            .collect();

        for w in writers {
            w.join().unwrap();
        }
        stop.store(true, Ordering::Relaxed);
        reader.join().unwrap();
    }

    // AC6: concurrent-writer stress test. N threads hammer one path; a reader
    // thread checks every observed state is one COMPLETE written value, never
    // a byte-interleaved mix. A bare `std::fs::write` fails this — that is the
    // exact torn-write corruption BUG-228 hit.
    #[test]
    fn concurrent_writers_never_tear_the_file() {
        const WRITERS: usize = 8;
        const ROUNDS: usize = 60;
        let dir = tempfile::tempdir().unwrap();
        let path = Arc::new(dir.path().join("contended.toml"));

        // Distinct, equal-length payloads: a torn write yields content that
        // matches none of them, so the reader's set membership check catches
        // any interleaving unambiguously.
        let payloads: Vec<String> = (0..WRITERS)
            .map(|i| format!("writer-{:02}-", i).repeat(256))
            .collect();
        let valid: HashSet<String> = payloads.iter().cloned().collect();
        write_atomic(&path, payloads[0].as_str()).unwrap();

        let stop = Arc::new(AtomicBool::new(false));
        let reader = {
            let path = Arc::clone(&path);
            let stop = Arc::clone(&stop);
            std::thread::spawn(move || {
                let mut reads = 0u64;
                while !stop.load(Ordering::Relaxed) {
                    // A concurrent open can transiently fail on Windows
                    // (ERROR_ACCESS_DENIED / ERROR_FILE_NOT_FOUND) while a
                    // writer's atomic rename is in flight — POSIX rename has
                    // no such window. That is not a torn write, so retry it;
                    // a torn write surfaces instead as a *successful* read of
                    // out-of-set content, caught by the assert below.
                    // trace:BUG-246 | ai:claude
                    let observed = {
                        let mut attempts = 0u32;
                        loop {
                            match std::fs::read_to_string(&*path) {
                                Ok(s) => break s,
                                Err(e)
                                    if matches!(
                                        e.kind(),
                                        std::io::ErrorKind::PermissionDenied
                                            | std::io::ErrorKind::NotFound
                                    ) =>
                                {
                                    attempts += 1;
                                    assert!(
                                        attempts < 200,
                                        "reader: transient read failure persisted: {e}"
                                    );
                                    std::thread::sleep(std::time::Duration::from_millis(1));
                                }
                                Err(e) => {
                                    panic!("reader: unexpected read error: {e}")
                                }
                            }
                        }
                    };
                    assert!(
                        valid.contains(&observed),
                        "reader observed a torn write ({} bytes)",
                        observed.len()
                    );
                    reads += 1;
                }
                reads
            })
        };

        let writers: Vec<_> = (0..WRITERS)
            .map(|i| {
                let path = Arc::clone(&path);
                let payload = payloads[i].clone();
                std::thread::spawn(move || {
                    for _ in 0..ROUNDS {
                        write_atomic(&path, payload.as_str()).unwrap();
                    }
                })
            })
            .collect();

        for w in writers {
            w.join().unwrap();
        }
        stop.store(true, Ordering::Relaxed);
        reader.join().unwrap();

        // No staging temp files survive the storm.
        let leftovers: Vec<_> = std::fs::read_dir(dir.path())
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| e.file_name().to_string_lossy().contains("tmp"))
            .collect();
        assert!(
            leftovers.is_empty(),
            "concurrent writes left temp files behind"
        );
    }

    // AC7: grep guard. The known-concurrent write paths converted by TASK-331
    // must not regress to a bare `fs::write` — atomic rename is the only safe
    // shape there. Scans production code (everything before the test module)
    // and fails loudly with a nudge toward write_atomic.
    #[test]
    fn known_concurrent_paths_stay_atomic() {
        // Files whose production write paths TASK-331 converted. Their test
        // modules legitimately use fs::write for fixtures, so only the code
        // before the first `#[cfg(test)]` is scanned.
        const CONCURRENT_FILES: &[&str] =
            &["src/dispenser.rs", "src/git_ops.rs", "src/registry.rs"];
        let crate_root = env!("CARGO_MANIFEST_DIR");
        for rel in CONCURRENT_FILES {
            let path = std::path::Path::new(crate_root).join(rel);
            let src = std::fs::read_to_string(&path)
                .unwrap_or_else(|e| panic!("guard cannot read {}: {e}", path.display()));
            let production = src.split("#[cfg(test)]").next().unwrap_or(&src);
            for (n, line) in production.lines().enumerate() {
                if line.trim_start().starts_with("//") {
                    continue;
                }
                assert!(
                    !line.contains("fs::write("),
                    "{}:{} uses a bare fs::write on a known-concurrent path — \
                     use aida_core::write_atomic instead (torn-write race, TASK-331)",
                    rel,
                    n + 1
                );
            }
        }
    }

    // TASK-346: grep guard for the *read* side. The contended production
    // reads converted to `read_atomic` must not regress to a bare
    // `fs::read_to_string` — on Windows a concurrent `write_atomic` makes
    // those transiently fail with PermissionDenied/NotFound. Scans the
    // same production-code-only slice and fails loudly with a nudge
    // toward read_atomic.
    #[test]
    fn known_concurrent_paths_use_read_atomic() {
        // Files whose production read paths TASK-346 converted. Each reads
        // a path that pairs with a `write_atomic` writer (its own, or
        // git's rename-based plumbing on the orphan store).
        const CONCURRENT_READ_FILES: &[&str] = &[
            "src/dispenser.rs",
            "src/git_ops.rs",
            "src/registry.rs",
            "src/object_store.rs",
            "src/workspace.rs",
        ];
        let crate_root = env!("CARGO_MANIFEST_DIR");
        for rel in CONCURRENT_READ_FILES {
            let path = std::path::Path::new(crate_root).join(rel);
            let src = std::fs::read_to_string(&path)
                .unwrap_or_else(|e| panic!("guard cannot read {}: {e}", path.display()));
            let production = src.split("#[cfg(test)]").next().unwrap_or(&src);
            for (n, line) in production.lines().enumerate() {
                if line.trim_start().starts_with("//") {
                    continue;
                }
                assert!(
                    !line.contains("fs::read_to_string("),
                    "{}:{} uses a bare fs::read_to_string on a \
                     known-concurrent path — use aida_core::read_atomic instead \
                     (Windows transient-open race, TASK-346)",
                    rel,
                    n + 1
                );
            }
        }
    }
}
