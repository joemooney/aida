// trace:TASK-4014 | ai:codex
#[test]
fn task_4014_default_off_matches_pre_pr_launch() {
    use crate::gate::review_carryover::tests as carry;
    let (fixture, head) = carry::fixture();
    let root = fixture.path();
    let _env = crate::test_env::EnvVarsGuard::apply(&[
        (crate::review_watch::WATCH_HEAD, Some(&head)),
        ("AIDA_REVIEW_ROUND", Some("3")),
    ]);
    for setting in ["", "calibrate_findings = false # explicitly off\n"] {
        let config = format!("[review]\nfreshness = 'strict'\n{setting}");
        carry::write(root, ".aida/config.toml", &config);
        crate::review_blocking::commit_config_for_test(root);
        assert!(!freshness::project_admits_fast(root));
        let input = "/aida-review --pr 42";
        let baseline = format!("{input}{}", crate::review_blocking::prompt(root).unwrap());
        let mut prompt = input.to_string();
        compose_launch_prompt(root, "reviewer", Some(42), false, false, &mut prompt).unwrap();
        assert_eq!(prompt.as_bytes(), baseline.as_bytes());
        let profile = &aida_core::vendors::PROFILES[0];
        let argv = |text| profile.headless_args(text, "session", None, None, None);
        assert_eq!(argv(&prompt).unwrap(), argv(&baseline).unwrap());
    }
}
