// trace:BUG-2956 | ai:claude
use super::{extract_failure_lines, read_job_log, strip_escapes};

/// A `gh` that answers job-log reads the way gh 2.105 does: without the flag
/// it refuses a log containing escape sequences; with it, the coloured log.
#[cfg(unix)]
fn fake_gh(dir: &std::path::Path, knows_flag: bool) -> std::path::PathBuf {
    let cli = dir.join("fake-gh");
    let (refuse, with, without) = match knows_flag {
        true => ("the response contains terminal escape sequences; pass --allow-escape-sequences to output it anyway", "log", "refuse"),
        false => ("unknown flag: --allow-escape-sequences", "refuse", "log"),
    };
    let script = format!(
        "#!/bin/sh\nlog() {{ printf 'ok\\n\\033[1m\\033[31mtest queue::tests::drains ... FAILED\\033[0m\\n'; exit 0; }}\n\
         refuse() {{ echo '{refuse}' >&2; exit 1; }}\n\
         case \"$*\" in\n  *actions/jobs/7/logs*--allow-escape-sequences*|*--allow-escape-sequences*actions/jobs/7/logs*) {with} ;;\n  \
         *actions/jobs/7/logs*) {without} ;;\nesac\nexit 2\n"
    );
    crate::test_exec::write_executable(&cli, &script);
    cli
}

#[cfg(unix)]
fn failing_tests(cli: &std::path::Path, dir: &std::path::Path) -> Vec<String> {
    let log = crate::forge::job_log_tail(cli, dir, 7).unwrap();
    crate::land::stalls::test_names(&extract_failure_lines(&log))
}

#[cfg(unix)]
#[test]
fn bug_2956_a_coloured_job_log_gh_refuses_without_the_flag_yields_the_clean_test_name() {
    let dir = tempfile::tempdir().unwrap();
    let cli = fake_gh(dir.path(), true);
    assert_eq!(failing_tests(&cli, dir.path()), ["queue::tests::drains"]);
}

#[cfg(unix)]
#[test]
fn bug_2956_a_gh_without_the_flag_is_asked_again_without_it() {
    let dir = tempfile::tempdir().unwrap();
    let cli = fake_gh(dir.path(), false);
    assert_eq!(failing_tests(&cli, dir.path()), ["queue::tests::drains"]);
}

#[test]
fn bug_2956_any_other_failure_is_not_retried() {
    let mut calls = Vec::new();
    let read = read_job_log(|flags| {
        calls.push(flags.len());
        Err::<String, _>("HTTP 404: Not Found")
    });
    assert_eq!(read, Err("HTTP 404: Not Found"));
    assert_eq!(calls, [1]);
}

#[test]
fn bug_2956_ansi_wrapped_failed_lines_are_matched_after_stripping() {
    let log = "\x1b]8;;https://x\x07link\x1b]8;;\x1b\\\n\
               2026-12-12T01:02:03.0000000Z \x1b[31mtest foo ... FAILED\x1b[0m\n\
               \x1b[1;31mFAIL\x1b[0m [   0.5s] aida-cli-lib bar::baz\n";
    let clean = strip_escapes(log);
    assert!(!clean.contains('\x1b'), "{clean:?}");
    assert!(clean.starts_with("link\n"), "{clean:?}");
    let lines = extract_failure_lines(&clean);
    assert_eq!(
        lines,
        [
            "test foo ... FAILED",
            "FAIL [   0.5s] aida-cli-lib bar::baz"
        ]
    );
    assert!(extract_failure_lines(log).is_empty(), "the codes hid both");
    assert_eq!(
        strip_escapes("\x1b]8;;open\ntest a ... FAILED"),
        "\ntest a ... FAILED"
    );
}
