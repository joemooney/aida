#[cfg(target_os = "linux")] // trace:TASK-HOME-2116 | ai:codex
#[test]
fn gitlab_release_mirror_refuses_missing_assets() {
    let ci: serde_yaml::Value = serde_yaml::from_str(include_str!("../.gitlab-ci.yml")).unwrap();
    let script = ci["mirror-linux-assets"]["script"][0].as_str().unwrap();
    let fixture = "curl() { echo curl >&2; return 22; }; sleep() { :; };";
    let output = std::process::Command::new("sh")
        .args(["-c", &format!("{fixture}\n{script}")])
        .env("CI_COMMIT_TAG", "v0.17.0")
        .env("CI_API_V4_URL", "https://gitlab.invalid/api/v4")
        .env("CI_PROJECT_ID", "2")
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(1), "{stderr}");
    assert_eq!(stderr.lines().filter(|line| *line == "curl").count(), 30);
    assert!(stderr.contains("download budget exhausted at aida-linux-x86_64.tar.gz (30 failures)"));
}
