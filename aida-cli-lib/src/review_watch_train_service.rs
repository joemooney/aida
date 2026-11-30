//! Train service using the same binding and supervision as review-watch.
// trace:STORY-2691 | ai:codex
use super::service::HostAuthority;
const TRAIN: bool = true;
include!("advisor_loop_service.rs");

// trace:STORY-3131 | ai:codex
pub(crate) fn drought_status(root: &Path) -> Result<String> {
    let Some(service) = directory(root, false)?
        .as_ref()
        .map(read)
        .transpose()?
        .flatten()
    else {
        return Ok("auto-train controller: no service receipt".into());
    };
    let exit = service
        .last_exit
        .map_or_else(|| "unknown".into(), |code| code.to_string());
    let error = service
        .last_exit_error
        .as_deref()
        .unwrap_or("none recorded");
    Ok(format!("auto-train last exit: {exit}; last error: {error}"))
}

// Attach the worker's own reason before the supervisor reaps it and records the exit.
pub(super) fn note_worker_error(root: &Path, error: &anyhow::Error) -> Result<()> {
    if let Some(dir) = directory(root, false)? {
        let _lock = dir.admission_lock("recording auto-train exit error")?;
        if let Some(mut service) = read(&dir)? {
            if service.worker.as_ref() == Some(&Identity::current()?) {
                service.worker_error = Some(bounded_diagnostic(&format!("{error:#}")));
                write(&dir, &service)?;
            }
        }
    }
    Ok(())
}

// trace:BUG-2746 | ai:codex
#[test]
fn bug2746_train_member_selection_alert() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let dir = Store::open(root, "github:github.com/owner/repo")
        .unwrap()
        .dir;
    let at = Utc::now().timestamp() - 120;
    let pid = std::process::id();
    let start = aida_core::proc_identity::ProcIdentity::capture(pid)
        .unwrap()
        .starttime;
    let _lock = dir
        .admission_lock_with(|file| {
            writeln!(file, "{pid} {start} {at} review-watch updating PR-4502")
        })
        .unwrap();
    // The busy reader names the holder only when its best-effort read of
    // /proc/locks shows exactly this PID on the inode; parallel tests taking
    // and dropping flocks can make one read miss it. Record the refusal that
    // carries the holder line, retrying a bounded number of times (each
    // attempt already waits out lock()'s retry window, so no sleep).
    // trace:TASK-3929 | ai:claude
    let holder = "review-watch updating PR-4502, age ";
    for _ in 0..3 {
        let error = (0..10)
            .map(|_| select_train_members(root, &[1], false).err().unwrap())
            .find(|error| format!("{error:#}").contains(holder))
            .expect("member selection never reported the holder's activity");
        train::record_pass_failure(root, error).unwrap();
    }
    let body = failure_state(root).unwrap().alert.unwrap().message.body;
    let (_, age) = body.split_once(holder).unwrap();
    let age: i64 = age.split_once('s').unwrap().0.parse().unwrap();
    assert!((120..=Utc::now().timestamp() - at).contains(&age));
}
