// BUG-2993: a draft for a change without spec IDs is recorded under the
// change named for the project's forge. trace:BUG-2993 | ai:claude
use super::{review_scope_forge, standalone_record_labels};
use crate::gate::ledger::{ChangeForge, ChangeKey};
use crate::session_start::{review_title_matches, ReviewForge};

fn project(args: &[&str], config: &str) -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    for a in [&["init", "-q"][..], args].iter().filter(|a| !a.is_empty()) {
        let out = std::process::Command::new("git")
            .arg("-C")
            .arg(dir.path())
            .args(*a)
            .output();
        assert!(out.unwrap().status.success(), "git {a:?}");
    }
    std::fs::create_dir_all(dir.path().join(".aida")).unwrap();
    std::fs::write(dir.path().join(".aida/config.toml"), config).unwrap();
    dir
}

#[test]
fn a_gitlab_project_records_the_mr_label() {
    let dir = project(&[], "[forge]\nprovider = \"gitlab\"\n");
    let labels = standalone_record_labels(dir.path(), 7, &[]);
    assert_eq!(labels, ["MR-7"]);
    assert_eq!(ChangeKey::parse(&labels[0]).unwrap().forge, ChangeForge::Mr);
}

#[test]
fn a_github_project_keeps_the_pr_label_and_spec_ids_win() {
    let dir = project(
        &["remote", "add", "origin", "https://github.com/t/r.git"],
        "",
    );
    assert_eq!(standalone_record_labels(dir.path(), 14, &[]), ["PR-14"]);
    let specs = ["BUG-2993".to_string()];
    assert_eq!(standalone_record_labels(dir.path(), 14, &specs), specs);
}

#[test]
fn a_pr_label_finds_a_gitlab_projects_mr_review_story() {
    let dir = project(&[], "[forge]\nprovider = \"gitlab\"\n");
    let forge = review_scope_forge(Some(dir.path()), ReviewForge::GitHub);
    assert_eq!(forge, ReviewForge::GitLab);
    assert!(review_title_matches("Review MR-3: fix", forge, 3));
    let github = project(
        &["remote", "add", "origin", "https://github.com/t/r.git"],
        "",
    );
    assert_eq!(
        review_scope_forge(Some(github.path()), ReviewForge::GitLab),
        ReviewForge::GitHub
    );
    let unknown = project(&[], "");
    assert_eq!(
        review_scope_forge(Some(unknown.path()), ReviewForge::GitLab),
        ReviewForge::GitLab
    );
}
