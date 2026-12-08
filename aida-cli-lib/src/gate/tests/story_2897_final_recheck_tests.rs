//! STORY-2897: the landing re-check made immediately before the forge merge
//! call reads its authority and policy fresh. Run against a real local origin:
//! the re-check fetches the change's refs and the trusted default branch.
// trace:STORY-2897 | ai:claude

use super::recheck as final_landing_recheck;
use crate::gate::ship::ShipRefusal;
use std::path::Path;

fn git(dir: &Path, args: &[&str]) {
    let out = crate::test_git::git_command()
        .current_dir(dir)
        .args(args)
        .output()
        .unwrap();
    assert!(out.status.success(), "git {args:?}: {out:?}");
}

fn commit_config(dir: &Path, body: &str, message: &str) {
    std::fs::create_dir_all(dir.join(".aida")).unwrap();
    std::fs::write(dir.join(".aida/config.toml"), body).unwrap();
    git(dir, &["add", "."]);
    git(dir, &["commit", "-q", "-m", message]);
}

/// A repo whose origin (a local bare clone) has `main`, `integration` and
/// the change branch `feat`, all fetched; returns (tempdir, repo, origin).
fn repo_with_origin() -> (tempfile::TempDir, std::path::PathBuf, std::path::PathBuf) {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().canonicalize().unwrap();
    let repo = root.join("repo");
    let origin = root.join("origin.git");
    std::fs::create_dir_all(&repo).unwrap();
    git(&repo, &["init", "-q", "-b", "main"]);
    git(&repo, &["config", "user.email", "t@example.com"]);
    git(&repo, &["config", "user.name", "T"]);
    commit_config(&repo, "[land]\nwip_max = 4\n", "base");
    git(&repo, &["branch", "integration"]);
    git(&repo, &["branch", "feat"]);
    git(
        &root,
        &["clone", "-q", "--bare", "repo", origin.to_str().unwrap()],
    );
    git(
        &repo,
        &["remote", "add", "origin", origin.to_str().unwrap()],
    );
    git(&repo, &["fetch", "-q", "origin"]);
    (temp, repo, origin)
}

fn change_into_integration() -> crate::forge::ChangeRef {
    crate::forge::ChangeRef {
        id: 7,
        url: String::new(),
        branch: "feat".into(),
        base: "integration".into(),
        title: None,
    }
}

fn repo_without_origin(branch: &str) -> tempfile::TempDir {
    let temp = tempfile::tempdir().unwrap();
    let repo = temp.path();
    git(repo, &["init", "-q", "-b", branch]);
    git(repo, &["config", "user.email", "t@example.com"]);
    git(repo, &["config", "user.name", "T"]);
    temp
}

fn remove_loose_object(repo: &Path, revision: &str) {
    let out = crate::test_git::git_command()
        .current_dir(repo)
        .args(["rev-parse", revision])
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    let object = std::str::from_utf8(&out.stdout).unwrap().trim();
    let (fanout, file) = object.split_at(2);
    git(repo, &["cat-file", "-e", object]);
    std::fs::remove_file(repo.join(".git/objects").join(fanout).join(file)).unwrap();
    let missing = crate::test_git::git_command()
        .current_dir(repo)
        .args(["cat-file", "-e", object])
        .output()
        .unwrap();
    assert!(
        !missing.status.success(),
        "object {object} is still readable"
    );
}

// trace:TASK-HOME-2159 | ai:codex
#[test]
fn task_2159_both_policy_reads_fail() {
    let (_temp, repo, _origin) = repo_with_origin();
    commit_config(&repo, "[landing]\nmerger = \"advisor\"\n", "advisor merges");
    git(&repo, &["push", "-q", "origin", "main"]);
    git(&repo, &["fetch", "-q", "origin", "main"]);
    remove_loose_object(&repo, "refs/remotes/origin/main:.aida/config.toml");

    let entry = crate::landing_policy::load(&repo);
    assert_eq!(entry, crate::landing_policy::LandingPolicy::default());
    let (kind, why) = final_landing_recheck(
        &repo,
        &change_into_integration(),
        "integration".into(),
        &entry,
        &[],
        false,
        || false,
    )
    .expect_err("an unreadable landing policy must refuse the merge");
    assert_eq!(kind, ShipRefusal::Review, "{why}");
    assert!(why.contains("PR-7 is not merged"), "{why}");
    assert!(
        why.contains("landing policy on the default branch"),
        "{why}"
    );
    assert!(
        why.contains("fatal:") && why.contains(".aida/config.toml"),
        "{why}"
    );
}

#[test]
fn task_2159_cannot_establish_config_presence() {
    let temp = repo_without_origin("main");
    let repo = temp.path();
    commit_config(repo, "[landing]\nmerger = \"advisor\"\n", "advisor merges");
    remove_loose_object(repo, "HEAD^{tree}");
    let entry = crate::landing_policy::load(repo);
    let (kind, why) = final_landing_recheck(
        repo,
        &change_into_integration(),
        "integration".into(),
        &entry,
        &[],
        false,
        || false,
    )
    .expect_err("an unreadable tree cannot establish config absence");
    assert_eq!(kind, ShipRefusal::Review, "{why}");
    assert!(
        why.contains("Could not establish config presence: git ls-tree failed"),
        "{why}"
    );
}

#[test]
fn task_2159_no_config_allows_merge() {
    let (_temp, repo, _origin) = repo_with_origin();
    git(&repo, &["rm", "-q", ".aida/config.toml"]);
    git(&repo, &["commit", "-qm", "remove config"]);
    git(&repo, &["push", "-q", "origin", "main"]);
    let entry = crate::landing_policy::load(&repo);
    assert_eq!(entry, crate::landing_policy::LandingPolicy::default());
    assert_eq!(
        final_landing_recheck(
            &repo,
            &change_into_integration(),
            "integration".into(),
            &entry,
            &[],
            false,
            || false,
        ),
        Ok(())
    );
}

#[test]
fn task_2159_malformed_config_allows_merge_with_warning() {
    let (_temp, repo, _origin) = repo_with_origin();
    commit_config(&repo, "[landing\nmerger = \"advisor\"\n", "broken TOML");
    git(&repo, &["push", "-q", "origin", "main"]);
    let entry = crate::landing_policy::load(&repo);
    let policy = crate::landing_policy::load_for_merge(&repo).unwrap();
    assert_eq!(policy, entry);
    assert!(policy
        .warnings
        .iter()
        .any(|warning| warning.contains("The project's merge settings are not in force")));
    assert_eq!(
        final_landing_recheck(
            &repo,
            &change_into_integration(),
            "integration".into(),
            &entry,
            &[],
            false,
            || false,
        ),
        Ok(())
    );
}

#[test]
fn task_2159_missing_local_default_uses_defaults() {
    let temp = repo_without_origin("trunk");
    let repo = temp.path();
    commit_config(repo, "[landing]\nmerger = \"advisor\"\n", "trunk policy");
    assert_eq!(
        crate::landing_policy::load_for_merge(repo),
        Ok(crate::landing_policy::LandingPolicy::default())
    );
}

#[test]
fn task_2159_broken_local_default_ref_is_an_error() {
    let temp = repo_without_origin("main");
    let repo = temp.path();
    commit_config(repo, "[landing]\nmerger = \"advisor\"\n", "advisor merges");
    remove_loose_object(repo, "refs/heads/main");
    let why = crate::landing_policy::load_for_merge(repo).unwrap_err();
    assert!(why.contains("could not resolve refs/heads/main"), "{why}");
}

/// `origin/HEAD` names `trunk`: without a local ref the merge uses the
/// defaults; with a ref that Git can't resolve it is refused.
// trace:TASK-HOME-2159 | ai:claude
#[test]
fn task_2159_origin_head_names_an_absent_or_broken_ref() {
    let temp = repo_without_origin("trunk");
    let repo = temp.path();
    commit_config(repo, "[landing]\nmerger = \"advisor\"\n", "trunk policy");
    let target = "refs/remotes/origin/trunk";
    git(repo, &["symbolic-ref", "refs/remotes/origin/HEAD", target]);
    let entry = crate::landing_policy::load(repo);
    let recheck = || {
        let change = change_into_integration();
        let base = "integration".into();
        final_landing_recheck(repo, &change, base, &entry, &[], false, || false)
    };
    assert_eq!(recheck(), Ok(()));
    let below = "refs/remotes/origin/trunk/next";
    git(repo, &["update-ref", below, "HEAD"]);
    assert_eq!(recheck(), Ok(()), "a branch below the name");
    git(repo, &["update-ref", "-d", below]);

    git(repo, &["symbolic-ref", target, "refs/remotes/origin/gone"]);
    assert_eq!(recheck(), Ok(()), "a chain that ends at an absent branch");

    git(repo, &["symbolic-ref", "--delete", target]);
    git(repo, &["update-ref", target, "HEAD"]);
    remove_loose_object(repo, "HEAD");
    let (kind, why) = recheck().expect_err("a ref to a missing commit is not absent");
    assert_eq!(kind, ShipRefusal::Review, "{why}");
    assert!(why.contains("could not resolve origin/HEAD"), "{why}");
}

#[test]
fn task_2159_subfolder_config_is_ignored() {
    let temp = repo_without_origin("main");
    let repo = temp.path();
    let subfolder = repo.join("subproject");
    commit_config(
        &subfolder,
        "[landing]\nmerger = \"advisor\"\n",
        "subproject policy",
    );
    assert_eq!(
        crate::landing_policy::load_for_merge(&subfolder),
        Ok(crate::landing_policy::LandingPolicy::default())
    );
}

/// A deputy marker can expire (or be revoked) while the ship waits: the
/// floor authority the ship started under is re-read, and a lapse refuses
/// the merge as a review/authority refusal, not a behind-base one.
#[test]
fn a_floor_authority_that_lapsed_while_waiting_refuses_the_merge() {
    let (_temp, repo, _origin) = repo_with_origin();
    let entry = crate::landing_policy::load(&repo);
    let change = change_into_integration();
    let base = change.base.clone();
    let (kind, why) =
        final_landing_recheck(&repo, &change, base.clone(), &entry, &[], true, || false)
            .expect_err("a lapsed floor must not merge");
    assert_eq!(kind, ShipRefusal::Review, "{why}");
    assert!(why.contains("lapsed"), "{why}");
    assert_eq!(
        final_landing_recheck(&repo, &change, base, &entry, &[], true, || true),
        Ok(()),
        "a floor still held merges"
    );
}

/// A ship into a non-default base (`integration`) still decides under the
/// default branch's policy as the remote has it now: a `[landing]` change
/// pushed to origin's `main` while the ship waits is seen and refuses the
/// merge, although the local `origin/main` was stale.
#[test]
fn a_policy_change_on_the_remote_default_branch_refuses_a_non_default_base_ship() {
    let (temp, repo, origin) = repo_with_origin();
    let entry = crate::landing_policy::load(&repo);
    assert_eq!(entry.merger, crate::landing_policy::Merger::AnyNonAuthor);
    // Another machine lands a policy change on main.
    let other = temp.path().join("other");
    git(
        temp.path(),
        &[
            "clone",
            "-q",
            origin.to_str().unwrap(),
            other.to_str().unwrap(),
        ],
    );
    git(&other, &["config", "user.email", "t@example.com"]);
    git(&other, &["config", "user.name", "T"]);
    commit_config(
        &other,
        "[landing]\nmerger = \"advisor\"\n",
        "advisor merges",
    );
    git(&other, &["push", "-q", "origin", "main"]);
    let (kind, why) = final_landing_recheck(
        &repo,
        &change_into_integration(),
        "integration".into(),
        &entry,
        &[],
        false,
        || false,
    )
    .expect_err("the superseded policy must not decide the merge");
    assert_eq!(kind, ShipRefusal::Review, "{why}");
    assert!(
        why.contains("landing policy changed") && why.contains("merger any-non-author -> advisor"),
        "{why}"
    );
}

fn task_2161_recheck(repo: &Path) -> Result<(), (ShipRefusal, String)> {
    final_landing_recheck(
        repo,
        &change_into_integration(),
        "integration".into(),
        &crate::landing_policy::load(repo),
        &[],
        false,
        || false,
    )
}

// trace:TASK-HOME-2161 | ai:codex
#[test]
fn task_2161_broken_origin_main_does_not_fall_through_to_master() {
    let temp = repo_without_origin("main");
    let repo = temp.path();
    commit_config(repo, "[landing]\nmerger = 'advisor'\n", "main policy");
    git(repo, &["update-ref", "refs/remotes/origin/main", "HEAD"]);
    git(repo, &["rm", ".aida/config.toml"]);
    git(repo, &["commit", "-qm", "no policy"]);
    git(repo, &["update-ref", "refs/remotes/origin/master", "HEAD"]);
    remove_loose_object(repo, "refs/remotes/origin/main");
    let (kind, why) = task_2161_recheck(repo).unwrap_err();
    assert_eq!(kind, ShipRefusal::Review);
    let reason = "could not resolve refs/remotes/origin/main";
    assert!(why.contains(reason), "{why}");
}

#[test]
fn task_2161_absent_origin_main_uses_master_even_under_git_trace() {
    if crate::test_env::run_path_isolated_test() {
        return;
    }
    let temp = repo_without_origin("trunk");
    let repo = temp.path();
    let body = "[landing]\npromote_live_binary_from = 'green-main'\n";
    commit_config(repo, body, "master policy");
    git(repo, &["update-ref", "refs/remotes/origin/master", "HEAD"]);
    let config = repo.join("trace.gitconfig");
    std::fs::write(&config, "[trace2]\n\tnormalTarget = 1\n").unwrap();
    let mut traces = vec![("GIT_CONFIG_GLOBAL", config.to_str().unwrap())];
    traces.extend(crate::trusted_config::GIT_TRACES.map(|key| (key, "1")));
    for (key, value) in traces {
        let _env = crate::test_env::EnvVarsGuard::apply(&[(key, Some(value))]);
        assert_eq!(
            crate::landing_policy::load_for_merge(repo),
            Ok(crate::landing_policy::from_body(Some(body)))
        );
        assert_eq!(task_2161_recheck(repo), Ok(()));
    }
}

#[test]
fn task_2161_unusable_origin_head_keeps_conventional_fallback() {
    let temp = repo_without_origin("main");
    let repo = temp.path();
    let body = "[landing]\npromote_live_binary_from = 'green-main'\n";
    commit_config(repo, body, "policy");
    let head = "refs/remotes/origin/HEAD";
    git(repo, &["update-ref", head, "HEAD"]);
    assert_eq!(task_2161_recheck(repo), Ok(()));
    git(repo, &["symbolic-ref", head, "refs/heads/main"]);
    assert_eq!(task_2161_recheck(repo), Ok(()));
}

// trace:TASK-HOME-2161 | ai:claude
#[test]
fn task_2161_unusable_origin_head_without_a_usual_branch_refuses() {
    let temp = repo_without_origin("trunk");
    let repo = temp.path();
    commit_config(repo, "[landing]\nmerger = 'advisor'\n", "trunk policy");
    git(repo, &["update-ref", "refs/remotes/origin/trunk", "HEAD"]);
    let head = "refs/remotes/origin/HEAD";
    let refused = |case: &str| {
        let (_, why) = task_2161_recheck(repo).expect_err(case);
        assert!(why.contains(head), "{case}: {why}");
    };
    git(repo, &["update-ref", head, "HEAD"]);
    refused("a plain commit");
    git(repo, &["symbolic-ref", head, "refs/heads/trunk"]);
    refused("a branch outside origin");
    std::fs::write(repo.join(".git").join(head), "garbage\n").unwrap();
    refused("a damaged file");
}
