#[cfg(target_os = "linux")] // trace:TASK-4301 | ai:codex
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

#[cfg(target_os = "linux")]
#[test]
fn gitlab_release_mirror_checks_embedded_build_identity() {
    let ci: serde_yaml::Value = serde_yaml::from_str(include_str!("../.gitlab-ci.yml")).unwrap();
    let script = ci["mirror-linux-assets"]["script"][0].as_str().unwrap();
    let fixture = r#"
export CI_COMMIT_TAG=v0.17.0 CI_COMMIT_SHA=4b3dcc10123456789abcdef0123456789abcdef0
export CI_API_V4_URL=https://gitlab.invalid/api/v4 CI_PROJECT_ID=2 CI_JOB_TOKEN=fixture
asset=aida-linux-x86_64.tar.gz
sleep() { :; }
curl() {
    for arg do url=$arg; done
    case "$url" in
        https://github.com/*)
            printf '%s\n' '0.16.0:4b3dcc1:1' "$BUILD_ID" > aida
            touch aida-flow aida-porcelain aida-server aida-tui
            tar -czf "$asset" aida aida-flow aida-porcelain aida-server aida-tui ;;
        https://api.github.com/*)
            fixture_digest=$(sha256sum "$asset")
            printf '{"tag_name":"%s","assets":[{"name":"%s","state":"uploaded","digest":"sha256:%s"}]}\n' \
                "$CI_COMMIT_TAG" "$asset" "${fixture_digest%% *}" > release.json ;;
        https://gitlab.invalid/api/v4/projects/2/packages/generic/aida/*)
            echo "${url#*/aida/}" >&2
            printf '%s\n' "$fixture_digest" | sha256sum --check --status && printf 201 ;;
    esac
}
"#;
    let uploaded = "v0.17.0/aida-linux-x86_64.tar.gz\nlatest/aida-linux-x86_64.tar.gz\n";
    let refused =
        "GitHub release v0.17.0: no matching embedded build identity in aida-linux-x86_64.tar.gz\n";
    for (identity, code, diagnostic) in [
        ("0.17.0:4b3dcc1:1", 0, uploaded),
        ("0.17.1:4b3dcc1:1", 1, refused),
        ("0.17.0:4b3dcc2:1", 1, refused),
    ] {
        let output = std::process::Command::new("sh")
            .args(["-c", &format!("{fixture}\n{script}")])
            .env("BUILD_ID", identity)
            .output()
            .unwrap();
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert_eq!(output.status.code(), Some(code), "{identity}: {stderr}");
        assert_eq!(stderr, diagnostic, "{identity}");
    }
}
