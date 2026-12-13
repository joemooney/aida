//! TASK-2631 acceptance tests: explicit native sandbox never counts as AIDA containment.
// trace:TASK-2631 | ai:codex
use crate::config_cmd::setup_init_native_policy_with_consent;
use crate::session::{self, ContainmentPosture, HeadlessVendor};
use std::path::Path;

fn policy(root: &Path, vendors: &str) {
    std::fs::create_dir_all(root.join(".aida")).unwrap();
    std::fs::write(
        root.join(".aida/config.toml"),
        format!(
        "[agents]\nvendor = \"codex\"\n[contained]\nenable = true\n[contained.vendors]\n{vendors}\n"
    ),
    )
    .unwrap();
    commit_trusted_policy(root);
}

fn git(root: &Path, args: &[&str]) {
    let output = crate::test_git::git_command()
        .arg("-C")
        .arg(root)
        .args(args)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

fn commit_trusted_policy(root: &Path) {
    if !root.join(".git").exists() {
        git(root, &["init", "-q", "-b", "main"]);
        git(root, &["config", "user.name", "test"]);
        git(root, &["config", "user.email", "test@example.com"]);
    }
    git(root, &["add", ".aida/config.toml"]);
    git(
        root,
        &["commit", "-q", "--allow-empty", "-m", "trusted policy"],
    );
    git(root, &["update-ref", "refs/remotes/origin/main", "HEAD"]);
    git(
        root,
        &[
            "symbolic-ref",
            "refs/remotes/origin/HEAD",
            "refs/remotes/origin/main",
        ],
    );
}

// A committed branch-local downgrade cannot supply launch authority.
// trace:TASK-2631 | ai:codex
#[test]
fn containment_branch_local_native_opt_in_is_ignored() {
    let root = tempfile::tempdir().unwrap();
    policy(root.path(), "");
    git(root.path(), &["checkout", "-q", "-b", "untrusted"]);
    std::fs::write(
        root.path().join(".aida/config.toml"),
        "[contained.vendors]\ncodex = \"native\"\n",
    )
    .unwrap();
    git(root.path(), &["add", ".aida/config.toml"]);
    git(root.path(), &["commit", "-q", "-m", "branch opt-in"]);
    assert_eq!(
        crate::agent_config::load_contained_vendor(root.path(), "codex").unwrap(),
        None
    );
    assert!(session::containment_posture_in(root.path(), "codex", true).is_err());

    // Missing trusted config also refuses, even with an opt-in in branch HEAD.
    git(root.path(), &["checkout", "-q", "main"]);
    git(root.path(), &["rm", ".aida/config.toml"]);
    git(root.path(), &["commit", "-q", "-m", "no trusted config"]);
    git(
        root.path(),
        &["update-ref", "refs/remotes/origin/main", "HEAD"],
    );
    git(root.path(), &["checkout", "-q", "untrusted"]);
    assert!(session::containment_posture_in(root.path(), "codex", true).is_err());
}

#[test]
fn containment_trusted_native_opt_in_survives_branch_edits() {
    let root = tempfile::tempdir().unwrap();
    policy(root.path(), "codex = \"native\"");
    git(root.path(), &["checkout", "-q", "-b", "branch"]);
    std::fs::write(
        root.path().join(".aida/config.toml"),
        "[contained.vendors]\ncodex = \"aida\"\n",
    )
    .unwrap();
    git(root.path(), &["add", ".aida/config.toml"]);
    git(root.path(), &["commit", "-q", "-m", "branch policy"]);
    assert_eq!(
        session::containment_posture_in(root.path(), "codex", true).unwrap(),
        ContainmentPosture::Native
    );
}

fn config(agent_type: &'static str) -> crate::AgentLaunchConfig {
    crate::AgentLaunchConfig {
        delegate_seats: Vec::new(),
        agent_type,
        binary: agent_type,
        default_args: Vec::new(),
        prompt_style: crate::AgentPromptStyle::Positional,
        contained: false,
    }
}

// AC2': config validation, tri-state and no-key fail-closed, including unknown tools.
// trace:TASK-2631 | ai:codex
#[test]
fn containment_policy_is_explicit_and_vendor_specific() {
    let root = tempfile::tempdir().unwrap();
    for vendor in ["codex", "agy", "unknown"] {
        policy(root.path(), "");
        assert!(session::containment_posture_in(root.path(), vendor, true).is_err());
        assert_eq!(
            session::containment_posture_in(root.path(), vendor, false).unwrap(),
            ContainmentPosture::None
        );
        policy(root.path(), &format!("{vendor} = \"native\""));
        let posture = session::containment_posture_in(root.path(), vendor, true);
        if vendor == "codex" {
            assert_eq!(posture.unwrap(), ContainmentPosture::Native);
            assert!(!session::containment_applied(
                HeadlessVendor::Codex,
                true,
                None
            ));
        } else {
            let error = posture.unwrap_err().to_string();
            assert!(error.contains(vendor), "{error}");
            assert!(error.contains("native sandbox"), "{error}");
        }
    }
    for value in ["\"invalid\"", "true", "4"] {
        policy(root.path(), &format!("codex = {value}"));
        let error = session::containment_posture_in(root.path(), "codex", true).unwrap_err();
        assert!(error.to_string().contains("must be \"aida\" or \"native\""));
    }
    policy(root.path(), "codex = \"aida\"");
    // trace:TASK-2707 | ai:codex — configured AIDA still grants no applied credit.
    assert_eq!(
        session::containment_posture_in(root.path(), "codex", true).unwrap(),
        ContainmentPosture::Aida
    );
    assert!(!session::containment_applied(
        HeadlessVendor::Codex,
        true,
        None
    ));
    policy(root.path(), "claude = \"native\"");
    assert!(session::containment_posture_in(root.path(), "claude", true)
        .unwrap_err()
        .to_string()
        .contains("claude"));
    policy(root.path(), "claude = \"aida\"");
    assert_eq!(
        session::containment_posture_in(root.path(), "claude", true).unwrap(),
        ContainmentPosture::Aida
    );
    std::fs::write(
        root.path().join(".aida/config.toml"),
        "[contained.vendors\n",
    )
    .unwrap();
    commit_trusted_policy(root.path());
    assert!(session::containment_posture_in(root.path(), "codex", true).is_err());
}

// AC2': foreground default-flag builder, no widening defaults.
// trace:TASK-2631 | ai:codex
#[test]
fn containment_agent_new_codex_uses_native_flags() {
    let root = tempfile::tempdir().unwrap();
    let home = tempfile::tempdir().unwrap();
    let _env = crate::test_env::EnvVarsGuard::apply(&[
        ("AIDA_HOME", home.path().to_str()),
        ("AIDA_CONTAINED", None),
    ]);
    let _cwd = session::contained_cwd_seam::pin(root.path());
    policy(root.path(), "codex = \"native\"");
    crate::refuse_uncontainable_agent_tool("codex").unwrap();
    for defaults in ["", "[agents.codex]\ndefault_flags = [\"--dangerously-bypass-approvals-and-sandbox\", \"--model\", \"test-model\"]\n"] {
        std::fs::write(root.path().join(".aida/agents.toml"), defaults).unwrap();
        let mut launch = config("codex");
        crate::apply_agent_default_flags(&mut launch, root.path(), crate::AgentDefaultFlagOptions::new(true, Vec::new(), None), false).unwrap();
        let expected = crate::tool_contained_flags(None, "codex").unwrap();
        assert_eq!(&launch.default_args[..expected.len()], expected);
        assert!(!launch.default_args.iter().any(|a| a == "--dangerously-bypass-approvals-and-sandbox"));
        assert!(!launch.contained);
        assert!(crate::resolved_agent_permission_summary("codex", &launch.default_args).contains("native sandbox, not AIDA-contained"));
    }
    let mut launch = config("codex");
    assert!(crate::apply_agent_default_flags(
        &mut launch,
        root.path(),
        crate::AgentDefaultFlagOptions::new(
            true,
            vec!["--dangerously-bypass-approvals-and-sandbox".into()],
            None
        ),
        false
    )
    .is_err());
}

// AC2': actual mocked headless launch, implementer/reviewer argv and child env.
// trace:TASK-2631 | ai:codex
#[test]
fn containment_native_headless_child_launches_without_aida_marker() {
    let root = tempfile::tempdir().unwrap();
    let home = tempfile::tempdir().unwrap();
    let fake = root.path().join("fake-codex");
    crate::test_exec::write_executable(&fake, "#!/bin/sh\nprintf '%s\\n' \"posture=$AIDA_CONTAINMENT_POSTURE\" \"contained=${AIDA_CONTAINED-unset}\" \"$@\"\n");
    let _env = crate::test_env::EnvVarsGuard::apply(&[
        ("AIDA_HOME", home.path().to_str()),
        ("AIDA_CONTAINED", None),
        ("AIDA_OS_WRAP", None),
        ("AIDA_AGENT_CMD", fake.to_str()),
        ("AIDA_CONTAINMENT_POSTURE", Some("aida")),
    ]);
    let _cwd = session::contained_cwd_seam::pin(root.path());
    policy(root.path(), "codex = \"native\"");
    session::require_vendor_containment(HeadlessVendor::Codex, true, "implementer").unwrap();
    session::require_child_containment(HeadlessVendor::Codex, true, "reviewer").unwrap();
    session::child_containment_preflight(HeadlessVendor::Codex, true, false, "reviewer").unwrap();
    assert_eq!(
        session::containment_posture(HeadlessVendor::Codex, true).unwrap(),
        ContainmentPosture::Native
    );
    for seat in ["implementer", "reviewer"] {
        let mut cmd = session::build_exec_vendor_headless_command(
            None,
            HeadlessVendor::Codex,
            "prompt",
            "sid",
            true,
            None,
            None,
            seat,
            "",
        )
        .unwrap();
        let output = cmd.output().unwrap();
        assert!(output.status.success());
        let text = String::from_utf8(output.stdout).unwrap();
        assert!(text.contains("posture=native\ncontained=unset\n"), "{text}");
        // TASK-2712: the native posture is now followed by the contained
        // write set (`--add-dir …`) before `exec`, so the two are asserted
        // separately rather than as one contiguous run.
        // trace:TASK-2712 | ai:claude
        assert!(
            text.contains("--sandbox\nworkspace-write\n--ask-for-approval\nnever\n"),
            "{text}"
        );
        assert!(text.contains("\nexec\n--json"), "{text}");
        assert!(!text.contains("dangerously-bypass"), "{text}");
    }
    let args = session::headless_vendor_args_contained_in(
        None,
        HeadlessVendor::Codex,
        "p",
        "sid",
        Some(root.path()),
        None,
        None,
    )
    .unwrap();
    assert!(!args.iter().any(|a| a.contains("dangerously-bypass")));
    let review = session::interactive_reviewer_launch_plan(
        None,
        HeadlessVendor::Codex,
        None,
        None,
        "p",
        "sid",
        true,
    )
    .unwrap();
    assert!(!review.contained);
    assert!(review.args.contains(&"workspace-write".into()));
}

// AC2': Claude's generated flags are byte-identical with and without Codex opt-in.
// trace:TASK-2631 | ai:codex
#[test]
fn containment_codex_opt_in_preserves_claude_bytes() {
    let root = tempfile::tempdir().unwrap();
    let home = tempfile::tempdir().unwrap();
    let _env = crate::test_env::EnvVarsGuard::apply(&[
        ("AIDA_HOME", home.path().to_str()),
        ("AIDA_CONTAINED", None),
        ("AIDA_OS_WRAP", None),
    ]);
    let _cwd = session::contained_cwd_seam::pin(root.path());
    policy(root.path(), "");
    let host_main = crate::seat_clone::launcher_main();
    let interactive = crate::tool_contained_flags(host_main.as_deref(), "claude").unwrap();
    let headless = session::headless_vendor_args(
        host_main.as_deref(),
        HeadlessVendor::Claude,
        "p",
        "sid",
        true,
        None,
        None,
    )
    .unwrap();
    policy(root.path(), "codex = \"native\"");
    assert_eq!(
        interactive,
        crate::tool_contained_flags(host_main.as_deref(), "claude").unwrap()
    );
    assert_eq!(
        headless,
        session::headless_vendor_args(
            host_main.as_deref(),
            HeadlessVendor::Claude,
            "p",
            "sid",
            true,
            None,
            None
        )
        .unwrap()
    );
    assert!(session::containment_applied(
        HeadlessVendor::Claude,
        true,
        None
    ));
    let mut launch = config("claude");
    crate::apply_agent_default_flags(
        &mut launch,
        root.path(),
        crate::AgentDefaultFlagOptions::new(true, Vec::new(), None),
        false,
    )
    .unwrap();
    assert!(launch.contained);
}

// AC3 (fixture) and AC2' reporting: contradiction names settings/fix, native clears it.
// trace:TASK-2631 | ai:codex
#[test]
fn containment_doctor_and_permission_reports_distinguish_native() {
    let root = tempfile::tempdir().unwrap();
    let home = tempfile::tempdir().unwrap();
    let _env = crate::test_env::EnvVarsGuard::apply(&[
        ("AIDA_HOME", home.path().to_str()),
        ("AIDA_CONTAINED", None),
        ("AIDA_CONTAINMENT_POSTURE", None),
        ("AIDA_AGENT_TYPE", Some("codex")),
    ]);
    policy(root.path(), "");
    let findings = crate::config_cmd::scan_permission_posture_findings(root.path());
    let contradiction = findings
        .iter()
        .find(|f| f.id == "default-headless-vendor-refused-under-containment")
        .unwrap();
    assert!(contradiction
        .summary
        .contains("[agents] vendor = \"codex\""));
    assert!(contradiction.summary.contains("[contained] enable = true"));
    assert!(contradiction
        .action
        .contains("[contained.vendors] codex = \"native\""));
    policy(root.path(), "codex = \"native\"");
    let report = crate::config_cmd::permission_posture_report(root.path());
    let codex = report.agents.iter().find(|r| r.agent == "codex").unwrap();
    assert!(!codex.refused_under_containment);
    assert_eq!(codex.net_effect, "native sandbox, not AIDA-contained");
    // trace:BUG-2513 | ai:codex
    assert!(codex
        .launch_readiness
        .starts_with("ready: native sandbox, not AIDA-contained"));
    assert!(codex.launch_fix.is_none());
    // TASK-2712: the report shows the posture; the launch appends the
    // tree-specific `--add-dir` write set after it.
    // trace:TASK-2712 | ai:claude
    assert_eq!(
        codex.headless_flags,
        crate::tool_contained_flags(None, "codex").unwrap()[..4]
    );
    assert!(
        !crate::config_cmd::scan_permission_posture_findings(root.path())
            .iter()
            .any(|f| f.id == contradiction.id)
    );
    assert!(
        crate::statusline_cmd::native_containment_statusline_segment(root.path(), Some("codex"))
            .unwrap()
            .contains("native sandbox, not AIDA-contained")
    );
    assert!(
        crate::statusline_cmd::native_containment_statusline_segment(root.path(), Some("claude"))
            .is_none()
    );
}

// AC2': native posture cannot be widened by aliases in per-tool defaults/passthrough.
// trace:TASK-2631 | ai:codex
#[test]
fn containment_native_codex_partitions_posture_aliases() {
    for flags in [
        vec!["-s", "danger-full-access"],
        vec!["-sdanger-full-access"],
        vec!["-a", "on-request"],
        vec!["--yolo"],
        vec!["--approve-for-me"],
    ] {
        let (kept, dropped) =
            crate::split_posture_flags("codex", flags.iter().map(|s| s.to_string()).collect());
        assert!(kept.is_empty(), "{flags:?}: {kept:?}");
        assert!(!dropped.is_empty());
    }
}

// AC2': a contained Claude child cannot inherit a native display label or select native policy.
// trace:TASK-2631 | ai:codex
#[test]
fn containment_claude_rejects_native_even_for_generated_explicit_flags() {
    let root = tempfile::tempdir().unwrap();
    let _env = crate::test_env::EnvVarsGuard::apply(&[
        ("AIDA_CONTAINED", Some("1")),
        ("AIDA_CONTAINMENT_POSTURE", Some("native")),
    ]);
    policy(root.path(), "claude = \"native\"");
    let mut launch = config("claude");
    launch.contained = true;
    let error = crate::apply_agent_default_flags(
        &mut launch,
        root.path(),
        crate::AgentDefaultFlagOptions::new(false, Vec::new(), None),
        true,
    )
    .unwrap_err();
    assert!(error.to_string().contains("claude"));
    assert!(error.to_string().contains("native sandbox"));
    assert!(
        crate::statusline_cmd::native_containment_statusline_segment(root.path(), Some("claude"))
            .is_none()
    );
}

// Refusals must offer only supported vendor policies, never suggest that agy
// can be enabled by choosing another contained.vendors value.
// trace:TASK-3047 | ai:codex
#[test]
fn containment_agy_refusal_names_supported_vendors_and_stays_closed() {
    let root = tempfile::tempdir().unwrap();
    let _cwd = session::contained_cwd_seam::pin(root.path());
    let supported = "Supported [contained.vendors] settings: claude = \"aida\" (AIDA containment), codex = \"native\" (explicit opt-in in the trusted default-branch config; native sandbox, not AIDA-contained). Use --vendor claude or AIDA_HEADLESS_VENDOR=claude for AIDA containment.";

    for setting in ["", "agy = \"aida\"", "agy = \"native\""] {
        policy(root.path(), setting);
        let error = session::containment_posture_in(root.path(), "agy", true).unwrap_err();
        let message = error.to_string();
        assert!(message.contains("agy"), "{message}");
        assert!(message.contains("refusing to launch"), "{message}");
        assert!(message.ends_with(supported), "{message}");
        assert!(!message.contains("fix [contained.vendors]"), "{message}");
        // Config cannot turn candidate adapter data into launch authority.
        // trace:TASK-3048 | ai:codex
        assert!(
            message.contains("pending fresh all-tool conformance"),
            "{message}"
        );
        assert!(
            message.contains("host inventory is incomplete"),
            "{message}"
        );

        for (child, error) in [
            (
                "implementer",
                session::require_vendor_containment(HeadlessVendor::Agy, true, "implementer")
                    .unwrap_err(),
            ),
            (
                "reviewer",
                session::child_containment_preflight(HeadlessVendor::Agy, true, true, "reviewer")
                    .unwrap_err(),
            ),
            (
                "reviewer",
                session::child_containment_preflight(HeadlessVendor::Agy, true, false, "reviewer")
                    .unwrap_err(),
            ),
        ] {
            assert_eq!(
                error.to_string(),
                format!(
                    "the `agy` vendor cannot run a contained session: {supported}\n  [contained] refusing to launch the {child} uncontained"
                )
            );
        }
        session::require_vendor_containment(HeadlessVendor::Agy, false, "implementer").unwrap();
        session::child_containment_preflight(HeadlessVendor::Agy, false, false, "reviewer")
            .unwrap();
    }
}

// trace:BUG-2752 | ai:codex
#[test]
fn bug_2752_remote_policy_refuses_until_published() {
    if crate::test_env::run_path_isolated_test() {
        return;
    }
    let root = tempfile::tempdir().unwrap();
    policy(root.path(), "");
    let error = session::containment_posture_in(root.path(), "codex", true)
        .unwrap_err()
        .to_string();
    for detail in [
        "aida init --agent codex",
        "[contained.vendors] codex = \"native\"",
        ".aida/config.toml",
        "trusted default branch",
    ] {
        assert!(error.contains(detail), "{error}");
    }
    assert!(!error.contains("--vendor claude"), "{error}");

    assert!(
        crate::config_cmd::offer_init_codex_native(root.path(), true, true, || Ok(true)).unwrap()
    );
    git(root.path(), &["commit", "-qam", "local native policy"]);
    // Remote-backed launches trust the published tip. Local writes alone
    // must still refuse until the default branch receives the init commit.
    let error = session::containment_posture_in(root.path(), "codex", true).unwrap_err();
    assert!(error
        .to_string()
        .contains("policy committed locally but not pushed: run `git push origin main`"));
    assert!(!error.to_string().contains("aida init"));
    git(
        root.path(),
        &["update-ref", "refs/remotes/origin/main", "main"],
    );
    assert_eq!(
        session::containment_posture_in(root.path(), "codex", true).unwrap(),
        ContainmentPosture::Native
    );
}

// trace:TASK-4366 | ai:claude
#[cfg(unix)]
#[test]
fn task_4366_contained_codex_refusal_names_the_failed_config_read() {
    if crate::test_env::run_path_isolated_test() {
        return;
    }
    let tmp = tempfile::tempdir().unwrap();
    let [root, bin] = ["project", "bin"].map(|name| tmp.path().join(name));
    std::fs::create_dir_all(&bin).unwrap();
    std::os::unix::fs::symlink("/bin/sh", bin.join("codex")).unwrap();
    policy(&root, "codex = \"native\"");
    let env = aida_core::exec_context::Environment::capture();
    let path = format!("{}:{}", bin.display(), env.var("PATH").unwrap());
    let _env = crate::test_env::EnvVarsGuard::apply(&[
        ("HOME", tmp.path().to_str()),
        ("AIDA_HOME", tmp.path().join(".aida").to_str()),
        ("AIDA_PROJECT_ROOT", None),
        ("PATH", Some(&path)),
    ]);
    std::env::set_current_dir(&root).unwrap();
    crate::bypass_confirm::tests::remove_loose_object(&root, "HEAD:.aida/config.toml");
    let error = session::preflight_interactive_session("codex", None, true)
        .unwrap_err()
        .to_string();
    assert!(error.contains("could not be read"), "{error}");
    assert!(error.contains("git show failed"), "{error}");
    assert!(!error.contains("aida init"), "{error}");
    // The containment check itself names the cause, not only the preflight.
    let direct = session::containment_posture_in(&root, "codex", true).unwrap_err();
    let direct = format!("{direct:#}");
    assert!(
        direct.contains("containment policy for `codex` could not be read"),
        "{direct}"
    );
    assert!(direct.contains("git show failed"), "{direct}");
    // Claude keeps its default containment.
    assert_eq!(
        session::containment_posture_in(&root, "claude", true).unwrap(),
        ContainmentPosture::Aida
    );
    // A trusted commit that cannot be resolved keeps the general refusal.
    crate::bypass_confirm::tests::remove_loose_object(&root, "HEAD");
    let error = session::preflight_interactive_session("codex", None, true)
        .unwrap_err()
        .to_string();
    assert!(error.contains("without a trusted policy"), "{error}");
    assert!(!error.contains("could not be read"), "{error}");
}

// trace:STORY-HOME-1056 | ai:codex
fn story_home_1056_repo(vendors: &str) -> tempfile::TempDir {
    let repo = tempfile::tempdir().unwrap();
    policy(repo.path(), vendors);
    git(
        repo.path(),
        &["update-ref", "-d", "refs/remotes/origin/main"],
    );
    repo
}

fn story_home_1056_launch_policy(
    root: &Path,
    offer: impl FnOnce() -> anyhow::Result<bool>,
) -> anyhow::Result<ContainmentPosture> {
    crate::launch_defaults::offer_missing_native_policy(
        root,
        "codex",
        session::containment_admission_in(root, "codex")?,
        offer,
    )
}

#[test]
fn story_home_1056_consent_commits_and_resolves_native_argv() {
    let repo = story_home_1056_repo("");
    let root = repo.path();
    let home = tempfile::tempdir().unwrap();
    let _env = crate::test_env::EnvVarsGuard::apply(&[("AIDA_HOME", home.path().to_str())]);
    let head = crate::trusted_config::rev_parse_commit(root, "HEAD");
    for consent in [None, Some(false), Some(true)] {
        let mut launch = config("codex");
        let options = crate::AgentDefaultFlagOptions::new(true, Vec::new(), None);
        let result = match consent {
            None => crate::apply_agent_default_flags(&mut launch, root, options, false),
            Some(answer) => story_home_1056_launch_policy(root, || {
                setup_init_native_policy_with_consent(root, true, || Ok(answer))
            })
            .and_then(|_| crate::apply_agent_default_flags(&mut launch, root, options, false)),
        };
        if consent == Some(true) {
            result.unwrap();
            assert!(launch
                .default_args
                .contains(&String::from("workspace-write")));
        } else {
            assert_eq!(
                result.unwrap_err().to_string(),
                format!(
                    "`codex` cannot run an AIDA-contained session without a trusted policy; refusing to launch it. For the native sandbox (not AIDA-contained): {}.",
                    crate::vendors::native_setup::FIX
                )
            );
        }
        let committed = crate::trusted_config::rev_parse_commit(root, "HEAD") != head;
        assert_eq!(committed, consent == Some(true));
        assert_eq!(crate::config_commit::config_is_clean(root), Some(true));
    }
}

#[test]
fn story_home_1056_already_initialized_offers_native_policy() {
    assert!(
        setup_init_native_policy_with_consent(story_home_1056_repo("").path(), true, || Ok(true))
            .unwrap()
    );
}

#[test]
fn story_home_1056_preconditions_and_existing_policy() {
    let repo = story_home_1056_repo("");
    let root = repo.path();
    let path = root.join(".aida/config.toml");
    let original = std::fs::read_to_string(&path).unwrap();
    let dirty = format!("{original}\n# local edit\n");
    let head = crate::trusted_config::rev_parse_commit(root, "HEAD");
    git(root, &["checkout", "-qb", "topic"]);
    let error = story_home_1056_launch_policy(root, || {
        setup_init_native_policy_with_consent(root, true, || panic!("off default"))
    })
    .unwrap_err();
    assert!(error.to_string().contains("trusted default branch (main)"));
    git(root, &["checkout", "-q", "main"]);
    std::fs::write(&path, &dirty).unwrap();
    let error = story_home_1056_launch_policy(root, || {
        setup_init_native_policy_with_consent(root, true, || panic!("dirty config"))
    })
    .unwrap_err();
    assert!(error
        .to_string()
        .contains("review and commit .aida/config.toml"));
    std::fs::write(&path, original).unwrap();
    let error = story_home_1056_launch_policy(root, || {
        setup_init_native_policy_with_consent(root, true, || {
            std::fs::write(&path, &dirty)?;
            Ok(true)
        })
    })
    .unwrap_err();
    assert!(error
        .to_string()
        .contains("changed during the native sandbox prompt"));
    assert_eq!(std::fs::read_to_string(&path).unwrap(), dirty);
    assert_eq!(crate::trusted_config::rev_parse_commit(root, "HEAD"), head);

    for (policy, expected) in [
        ("native", ContainmentPosture::Native),
        ("aida", ContainmentPosture::Aida),
    ] {
        let repo = story_home_1056_repo(&format!("codex = '{policy}'"));
        assert_eq!(
            story_home_1056_launch_policy(repo.path(), || panic!("existing policy")).unwrap(),
            expected
        );
    }
}

#[test]
fn story_home_1056_origin_requires_operator_push() {
    let repo = story_home_1056_repo("");
    let root = repo.path();
    let remote = home_1056_s1p_origin(root);
    let published = crate::trusted_config::rev_parse_commit(remote.path(), "refs/heads/main");
    assert_eq!(
        story_home_1056_launch_policy(root, || {
            setup_init_native_policy_with_consent(root, true, || Ok(true))
        })
        .unwrap_err()
        .to_string(),
        "Rerun `aida agent new codex ...` after pushing the policy."
    );
    let retry = story_home_1056_launch_policy(root, || panic!("local opt-in already committed"))
        .unwrap_err()
        .to_string();
    assert!(
        retry.contains("policy committed locally but not pushed: run `git push origin main`"),
        "{retry}"
    );
    assert!(published.is_some());
    assert_eq!(
        crate::trusted_config::rev_parse_commit(remote.path(), "refs/heads/main"),
        published
    );
}

// trace:STORY-HOME-1056 | ai:codex
fn home_1056_s1p_origin(root: &Path) -> tempfile::TempDir {
    let remote = tempfile::tempdir().unwrap();
    git(remote.path(), &["init", "-q", "--bare", "-b", "main"]);
    git(
        root,
        &["remote", "add", "origin", remote.path().to_str().unwrap()],
    );
    git(
        root,
        &[
            "config",
            "remote.origin.fetch",
            "refs/heads/topic:refs/remotes/origin/topic",
        ],
    );
    git(root, &["push", "origin", "main"]);
    assert!(crate::trusted_config::rev_parse_commit(root, "refs/remotes/origin/main").is_none());
    remote
}

#[test]
fn home_1056_s1p_published_policy_without_tracking_ref() {
    if home_1056_s1p_check_child_output(false) {
        return;
    }
    let repo = story_home_1056_repo("codex = 'native'");
    let root = repo.path();
    let _remote = home_1056_s1p_origin(root);
    home_1056_s1p_assert_admitted(root);

    git(root, &["checkout", "-qb", "release"]);
    git(
        root,
        &["commit", "-q", "--allow-empty", "-m", "later published tip"],
    );
    git(root, &["push", "origin", "release:main"]);
    home_1056_s1p_assert_admitted(root);
}

#[test]
fn home_1056_s1p_published_policy_under_local_commit() {
    if home_1056_s1p_check_child_output(false) {
        return;
    }
    let repo = story_home_1056_repo("codex = 'native'");
    let root = repo.path();
    let _remote = home_1056_s1p_origin(root);
    std::fs::write(root.join("README"), "unrelated change").unwrap();
    git(root, &["add", "README"]);
    git(root, &["commit", "-qm", "local documentation"]);
    home_1056_s1p_assert_admitted(root);
}

// trace:STORY-4100 | ai:codex
#[test]
fn home_1056_s1pp_published_policy_ignores_other_config_changes() {
    if home_1056_s1p_check_child_output(false) {
        return;
    }
    let repo = story_home_1056_repo("codex = 'native'");
    let root = repo.path();
    let _remote = home_1056_s1p_origin(root);
    let config = root.join(".aida/config.toml");
    let body = std::fs::read_to_string(&config).unwrap();
    for edit in [
        body.replace("'native'", r#""native" # documented policy"#),
        format!("{body}\n[project]\nname = 'unrelated setting'\n"),
    ] {
        std::fs::write(&config, edit).unwrap();
        git(
            root,
            &["commit", "-qam", "edit config without changing policy"],
        );
        home_1056_s1p_assert_admitted(root);
    }
}

// trace:STORY-4100 | ai:codex
#[test]
fn home_1056_empty_origin_refuses_unpublished_policy() {
    let repo = story_home_1056_repo("codex = 'native'");
    let remote = tempfile::tempdir().unwrap();
    git(remote.path(), &["init", "-q", "--bare", "-b", "main"]);
    git(
        repo.path(),
        &["remote", "add", "origin", remote.path().to_str().unwrap()],
    );
    let error = session::containment_posture_in(repo.path(), "codex", true).unwrap_err();
    assert!(
        error.to_string().contains("git push origin main"),
        "{error:#}"
    );
}

#[test]
fn home_1056_promisor_merge_read_can_fetch_but_admission_cannot() {
    if crate::test_env::run_path_isolated_test() {
        return;
    }
    let repo = story_home_1056_repo("codex = 'native'");
    let root = repo.path();
    let remote = home_1056_s1p_origin(root);
    git(remote.path(), &["config", "uploadpack.allowFilter", "true"]);
    git(
        remote.path(),
        &["config", "uploadpack.allowAnySHA1InWant", "true"],
    );
    git(root, &["update-ref", "refs/remotes/origin/main", "HEAD"]);
    let _env = crate::test_env::EnvVarsGuard::apply(&[("GIT_NO_LAZY_FETCH", None)]);
    crate::bypass_confirm::tests::remove_loose_object(root, "HEAD:.aida/config.toml");
    git(root, &["config", "remote.origin.promisor", "true"]);
    let error = session::containment_posture_in(root, "codex", true).unwrap_err();
    assert!(error.to_string().contains("could not be read"), "{error:#}");
    assert!(crate::landing_policy::load_for_merge(root).is_ok());
    home_1056_s1p_assert_admitted(root);
}

#[test]
fn home_1056_agent_and_compete_previews_keep_origin_offline() {
    use clap::Parser;
    if crate::test_env::run_path_isolated_test() {
        return;
    }
    let repo = story_home_1056_repo("codex = 'native'");
    let root = repo.path();
    let path = format!("{}:/usr/bin:/bin", root.display());
    let _env = crate::test_env::EnvVarsGuard::apply(&[
        ("AIDA_HOME", root.to_str()),
        ("AIDA_CONTAINED", None),
        ("AIDA_PROJECT_ROOT", None),
        ("PATH", Some(&path)),
    ]);
    crate::test_exec::write_executable(&root.join("codex"), "#!/bin/sh\nexit 99\n");
    git(
        root,
        &["symbolic-ref", "--delete", "refs/remotes/origin/HEAD"],
    );
    home_1056_failing_origin(root);
    std::env::set_current_dir(root).unwrap();
    for flag in ["--no-exec", "--show-context", "--show-prompt"] {
        let args = crate::agent_launch::AgentArgs::try_parse_from([
            "agent",
            "new",
            "codex",
            "--role",
            "advisor",
            "--no-resume",
            flag,
        ])
        .unwrap();
        crate::agent_launch::handle_agent_command(&args.inner).unwrap();
    }
    crate::compete_cmd::preflight_compete_containment(root, &["codex".into()], None, true).unwrap();
    crate::compete_cmd::compete_preview_argv(
        None,
        &["exec".into(), "prompt".into()],
        "codex",
        true,
        root,
        &root.join("candidate"),
    )
    .unwrap();

    // A missing promisor commit must not turn local ref resolution into a fetch.
    crate::bypass_confirm::tests::remove_loose_object(root, "HEAD");
    git(root, &["config", "remote.origin.promisor", "true"]);
    assert!(session::local_containment_posture(root, "codex", true).is_err());
    assert!(!root.join("origin-contacted").exists());
}

fn home_1056_failing_origin(root: &Path) {
    let helper = root.join("offline-origin");
    crate::test_exec::write_executable(&helper, "#!/bin/sh\ntouch origin-contacted\nexit 1\n");
    git(root, &["config", "protocol.ext.allow", "always"]);
    git(
        root,
        &[
            "remote",
            "add",
            "origin",
            &format!("ext::{}", helper.display()),
        ],
    );
}

#[test]
fn home_1056_s1pp_codex_statusline_does_not_query_offline_origin() {
    if let Some(output) = crate::test_env::run_path_isolated_test_output() {
        assert!(
            output.stderr.is_empty(),
            "{:?}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(String::from_utf8_lossy(&output.stdout).contains("native sandbox"));
        return;
    }
    let repo = story_home_1056_repo("codex = 'native'");
    let root = repo.path();
    let _env = crate::test_env::EnvVarsGuard::apply(&[
        ("AIDA_HOME", root.to_str()),
        ("AIDA_CONTAINED", None),
        ("AIDA_CONTAINMENT_POSTURE", None),
    ]);
    home_1056_failing_origin(root);
    assert!(crate::trusted_config::rev_parse_commit(root, "refs/remotes/origin/main").is_none());

    std::env::set_current_dir(root).unwrap();
    let result =
        crate::statusline_cmd::handle_statusline_command("never", false, Some("codex"), None);
    std::env::set_current_dir(env!("CARGO_MANIFEST_DIR")).unwrap();
    result.unwrap();
    assert!(!root.join("origin-contacted").exists());
}

#[test]
fn home_1056_s1p_ignores_stale_origin_head_for_publication() {
    if home_1056_s1p_check_child_output(false) {
        return;
    }
    let repo = story_home_1056_repo("");
    let root = repo.path();
    let _remote = home_1056_s1p_origin(root);
    git(root, &["push", "origin", "main:old-default"]);
    policy(root, "codex = 'native'");
    git(root, &["push", "origin", "main"]);
    git(root, &["update-ref", "-d", "refs/remotes/origin/main"]);
    git(root, &["branch", "old-default"]);
    git(
        root,
        &[
            "symbolic-ref",
            "refs/remotes/origin/HEAD",
            "refs/remotes/origin/old-default",
        ],
    );
    home_1056_s1p_assert_admitted(root);
}

#[test]
fn home_1056_s1p_lookup_timeout_admits_with_visible_note() {
    if home_1056_s1p_check_child_output(true) {
        return;
    }
    let repo = story_home_1056_repo("codex = 'native'");
    let root = repo.path();
    let helper = root.join("slow-ssh");
    crate::test_exec::write_executable(
        &helper,
        r#"#!/bin/sh
case " $* " in *' -o BatchMode=yes '*) ;; *) exit 1;; esac
trap '' TERM
touch started
sleep 5
touch completed
"#,
    );
    git(root, &["config", "ssh.variant", "ssh"]);
    git(
        root,
        &["config", "core.sshCommand", helper.to_str().unwrap()],
    );
    git(
        root,
        &["remote", "add", "origin", "ssh://example.invalid/repo"],
    );

    crate::forge_lookup::with_forge_lookup_deadline(std::time::Duration::from_secs(2), || {
        home_1056_s1p_assert_admitted(root);
    });
    assert!(
        root.join("started").exists(),
        "SSH did not receive BatchMode"
    );
    std::thread::sleep(std::time::Duration::from_secs(6));
    assert!(!root.join("completed").exists());
}

#[test]
fn home_1056_s1p_local_only_policy_refuses_with_publish_hint() {
    let repo = story_home_1056_repo("");
    let root = repo.path();
    let _remote = home_1056_s1p_origin(root);
    policy(root, "codex = 'native'");
    git(root, &["update-ref", "-d", "refs/remotes/origin/main"]);
    let error = story_home_1056_launch_policy(root, || panic!("existing policy"))
        .unwrap_err()
        .to_string();
    assert!(
        error.contains("policy committed locally but not pushed: run `git push origin main`"),
        "{error}"
    );
}

fn home_1056_s1p_assert_admitted(root: &Path) {
    let posture = story_home_1056_launch_policy(root, || panic!("existing policy"));
    assert_eq!(posture.unwrap(), ContainmentPosture::Native);
}

fn home_1056_s1p_check_child_output(expect_note: bool) -> bool {
    let Some(output) = crate::test_env::run_path_isolated_test_output() else {
        return false;
    };
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        !stderr.contains("policy committed locally but not pushed"),
        "{stderr}"
    );
    assert_eq!(
        stderr
            .lines()
            .filter(|line| line.contains("publication could not be verified"))
            .count(),
        usize::from(expect_note),
        "{stderr}"
    );
    true
}

#[test]
fn home_1056_s1p_unreachable_origin_admits_with_visible_note() {
    if home_1056_s1p_check_child_output(true) {
        return;
    }
    let repo = story_home_1056_repo("codex = 'native'");
    let remote = home_1056_s1p_origin(repo.path());
    remote.close().unwrap();
    home_1056_s1p_assert_admitted(repo.path());
}

#[test]
fn home_1056_s1p_missing_tip_admits_with_visible_note() {
    if home_1056_s1p_check_child_output(true) {
        return;
    }
    let repo = story_home_1056_repo("codex = 'native'");
    let remote = home_1056_s1p_origin(repo.path());
    let writer = tempfile::tempdir().unwrap();
    git(
        writer.path(),
        &["clone", "-qb", "main", remote.path().to_str().unwrap(), "."],
    );
    git(writer.path(), &["config", "user.name", "test"]);
    git(writer.path(), &["config", "user.email", "test@example.com"]);
    git(
        writer.path(),
        &[
            "commit",
            "-q",
            "--allow-empty",
            "-m",
            "tip missing from first clone",
        ],
    );
    git(writer.path(), &["push", "origin", "main"]);
    let tip = crate::trusted_config::rev_parse_commit(remote.path(), "refs/heads/main").unwrap();
    assert!(crate::trusted_config::rev_parse_commit(repo.path(), &tip).is_none());
    home_1056_s1p_assert_admitted(repo.path());
}

#[test]
fn home_1056_s1p_published_policy_with_tracking_ref() {
    if home_1056_s1p_check_child_output(false) {
        return;
    }
    let repo = story_home_1056_repo("codex = 'native'");
    let root = repo.path();
    let _remote = home_1056_s1p_origin(root);
    git(root, &["update-ref", "refs/remotes/origin/main", "main"]);
    home_1056_s1p_assert_admitted(root);
}

#[test]
fn story_home_1056_offer_requires_foreground_terminal() {
    use crate::agent_launch::may_offer_codex_native_policy as offers;
    let lane = crate::headless_background::LANE_MARKER_ENV;
    let mut env = crate::gate::test_support::AmbientGuard::hermetic_and(
        Path::new("/"),
        None,
        &[(lane, None), ("AIDA_HEADLESS", None)],
    );
    for (stdin, stdout) in [(false, true), (true, false)] {
        env.set_terminals(stdin, stdout, false);
        assert!(!offers(true));
    }
    env.set_terminals(true, true, false);
    assert!(offers(true));
    assert!(!offers(false));
    env.set_key("AIDA_HEADLESS", "1");
    assert!(!offers(true));
    env.unset_key("AIDA_HEADLESS");
    env.set_key(lane, "fixture");
    assert!(!offers(true));
}
