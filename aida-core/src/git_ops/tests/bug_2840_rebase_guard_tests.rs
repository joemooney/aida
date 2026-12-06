use super::*;

// trace:BUG-2840 | ai:claude

fn run(repo: &Path, args: &[&str]) -> String {
    let out = git(repo, args).unwrap();
    assert!(out.success, "git {args:?}: {}", out.stderr);
    out.stdout
}

fn write_commit(repo: &Path, file: &str, body: &str, message: &str) {
    std::fs::write(repo.join(file), body).unwrap();
    run(repo, &["add", file]);
    run(repo, &["commit", "-q", "-m", message]);
}

/// A repository on `aida-store` stopped mid-rebase onto `up`: the first pick
/// applied, the second conflicts. Returns the branch tip before the rebase.
fn stop_mid_rebase(repo: &Path) -> String {
    let started = git(
        repo,
        &[
            "-c",
            "maintenance.auto=false",
            "-c",
            "gc.auto=0",
            "rebase",
            "up",
        ],
    )
    .unwrap();
    assert!(!started.success, "rebase should stop on the conflict");
    assert!(rebase_in_progress(repo));
    run(repo, &["rev-parse", "ORIG_HEAD"])
}

fn diverged_store(dir: &Path) -> PathBuf {
    let repo = dir.join("store");
    home_fixture_init(&repo).unwrap();
    configure_user(&repo, "Test", "test@example.com").unwrap();
    run(&repo, &["checkout", "-q", "-b", "aida-store"]);
    write_commit(&repo, "shared.txt", "base\n", "base");
    run(&repo, &["branch", "up"]);
    write_commit(&repo, "local.txt", "local\n", "local only");
    write_commit(&repo, "shared.txt", "local\n", "local edit");
    run(&repo, &["checkout", "-q", "up"]);
    write_commit(&repo, "shared.txt", "upstream\n", "upstream edit");
    run(&repo, &["checkout", "-q", "aida-store"]);
    repo
}

fn assert_restored(repo: &Path, tip: &str) {
    assert!(!rebase_in_progress(repo), "rebase must not survive");
    assert_eq!(
        run(repo, &["symbolic-ref", "--short", "HEAD"]),
        "aida-store"
    );
    assert_eq!(run(repo, &["rev-parse", "HEAD"]), tip);
}

#[test]
fn bug_2840_guard_aborts_an_interrupted_rebase_on_panic() {
    let dir = tempfile::tempdir().unwrap();
    let repo = diverged_store(dir.path());
    let tip = stop_mid_rebase(&repo);
    let unwound = std::panic::catch_unwind(|| {
        let _guard = RebaseAbortGuard { repo: &repo };
        panic!("pull interrupted mid-rebase");
    });
    assert!(unwound.is_err());
    assert_restored(&repo, &tip);
}

#[test]
fn bug_2840_stale_rebase_with_free_lock_is_recovered_with_backup_ref() {
    let dir = tempfile::tempdir().unwrap();
    let repo = diverged_store(dir.path());
    let tip = stop_mid_rebase(&repo);
    let stranded = run(&repo, &["rev-parse", "HEAD"]);
    assert_ne!(stranded, tip, "the first pick moved the detached HEAD");

    let mut ran = false;
    crate::db::with_store_write_lock(&repo, || {
        ran = true;
        Ok(())
    })
    .expect("a stranded rebase with no live owner is recovered");
    assert!(ran);
    assert_restored(&repo, &tip);
    let backups = run(
        &repo,
        &[
            "for-each-ref",
            "--format=%(objectname)",
            "refs/backup/aida-store-rebase-*",
        ],
    );
    assert_eq!(backups, stranded, "backup ref keeps the stranded HEAD");
}

#[test]
fn bug_2840_rebase_under_a_live_lock_keeps_the_refusal() {
    let dir = tempfile::tempdir().unwrap();
    let repo = diverged_store(dir.path());
    crate::db::with_store_write_lock(&repo, || {
        // This holder is the live owner of the rebase it starts.
        stop_mid_rebase(&repo);
        let err = crate::db::with_store_write_lock(&repo, || Ok(())).unwrap_err();
        assert!(format!("{err:#}").contains("rebase in progress"), "{err:#}");
        assert!(rebase_in_progress(&repo), "a live owner's rebase is kept");
        assert!(!has_backup_ref(&repo));
        run(&repo, &["rebase", "--abort"]);
        Ok(())
    })
    .unwrap();
}

fn has_backup_ref(repo: &Path) -> bool {
    !run(repo, &["for-each-ref", "refs/backup/"]).is_empty()
}
