// trace:TASK-3429 | ai:codex
//! Retry helpers for transient process spawn failures.
//!
//! On Unix, executing a file fails with `ETXTBSY` while any process holds it
//! open for writing. A concurrent fork can briefly inherit that descriptor,
//! so retrying the spawn handles the race for both real commands and parallel
//! test fixtures. trace:BUG-463 trace:BUG-468 | ai:claude

use std::{io, process::Output};

const ETXTBSY_MAX_RETRIES: usize = 5;
const ETXTBSY_RETRY_DELAY: std::time::Duration = std::time::Duration::from_millis(50);

#[cfg(unix)]
fn is_etxtbsy(error: &std::io::Error) -> bool {
    error.raw_os_error() == Some(libc::ETXTBSY)
}

#[cfg(not(unix))]
fn is_etxtbsy(_error: &std::io::Error) -> bool {
    false
}

// trace:BUG-1202 | ai:codex
/// Run per-attempt setup together with the operation that may be retried.
pub fn retrying_etxtbsy<T>(
    mut operation: impl FnMut() -> std::io::Result<T>,
) -> std::io::Result<T> {
    for retry in 0..=ETXTBSY_MAX_RETRIES {
        match operation() {
            Ok(value) => return Ok(value),
            Err(error) if is_etxtbsy(&error) && retry < ETXTBSY_MAX_RETRIES => {
                std::thread::sleep(ETXTBSY_RETRY_DELAY);
            }
            Err(error) => return Err(error),
        }
    }
    unreachable!("bounded retry loop always returns")
}

pub fn command_output_retrying_etxtbsy(
    command: &mut std::process::Command,
) -> std::io::Result<std::process::Output> {
    retrying_etxtbsy(|| command.output())
}

pub fn command_status_retrying_etxtbsy(
    command: &mut std::process::Command,
) -> std::io::Result<std::process::ExitStatus> {
    retrying_etxtbsy(|| command.status())
}

/// The same bounded `ETXTBSY` retry as the free functions above, reachable as a
/// method so an existing builder chain is routed by renaming its terminal call
/// (`.output()` -> `.output_retrying_etxtbsy()`) instead of being wrapped in a
/// function call and re-indented.
///
/// Implemented for [`std::process::Command`] and nothing else, so applying the
/// rename to some other type's `.output()` fails to compile rather than quietly
/// changing behaviour. `spawn_retrying_etxtbsy` is the method the free functions
/// never had: without it a `.spawn()` site has no remedy at all.
// trace:BUG-1735 | ai:claude
pub trait RetryEtxtbsy {
    fn output_retrying_etxtbsy(&mut self) -> std::io::Result<std::process::Output>;
    fn status_retrying_etxtbsy(&mut self) -> std::io::Result<std::process::ExitStatus>;
    fn spawn_retrying_etxtbsy(&mut self) -> std::io::Result<std::process::Child>;
    /// Capture output with default stdio and run `launched` once, after spawn succeeds.
    fn output_at_launch(&mut self, launched: impl FnOnce()) -> io::Result<Output>;
}

impl RetryEtxtbsy for std::process::Command {
    fn output_retrying_etxtbsy(&mut self) -> std::io::Result<std::process::Output> {
        retrying_etxtbsy(|| self.output())
    }

    fn status_retrying_etxtbsy(&mut self) -> std::io::Result<std::process::ExitStatus> {
        retrying_etxtbsy(|| self.status())
    }

    fn spawn_retrying_etxtbsy(&mut self) -> std::io::Result<std::process::Child> {
        retrying_etxtbsy(|| self.spawn())
    }

    fn output_at_launch(&mut self, launched: impl FnOnce()) -> io::Result<Output> {
        use std::process::Stdio;
        self.stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let child = self.spawn_retrying_etxtbsy()?;
        launched();
        child.wait_with_output()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(unix)]
    #[test]
    fn retry_helper_retries_etxtbsy_until_success() {
        let mut attempts = 0;
        let result = retrying_etxtbsy(|| {
            attempts += 1;
            if attempts <= 2 {
                Err(std::io::Error::from_raw_os_error(libc::ETXTBSY))
            } else {
                Ok("started")
            }
        });

        assert_eq!(result.unwrap(), "started");
        assert_eq!(attempts, 3);
    }
}
