// trace:TASK-4013 | ai:codex
use std::io;
use std::path::Path;
use std::process::{Child, Command};
use std::sync::OnceLock;

static RECORDER: OnceLock<fn()> = OnceLock::new();

pub(crate) fn install(recorder: fn()) {
    let _ = RECORDER.set(recorder);
}

pub(crate) fn launch(cmd: &mut Command) -> io::Result<Child> {
    let child = cmd.spawn()?;
    if Path::new(cmd.get_program()).file_name() == Some("gh".as_ref()) {
        if let Some(record) = RECORDER.get() {
            record();
        }
    }
    Ok(child)
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::cell::Cell;
    use std::os::unix::fs::PermissionsExt;

    thread_local! {
        static CALLS: Cell<usize> = const { Cell::new(0) };
    }

    #[test]
    fn task4013_counts_only_successful_gh_launches() {
        install(|| CALLS.with(|calls| calls.set(calls.get() + 1)));
        let dir = tempfile::tempdir().unwrap();
        assert!(launch(&mut Command::new(dir.path().join("gh"))).is_err());
        assert_eq!(CALLS.get(), 0, "missing gh");
        for (name, expected) in [("other", 0), ("gh", 1)] {
            let script = dir.path().join(name);
            std::fs::write(&script, "#!/bin/sh\nexit 0\n").unwrap();
            std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o700)).unwrap();
            let mut child = launch(&mut Command::new(script)).unwrap();
            child.wait().unwrap();
            assert_eq!(CALLS.get(), expected, "{name}");
        }
    }
}
