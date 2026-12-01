// trace:TASK-3899 | ai:codex
use super::*;

#[test]
fn task_3899_core_budget_reports_without_a_loadable_store() {
    if let Some(out) = crate::test_env::run_path_isolated_test_output() {
        let stdout = String::from_utf8(out.stdout).unwrap();
        let healthy = r#""github_core_budget": "GitHub core REST budget: 80/100 remaining"#;
        assert!(stdout.contains(healthy), "{stdout}");
        let category = r#""category": "github-core-budget""#;
        assert_eq!(stdout.matches(category).count(), 2, "{stdout}");
        assert_eq!(stdout.matches("19/100 remaining").count(), 2, "{stdout}");
        return;
    }

    let dir = tempfile::tempdir_in(crate::test_home::test_home()).unwrap();
    let root = dir.path();
    for args in [
        &["init", "-q"][..],
        &[
            "remote",
            "add",
            "origin",
            "https://github.com/example/project.git",
        ],
    ] {
        assert!(crate::test_git::git_command()
            .current_dir(root)
            .args(args)
            .status()
            .unwrap()
            .success());
    }
    let store = root.join(".aida-store");
    std::fs::write(&store, "unloadable store").unwrap();
    assert!(Storage::new(&store).load().is_err());
    std::env::set_current_dir(root).unwrap();

    let gh = root.join("fake-gh");
    crate::test_exec::write_executable(
        &gh,
        "#!/bin/sh\n[ \"$*\" = 'api rate_limit --cache 60s' ] || exit 1\ncat rate-limit.json\n",
    );
    let _env = crate::test_env::EnvVarsGuard::set(&[("AIDA_TEST_GH_BINARY", gh.to_str().unwrap())]);
    for (category, remaining, fail_on_findings) in [
        (" GITHUB_CORE_BUDGET ", 80, true),
        ("github-core-budget", 19, false),
        ("github-core-budget", 19, true),
    ] {
        let payload = serde_json::json!({
            "resources": {"core": {"remaining": remaining, "limit": 100, "reset": 3600}}
        });
        std::fs::write(root.join("rate-limit.json"), payload.to_string()).unwrap();
        let check = cli::DoctorCommand::Check {
            category: category.into(),
            all: false,
            json: true,
            fail_on_findings,
        };
        let result =
            handle_doctor_command(false, false, None, false, false, false, None, Some(&check));
        if remaining == 19 && fail_on_findings {
            assert!(result.unwrap_err().is::<crate::TypedPayloadEmitted>());
        } else {
            result.unwrap();
        }
    }
}
