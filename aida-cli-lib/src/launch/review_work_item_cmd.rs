//! Bounded host execution for user-configured `work_item_cmd` providers (`STORY-HOME-910`).
//!
//! Lives under `launch/` so dynamic argv child construction stays inside the audited
//! launcher boundary (`STORY-2326`), enforces wall-clock timeout and stdout cap via
//! `bounded_process`, and strips AIDA session grant/role authority variables so external
//! tracker scripts never inherit AIDA control authority.
// trace:STORY-b6b1278890774ef993d2ebc327862470-910 | ai:antigravity

use crate::bounded_process::{command_output_with_timeout_capped, BoundedCommandOutput};
use anyhow::{bail, Result};
use std::path::Path;
use std::process::Command;
use std::time::Duration;

/// Execute a user-configured `[work_item_cmd]` argv with `key` appended as the last argument.
/// Returns `Ok(Some(stdout))` on exit 0 with non-empty stdout within `output_cap`.
// trace:STORY-b6b1278890774ef993d2ebc327862470-910 | ai:antigravity
pub(crate) fn run_user_work_item_cmd(
    project_root: &Path,
    argv: &[String],
    key: &str,
    timeout: Duration,
    output_cap: usize,
) -> Result<Option<Vec<u8>>> {
    if argv.is_empty() {
        return Ok(None);
    }
    let mut cmd = Command::new(&argv[0]);
    for arg in &argv[1..] {
        cmd.arg(arg);
    }
    cmd.arg(key).current_dir(project_root);
    // Strip AIDA authority/grant environment variables so external work-item helper scripts
    // cannot inherit AIDA session grants or impersonate a privileged seat.
    let env = aida_core::exec_context::Environment::capture();
    for (k, _) in env.to_pairs() {
        if let Some(name) = k.to_str() {
            if name.starts_with("AIDA_") {
                cmd.env_remove(name);
            }
        }
    }

    match command_output_with_timeout_capped(cmd, timeout, output_cap as u64) {
        BoundedCommandOutput::Completed(out) => {
            if !out.status.success() || out.stdout.is_empty() {
                return Ok(None);
            }
            if out.stdout.len() > output_cap {
                bail!(
                    "work-item custom provider output exceeded {} KiB cap",
                    output_cap / 1024
                );
            }
            Ok(Some(out.stdout))
        }
        BoundedCommandOutput::TimedOut => {
            bail!(
                "work-item custom provider timed out after {}s",
                timeout.as_secs()
            )
        }
        BoundedCommandOutput::SpawnFailed => Ok(None),
    }
}
