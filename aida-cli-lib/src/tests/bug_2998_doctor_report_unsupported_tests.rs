// trace:BUG-2998 | ai:claude
use super::*;

/// The doctor answer for `open_prs` on a project with this origin.
fn checked(check: &str, url: Option<&str>) -> Result<DoctorReport> {
    use crate::test_git::submodule::git;
    let tmp = tempfile::tempdir().unwrap();
    git(tmp.path(), &["init", "-q"]);
    url.map(|url| git(tmp.path(), &["remote", "add", "origin", url]));
    let listing = crate::stalled_reviews::open_prs(tmp.path());
    unsupported_report(check, listing.unwrap_err())
}

#[test]
fn bug_2998_gitlab_is_not_supported_and_other_origins_still_fail() {
    if crate::test_env::run_path_isolated_test() {
        return;
    }
    let stubs = tempfile::tempdir().unwrap();
    let called = stubs.path().join("called");
    for tool in ["gh", "glab"] {
        let body = format!("#!/bin/sh\ntouch {}\nexit 1\n", called.display());
        crate::test_exec::write_executable(&stubs.path().join(tool), &body);
    }
    let path = format!("{}:/usr/bin:/bin", stubs.path().display());
    let _env = crate::test_env::EnvVarsGuard::apply(&[("PATH", Some(&path))]);
    for check in ["landing-drought", "stalled-reviews"] {
        let report = checked(check, Some("git@gitlab.com:group/project.git")).unwrap();
        let json = serde_json::to_value(&report).unwrap();
        let note = format!("{check} is not supported on GitLab projects");
        assert_eq!(
            (json["unsupported"].as_str(), json["total"].as_u64()),
            (Some(&*note), Some(0))
        );
        assert!(json.get("error").is_none() && render_doctor_report_toon(&report).contains(&note));
        assert_eq!(quiet_line(&report), Some(note.clone()), "no drift line");
    }
    for url in [Some("git@example.org:group/project.git"), None] {
        assert!(checked("landing-drought", url).is_err(), "{url:?}");
    }
    assert!(!called.exists(), "no forge CLI is called");
}
