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
            // A link, not a written script: nothing is open for writing at the exec (ETXTBSY).
            let program = dir.path().join(name);
            std::os::unix::fs::symlink("/bin/true", &program).unwrap();
            let mut child = launch(&mut Command::new(program)).unwrap();
            child.wait().unwrap();
            assert_eq!(CALLS.get(), expected, "{name}");
        }

        // Checked-in scripts, not /bin/true or /bin/false: newer coreutils
        // refuse to run under another name such as `gh`.
        const EXIT_0: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/exit-0.sh");
        const EXIT_1: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/exit-1.sh");
        let mut failures = Vec::new();
        for (case, name, target, expected) in [
            ("missing gh", "gh", None, 0),
            ("gh exits 0", "gh", Some(EXIT_0), 1),
            ("gh exits 1", "gh", Some(EXIT_1), 1),
            ("other program", "other", Some("/bin/true"), 0),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let program = dir.path().join(name);
            if let Some(target) = target {
                std::os::unix::fs::symlink(target, &program).unwrap();
            }
            let program = program.to_str().unwrap();
            CALLS.set(0);
            crate::actions::run_argv("test", &[program.to_owned()]);
            let actions = CALLS.replace(0);
            let _ = crate::dispatch::run_child(program, &[]);
            for (path, actual) in [
                ("actions::run_argv", actions),
                ("dispatch::run_child", CALLS.get()),
            ] {
                if actual != expected {
                    failures.push(format!("{path}, {case}: got {actual}, expected {expected}"));
                }
            }
        }
        assert!(failures.is_empty(), "{}", failures.join("\n"));
    }
}
