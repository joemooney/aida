use std::io::{Error, ErrorKind};

/// Classify a failed `fs2` try-lock without assuming that every platform maps
/// its native contention code to `WouldBlock`.
// trace:BUG-1303 | ai:codex
pub fn is_lock_contended(error: &Error) -> bool {
    is_lock_contended_against(error, &fs2::lock_contended_error())
}

fn is_lock_contended_against(error: &Error, contended: &Error) -> bool {
    error.kind() == ErrorKind::WouldBlock
        || error
            .raw_os_error()
            .zip(contended.raw_os_error())
            .is_some_and(|(actual, expected)| actual == expected)
}

/// Concurrent unlocks can shift the procfs scan index past a still-held row.
pub(crate) fn scan_lock_rows<T>(mut scan: impl FnMut() -> Option<Vec<T>>) -> Vec<T> {
    for _ in 0..5 {
        let Some(rows) = scan() else { break };
        if !rows.is_empty() {
            return rows;
        }
    }
    Vec::new()
}

/// PIDs holding (not waiting for) a flock on device `dev`, inode `ino`, as
/// `/proc/locks` lists them: `N: FLOCK ADVISORY WRITE <pid> <maj>:<min>:<ino> ...`
/// with major/minor in hex. Blocked waiters (`N: -> FLOCK ...`) are skipped.
// trace:BUG-2703 | ai:claude
pub fn flock_holders(locks: &str, dev: u64, ino: u64) -> Vec<u32> {
    let major = ((dev >> 8) & 0xfff) | ((dev >> 32) & !0xfff);
    let minor = (dev & 0xff) | ((dev >> 12) & 0xffff_ff00);
    let mut pids = Vec::new();
    for line in locks.lines() {
        let fields: Vec<&str> = line.split_whitespace().collect();
        if fields.len() < 6 || fields[1] != "FLOCK" {
            continue;
        }
        let mut id = fields[5].split(':');
        let (Some(maj), Some(min), Some(inode), None) =
            (id.next(), id.next(), id.next(), id.next())
        else {
            continue;
        };
        if u64::from_str_radix(maj, 16) == Ok(major)
            && u64::from_str_radix(min, 16) == Ok(minor)
            && inode.parse::<u64>() == Ok(ino)
        {
            if let Ok(pid) = fields[4].parse::<u32>() {
                if !pids.contains(&pid) {
                    pids.push(pid);
                }
            }
        }
    }
    pids
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classifies_windows_raw_lock_violation_on_linux_ci() {
        let error = Error::from_raw_os_error(33);
        let windows_contended = Error::from_raw_os_error(33);
        assert!(is_lock_contended_against(&error, &windows_contended));
    }

    #[test]
    fn rejects_non_contention_failures() {
        assert!(!is_lock_contended_against(
            &Error::new(ErrorKind::Interrupted, "signal"),
            &Error::from_raw_os_error(33),
        ));
        assert!(!is_lock_contended_against(
            &Error::new(ErrorKind::PermissionDenied, "denied"),
            &Error::from_raw_os_error(33),
        ));
    }
}
