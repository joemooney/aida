// trace:TASK-3874 | ai:claude
use super::*;

// A `gh` whose `--version` stalls must not hold the risk lookup past its
// limit: finding the program shares the lookup's one deadline.
#[test]
fn task_3874_stalled_gh_version_probe_stays_within_risk_lookup_limit() {
    if crate::test_env::run_path_isolated_test() {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let bin = dir.path().join("bin");
    std::fs::create_dir(&bin).unwrap();
    crate::test_exec::write_executable(
        &bin.join("gh"),
        "#!/bin/sh\nif [ \"$1\" = --version ]; then exec /bin/sleep 10; fi\nexit 1\n",
    );
    let bin_str = bin.to_str().unwrap();
    let _env = crate::test_env::EnvVarsGuard::apply(&[
        ("AIDA_TEST_GH_BINARY", None),
        ("PATH", Some(bin_str)),
        ("AIDA_TEST_FORGE_FALLBACK_DIRS", Some(bin_str)),
    ]);
    let limit = std::time::Duration::from_secs(1);
    let started = std::time::Instant::now();
    let base = review_risk_pr_base_within(
        dir.path(),
        "https://github.com/acme/widgets.git",
        7,
        "0123456789abcdef0123456789abcdef01234567",
        limit,
    );
    let elapsed = started.elapsed();
    assert_eq!(base, None);
    assert!(
        elapsed < limit + std::time::Duration::from_secs(2),
        "risk lookup took {elapsed:?} with a stalled gh --version"
    );
}
