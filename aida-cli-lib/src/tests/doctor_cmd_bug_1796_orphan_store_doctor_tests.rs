// trace:TASK-3780 | ai:codex
use super::*;
use std::path::Path;

fn git(path: &Path, args: &[&str]) {
    git_at(path, args, 0);
}

fn git_at(path: &Path, args: &[&str], minutes_ago: i64) {
    let when = chrono::Utc::now().timestamp() - minutes_ago * 60;
    let output = crate::test_git::git_command()
        .env("GIT_COMMITTER_DATE", format!("@{when} +0000"))
        .arg("-C")
        .arg(path)
        .args(args)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

fn fixture() -> tempfile::TempDir {
    let temp = tempfile::tempdir().unwrap();
    let remote = temp.path().join("remote.git");
    let seed = temp.path().join("seed");
    let project = temp.path();
    let store = project.join(".aida-store");
    crate::test_git::commit_fixture(project);
    std::fs::create_dir_all(&remote).unwrap();
    std::fs::create_dir_all(&seed).unwrap();
    git(
        &remote,
        &["init", "--bare", "--initial-branch=aida-store", "--quiet"],
    );
    git(&seed, &["init", "--initial-branch=aida-store", "--quiet"]);
    git(&seed, &["config", "user.email", "test@example.com"]);
    git(&seed, &["config", "user.name", "Test"]);
    std::fs::write(seed.join("base"), "base\n").unwrap();
    git(&seed, &["add", "."]);
    git(&seed, &["commit", "-m", "base", "--quiet"]);
    git(
        &seed,
        &["remote", "add", "origin", remote.to_str().unwrap()],
    );
    git(&seed, &["push", "-u", "origin", "aida-store", "--quiet"]);
    git(
        project,
        &[
            "clone",
            remote.to_str().unwrap(),
            store.to_str().unwrap(),
            "--quiet",
        ],
    );
    git(&store, &["config", "user.email", "test@example.com"]);
    git(&store, &["config", "user.name", "Test"]);
    git(
        project,
        &["remote", "add", "origin", remote.to_str().unwrap()],
    );
    temp
}

#[test]
fn doctor_reports_orphan_store_ahead_commit_count() {
    // trace:BUG-1796.ac18732d | ai:codex
    let temp = fixture();
    let project = temp.path();
    let store = project.join(".aida-store");
    for n in 1..=3 {
        std::fs::write(store.join(format!("local-{n}")), "local\n").unwrap();
        git(&store, &["add", "."]);
        git_at(
            &store,
            &["commit", "-m", &format!("local {n}"), "--quiet"],
            180,
        );
    }

    let finding = scan_remote_drift(project)
        .findings
        .into_iter()
        .find(|finding| finding.id == "orphan-store-ahead-of-origin")
        .expect("doctor reports the local store commits missing from origin");
    assert!(
        finding.summary.contains("3 commits ahead"),
        "{}",
        finding.summary
    );
    assert!(
        finding.summary.contains("3 unpushed"),
        "{}",
        finding.summary
    );
}

// trace:BUG-3074 | ai:codex
fn local_commit(project: &Path, minutes_ago: i64) {
    git_at(
        &project.join(".aida-store"),
        &["commit", "--allow-empty", "-qm", "local"],
        minutes_ago,
    );
}

fn check_cli(project: &Path, success: bool) -> String {
    let home = tempfile::tempdir().unwrap();
    let output = std::process::Command::new(crate::test_exec::matching_aida_cli())
        .env_clear()
        .env("HOME", home.path())
        .env("AIDA_HOME", home.path())
        .env("PATH", "/usr/bin:/bin")
        .current_dir(project)
        .args(["doctor", "check", "remote-drift", "--fail-on-findings"])
        .output()
        .unwrap();
    assert_eq!(output.status.success(), success, "{output:?}");
    String::from_utf8(output.stdout).unwrap()
}

#[test]
fn bug_3074_one_remote_reports_fresh_commit_as_info() {
    let temp = fixture();
    let project = temp.path();
    let clean = scan_remote_drift(project);
    assert!(clean.info.is_empty() && clean.findings.is_empty());
    local_commit(project, 14);
    let scan = scan_remote_drift(project);
    assert!(scan.findings.is_empty());
    assert_eq!(scan.info.len(), 1);
    let line = &scan.info[0];
    assert!(
        line.starts_with("orphan store is 1 commit ahead of origin (1 unpushed), oldest 14m "),
        "{line}"
    );
    assert!(
        line.ends_with("s old; the next `aida push` publishes it (120m window)"),
        "{line}"
    );
    let stdout = check_cli(project, true);
    assert!(
        stdout.contains("oldest 14m ") && stdout.contains("publishes it (120m window)"),
        "{stdout}"
    );
}

#[test]
fn bug_3074_oldest_commit_keeps_the_finding() {
    let temp = fixture();
    let project = temp.path();
    local_commit(project, 180);
    local_commit(project, 0);
    let scan = scan_remote_drift(project);
    assert!(scan.info.is_empty());
    let [finding] = scan.findings.as_slice() else {
        panic!("expected one finding")
    };
    assert_eq!(finding.id, "orphan-store-ahead-of-origin");
    assert_eq!(finding.category, "remote-drift");
    assert_eq!(
        finding.action,
        "run `aida push` to publish the orphan store commits"
    );
    assert!(
        finding
            .summary
            .contains("2 commits ahead of origin (2 unpushed), oldest 180m "),
        "{}",
        finding.summary
    );
    let stdout = check_cli(project, false);
    assert!(
        stdout.contains("2 commits ahead") && stdout.contains("oldest 180m "),
        "{stdout}"
    );
}

#[test]
fn bug_3074_configured_window_and_backdated_tip() {
    let temp = fixture();
    let project = temp.path();
    std::fs::create_dir(project.join(".aida")).unwrap();
    let config = project.join(".aida/config.toml");
    std::fs::write(
        &config,
        "[doctor.remote_drift]\nstore_lag_minutes = 10 # minutes\n",
    )
    .unwrap();
    local_commit(project, -30);
    assert!(scan_remote_drift(project).info[0].contains("oldest 0m 0s old"));
    local_commit(project, 14);
    let scan = scan_remote_drift(project);
    assert!(scan.findings[0].summary.contains("oldest 14m "));
    std::fs::write(&config, "[doctor.remote_drift]\nstore_lag_minutes = 14\n").unwrap();
    assert_eq!(scan_remote_drift(project).findings.len(), 1);
    std::fs::write(config, "[doctor.remote_drift]\nstore_lag_minutes = 0\n").unwrap();
    assert!(scan_remote_drift(project).info[0].ends_with("(120m window)"));
}

#[test]
fn bug_3074_unreadable_age_keeps_the_finding() {
    let temp = fixture();
    let store = temp.path().join(".aida-store");
    local_commit(temp.path(), 14);
    let (ahead, _) = crate::orphan_branch_sync_state(&store).unwrap();
    // The tracking ref breaks between counting and reading the dates.
    std::fs::write(
        store.join(".git/refs/remotes/origin/aida-store"),
        "broken\n",
    )
    .unwrap();
    let mut scan = RemoteDriftScan::default();
    report_unpushed(&mut scan, &store, ahead, 120);
    assert!(scan.info.is_empty());
    assert_eq!(scan.findings[0].id, "orphan-store-ahead-of-origin");
    assert_eq!(
        scan.findings[0].summary,
        "orphan store is 1 commit ahead of origin (1 unpushed)"
    );
}

#[test]
fn bug_3074_damaged_tracking_ref_before_scan() {
    let temp = fixture();
    let project = temp.path();
    local_commit(project, 14);
    std::fs::write(
        project.join(".aida-store/.git/refs/remotes/origin/aida-store"),
        "broken\n",
    )
    .unwrap();
    let scan = scan_remote_drift(project);
    assert!(scan.info.is_empty());
    let [finding] = scan.findings.as_slice() else {
        panic!("expected exactly one finding for the damaged tracking ref")
    };
    assert_eq!(finding.id, "orphan-store-ahead-of-origin");
    assert_eq!(finding.category, "remote-drift");
    assert!(!finding.safe_heal);
    assert_eq!(
        finding.summary,
        "the unpushed commits of the orphan store cannot be counted: its tracking ref origin/aida-store is unreadable"
    );
    assert!(check_cli(project, false).contains(&finding.summary));
}

#[test]
fn bug_3074_no_tracking_ref_is_silent() {
    let temp = fixture();
    let project = temp.path();
    let store = project.join(".aida-store");
    local_commit(project, 14);
    let assert_silent = || {
        let scan = scan_remote_drift(project);
        assert!(scan.findings.is_empty() && scan.info.is_empty());
    };
    git(
        &store,
        &["update-ref", "-d", "refs/remotes/origin/aida-store"],
    );
    assert_silent();
    git(&store, &["remote", "remove", "origin"]);
    assert_silent();
    std::fs::remove_dir_all(store).unwrap();
    assert_silent();
}

#[test]
fn bug_3074_damaged_tracking_ref_still_checks_mirrors() {
    let temp = fixture();
    let project = temp.path();
    git(project, &["remote", "add", "release(v2)", "remote.git"]);
    local_commit(project, 14);
    std::fs::write(
        project.join(".aida-store/.git/refs/remotes/origin/aida-store"),
        "broken\n",
    )
    .unwrap();
    let scan = scan_remote_drift(project);
    assert_eq!(scan.findings.len(), 1);
    assert_eq!(scan.findings[0].id, "orphan-store-ahead-of-origin");
    assert!(scan
        .info
        .iter()
        .any(|line| line.contains("aida-store") && line.contains("is in-sync")));
}

#[test]
fn bug_3074_two_level_remotes_and_young_local_commit() {
    let temp = fixture();
    let project = temp.path();
    git(project, &["remote", "add", "release(v2)", "remote.git"]);
    local_commit(project, 14);
    let scan = scan_remote_drift(project);
    assert!(scan.findings.is_empty());
    assert!(scan
        .info
        .iter()
        .any(|line| line.contains("aida-store") && line.contains("is in-sync")));
    assert!(scan
        .info
        .iter()
        .any(|line| line.contains("oldest 14m ") && line.contains("publishes it")));
}

#[test]
fn bug_3074_divergence_and_thousand_commits() {
    let temp = fixture();
    let project = temp.path();
    let store = project.join(".aida-store");
    git(&store, &["branch", "local"]);
    local_commit(project, 180);
    git(
        &store,
        &["update-ref", "refs/remotes/origin/aida-store", "HEAD"],
    );
    git(&store, &["checkout", "-q", "local"]);
    local_commit(project, 14);
    assert_eq!(crate::orphan_branch_sync_state(&store), Some((1, 1)));
    let scan = scan_remote_drift(project);
    assert!(scan.findings.is_empty());
    assert!(scan.info[0].contains("oldest 14m "));

    // The filler helper starts a new root, so both remote commits are now unique.
    git(&store, &["branch", "-m", "main"]);
    crate::test_git::add_filler_commits(&store, 999);
    assert_eq!(crate::orphan_branch_sync_state(&store), Some((1000, 2)));
    let scan = scan_remote_drift(project);
    assert!(scan.findings[0].summary.contains("1000 commits ahead"));
    let age = (chrono::Utc::now().timestamp() - 1_700_000_000) / 60;
    let summary = &scan.findings[0].summary;
    assert!(
        summary.contains(&format!("oldest {age}m "))
            || summary.contains(&format!("oldest {}m ", age - 1))
    );
    assert!(scan.info.is_empty());
}
