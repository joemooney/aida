//! BUG-1607: integration coverage for the reviewer-vendor resolution +
//! launch wiring, exercising the REAL entry points end to end — not just
//! the pure `interactive_reviewer_launch_plan`/`preflight_*` helpers. A
//! codex-only project (`[agents] enabled = ["codex"]`) must actually spawn
//! `codex`, not `claude`, from both:
//!   - `run_standalone_reviewer` (the `aida queue work --role reviewer
//!     --vendor codex` launch), and
//!   - `review_spec_resolve_vendor` + `review_spec_launch_reviewer` (the
//!     `aida review` / `aida human review` launch kernel
//!     `handle_review_spec` calls — `handle_review_spec` itself cannot run
//!     under `cargo test` because it gates on a real TTY, so these two
//!     functions carry its exact vendor-resolution and launch code).
//!
//! Every spawn here is a tiny local mock script installed via
//! `AIDA_AGENT_CMD` — the BUG-705 mock seam `session::tests` already uses
//! — so no real `claude`/`codex`/`agy` binary is ever required or invoked.
//!
//! All env mutation for a test goes through ONE `EnvVarsGuard::apply` call:
//! the guard holds the shared `ENV_LOCK` for its whole lifetime and is not
//! reentrant, so every key (`AIDA_AGENT_CMD` included) must be set together.
use super::*;
use crate::{
    review_spec_launch_reviewer, review_spec_resolve_vendor, run_standalone_reviewer,
    NoReviewVerdict, QueueWorkLaunch,
};

/// Write a trivial "vendor" mock at `dir/mock-agent.sh` that appends each of
/// its argv[1..] to `capture`, NUL-delimited so multiline prompts stay one argument.
// trace:BUG-1607 | ai:claude
// trace:BUG-2387 | ai:codex
#[cfg(unix)] // trace:BUG-1646 | ai:claude
fn write_argv_capture_mock(dir: &std::path::Path, capture: &std::path::Path) -> std::path::PathBuf {
    let script = dir.join("mock-agent.sh");
    crate::test_exec::write_executable(
        &script,
        crate::test_exec::codex_probe_script(format!(
            "#!/bin/sh\nfor a in \"$@\"; do printf '%s\\0' \"$a\" >> \"{0}\"; done\n\
             printf %s \"${{AIDA_SESSION_ID-unset}}\" > \"{0}.session\"\nexit 0\n",
            capture.display()
        )),
    );
    script
}

#[cfg(unix)] // trace:BUG-1646 | ai:claude
fn read_captured_argv(capture: &std::path::Path) -> Vec<String> {
    std::fs::read_to_string(capture)
        .unwrap_or_default()
        .split_terminator('\0')
        .map(str::to_string)
        .collect()
}

/// What the launch hands on as the session: the values of the key that the
/// Codex finalizer gives to the tools, and the environment of the child.
// trace:BUG-3078 | ai:claude
#[cfg(unix)]
fn delivered_session(capture: &std::path::Path) -> (Vec<String>, String) {
    const KEY: &str = "shell_environment_policy.set.AIDA_SESSION_ID=";
    let tools = read_captured_argv(capture)
        .iter()
        .filter_map(|arg| arg.strip_prefix(KEY).map(str::to_string))
        .collect();
    let session = capture.with_file_name("captured-argv.txt.session");
    (tools, std::fs::read_to_string(session).unwrap())
}

/// A codex-only project fixture: `.aida/config.toml` enabling ONLY codex,
/// under an isolated `home` dir with nothing configured — mirrors BUG-898's
/// `resolve_enabled_headless_vendor_autopicks_single_enabled_profile`
/// fixture. Returns `(home, project)`.
fn codex_only_project(tmp: &std::path::Path) -> (std::path::PathBuf, std::path::PathBuf) {
    let home = tmp.join("home");
    let project = tmp.join("project");
    std::fs::create_dir_all(home.join(".aida")).unwrap();
    std::fs::create_dir_all(project.join(".aida")).unwrap();
    std::fs::write(
        project.join(".aida/config.toml"),
        "[agents]\nenabled = [\"codex\"]\n",
    )
    .unwrap();
    (home, project)
}

/// BUG-1607: `aida queue work --role reviewer --vendor codex`'s standalone
/// reviewer launch — `run_standalone_reviewer`'s interactive (`no_human =
/// false`) Fresh arm, the exact site that used to hardcode `claude`.
///
/// Resolves the vendor from a REAL codex-only project fixture (the same
/// `resolve_enabled_headless_vendor` call `handle_queue_work` makes before
/// `session_start`), pre-creates the reviewer worktree dir (mirroring
/// `session_start` having already run by the time this function is called
/// in production), then calls the REAL `run_standalone_reviewer` and
/// asserts the mock "codex" was spawned with exactly `codex_session_args`'
/// argv — after the worktree already existed.
// trace:BUG-1607 | ai:claude
// The mock is a `#!/bin/sh` script, which Windows cannot spawn (os error
// 193); same unix gating as the other shell-mock launch tests.
// trace:BUG-1646 | ai:claude
#[cfg(unix)]
// trace:TASK-1748 | ai:antigravity
#[test]
fn run_standalone_reviewer_with_codex_only_project_launches_codex_after_worktree_exists() {
    if crate::test_env::run_path_isolated_test() {
        return;
    }
    assert_fresh_interactive_launch(None);
}

/// The tools of a fresh interactive Codex reviewer get the review's lease,
/// not the session of the launcher's parent nor the conversation ID.
// trace:BUG-3078 | ai:claude
#[cfg(unix)]
#[test]
fn bug_3078_s1b_fresh_interactive_reviewer_gets_lease() {
    if crate::test_env::run_path_isolated_test() {
        return;
    }
    assert_fresh_interactive_launch(Some("review-lease"));
}

#[cfg(unix)]
fn assert_fresh_interactive_launch(lease: Option<&str>) {
    // This helper changes the process cwd, as the resume helper below.
    if crate::test_env::run_path_isolated_test() {
        return;
    }
    let tmp = tempfile::tempdir().unwrap();
    let (home, project) = codex_only_project(tmp.path());
    let capture = tmp.path().join("captured-argv.txt");
    let mock = write_argv_capture_mock(tmp.path(), &capture);

    let mut env = crate::test_env::EnvVarsGuard::apply(&[
        ("AIDA_HEADLESS_VENDOR", None),
        ("AIDA_HOME", Some(home.to_str().unwrap())),
        ("HOME", Some(home.to_str().unwrap())),
        ("AIDA_AGENT_CMD", Some(mock.to_str().unwrap())),
        (crate::gate::seat_authority::GRANT_ENV, None),
        ("AIDA_SESSION_ID", Some("parent-session")),
    ]);
    // ADR-66: the standalone reviewer launch issues the child a scoped
    // reviewer grant, so the launcher needs an active grant delegating
    // `reviewer`. Minted AFTER the guard so the record lands under the
    // fixture AIDA_HOME the launch resolves. trace:STORY-1473 | ai:claude
    let grant_id = crate::gate::seat_authority::test_support::mint_grant_for(
        &project,
        &crate::current_user_id(None),
        "advisor",
        &["reviewer"],
    );
    env.set_key(crate::gate::seat_authority::GRANT_ENV, &grant_id);
    std::env::set_current_dir(&project).unwrap();
    crate::session::set_headless_vendor_override(None);

    // Resolve the vendor from the REAL codex-only project config — the same
    // call `handle_queue_work` makes before `session_start`.
    let launch_vendor = crate::session::resolve_enabled_headless_vendor(&project).unwrap();
    assert_eq!(launch_vendor, crate::session::HeadlessVendor::Codex);

    // The worktree `session_start` would already have minted by the time
    // `run_standalone_reviewer` runs in production — pre-created here, so
    // "launches codex AFTER the worktree is created" is literal: it exists
    // before the launch call below.
    let worktree = tmp.path().join("reviewer-worktree");
    std::fs::create_dir_all(&worktree).unwrap();
    assert!(worktree.is_dir(), "worktree must exist before launch");

    let verdict_path = tmp.path().join("verdict.json");
    let prompt = "/aida-review --pr 59";

    let result = run_standalone_reviewer(
        &project,
        59,
        QueueWorkLaunch::Fresh("019e0000-0000-7000-8000-0000000000bb".to_string()),
        prompt,
        None,
        "STORY-59",
        "review/story-59",
        "reviewer",
        &worktree,
        false, // no_human: false — the interactive launch (the actual bug)
        true,  // quiet: suppress the end-of-command summary noise
        &verdict_path,
        false,
        launch_vendor,
        crate::seat_clone::launcher_main().as_deref(),
        lease,
        &mut None,
    );
    // BUG-2149: the mock records no verdict, so the launch reports that —
    // but it must have got as far as spawning the vendor.
    // trace:BUG-2149 | ai:claude
    let e = result.expect_err("the mock records no verdict, so the launch reports that");
    assert!(
        e.downcast_ref::<NoReviewVerdict>().is_some(),
        "the launch must fail only for the missing verdict: {e:#}"
    );

    // trace:BUG-3078 | ai:claude
    let (tools, _) = delivered_session(&capture);
    let expected: Vec<_> = lease.iter().map(|id| format!("\"{id}\"")).collect();
    assert_eq!(tools, expected, "the session handed to the tools");

    let argv = read_captured_argv(&capture);
    let mut prefix = 0;
    while prefix + 1 < argv.len()
        && argv[prefix] == "-c"
        && argv[prefix + 1].starts_with("shell_environment_policy.set.")
    {
        prefix += 2;
    }
    assert!(
        prefix > 0,
        "child metadata overrides must precede vendor args"
    );
    let argv = argv[prefix..].to_vec();
    let expected = crate::session::codex_session_args(prompt, false, None);
    assert_eq!(argv.len(), expected.len());
    assert_eq!(&argv[..argv.len() - 1], &expected[..expected.len() - 1]);
    let delivered = argv.last().unwrap();
    assert!(delivered.contains(".aida/review-verdicts/"), "{delivered}");
    assert!(
        delivered.contains("Reviewer policy: do not run Cargo"),
        "{delivered}"
    );

    crate::session::set_headless_vendor_override(None);
}

// Exercise the real interactive Resume arms, including policy composition.
// trace:BUG-2546 | ai:codex
#[cfg(unix)]
#[test]
fn bug2546_interactive_codex_resume_receives_current_reviewer_policy() {
    if crate::test_env::run_path_isolated_test() {
        return;
    }
    assert_interactive_resume_policy(crate::session::HeadlessVendor::Codex, None);
}

// trace:BUG-2546 | ai:codex
#[cfg(unix)]
#[test]
fn bug2546_interactive_claude_resume_receives_current_reviewer_policy() {
    if crate::test_env::run_path_isolated_test() {
        return;
    }
    assert_interactive_resume_policy(crate::session::HeadlessVendor::Claude, None);
}

/// The tools of a resumed interactive Codex reviewer get the review's lease,
/// not the session of the launcher's parent nor the conversation ID.
// trace:BUG-3078 | ai:claude
#[cfg(unix)]
#[test]
fn bug_3078_s1b_resumed_interactive_reviewer_gets_lease() {
    if crate::test_env::run_path_isolated_test() {
        return;
    }
    let codex = crate::session::HeadlessVendor::Codex;
    assert_interactive_resume_policy(codex, Some("review-lease"));
}

#[cfg(unix)]
fn assert_interactive_resume_policy(vendor: crate::session::HeadlessVendor, lease: Option<&str>) {
    // This helper changes the process cwd. Keep its isolation requirement
    // explicit as well as guarding each caller, so the hygiene scanner and
    // future callers cannot accidentally run it in the shared test process.
    // trace:BUG-2546 | ai:codex
    if crate::test_env::run_path_isolated_test() {
        return;
    }
    let tmp = tempfile::tempdir().unwrap();
    let (home, project) = codex_only_project(tmp.path());
    std::fs::write(
        project.join(".aida/config.toml"),
        format!("[agents]\nenabled = [\"{}\"]\n", vendor.as_str()),
    )
    .unwrap();
    let capture = tmp.path().join("captured-argv.txt");
    let mock = write_argv_capture_mock(tmp.path(), &capture);
    let id = "019e0000-0000-7000-8000-0000000000bb";
    if vendor == crate::session::HeadlessVendor::Codex {
        let logs = project.join(".aida/headless-logs");
        std::fs::create_dir_all(&logs).unwrap();
        std::fs::write(
            logs.join(format!("pr-59-{id}.jsonl")),
            format!("{{\"type\":\"thread.started\",\"thread_id\":\"{id}\"}}\n"),
        )
        .unwrap();
    } else {
        let transcripts = home.join(".claude/projects/fixture");
        std::fs::create_dir_all(&transcripts).unwrap();
        std::fs::write(transcripts.join(format!("{id}.jsonl")), "{}\n").unwrap();
    }
    let mut env = crate::test_env::EnvVarsGuard::apply(&[
        ("AIDA_HEADLESS_VENDOR", None),
        ("AIDA_HOME", home.to_str()),
        ("HOME", home.to_str()),
        ("AIDA_AGENT_CMD", mock.to_str()),
        ("AIDA_CONTAINED", None),
        (crate::gate::seat_authority::GRANT_ENV, None),
        ("AIDA_SESSION_ID", Some("parent-session")),
    ]);
    let grant = crate::gate::seat_authority::test_support::mint_grant_for(
        &project,
        &crate::current_user_id(None),
        "advisor",
        &["reviewer"],
    );
    env.set_key(crate::gate::seat_authority::GRANT_ENV, &grant);
    std::env::set_current_dir(&project).unwrap();
    let tree = tmp.path().join("reviewer-worktree");
    // The real Codex seat probe runs in the reviewer worktree. Give that
    // fixture the same store/roster as its launcher, as a real pickup does.
    // trace:BUG-2546 | ai:codex
    std::fs::create_dir_all(tree.join(".aida")).unwrap();
    std::fs::write(
        tree.join(".aida/config.toml"),
        format!(
            "store_path = {}\n",
            toml::Value::String(project.join(".aida-store").to_string_lossy().into_owned())
        ),
    )
    .unwrap();
    let verdict_path = project.join(".aida/review-verdicts/PR-59.json");
    let result = run_standalone_reviewer(
        &project,
        59,
        QueueWorkLaunch::Resume(id.into()),
        "/aida-review --pr 59\n\nOperator scope: prior findings plus delta.",
        None,
        "PR-59",
        "pr-59",
        "reviewer",
        &tree,
        false,
        true,
        &verdict_path,
        false,
        vendor,
        crate::seat_clone::launcher_main().as_deref(),
        lease,
        &mut None,
    );
    let error = result.expect_err("the argv mock records no verdict");
    assert!(
        error.downcast_ref::<NoReviewVerdict>().is_some(),
        "{error:#}"
    );
    // Codex tools get the lease, or no session without one; Claude keeps what
    // the launcher exported. trace:BUG-3078 | ai:claude
    let (tools, child) = delivered_session(&capture);
    let expected: Vec<_> = lease.iter().map(|id| format!("\"{id}\"")).collect();
    assert_eq!(tools, expected, "the session handed to the tools");
    if vendor == crate::session::HeadlessVendor::Claude {
        assert_eq!(child, "parent-session");
    }
    let argv = read_captured_argv(&capture);
    let selector = if vendor == crate::session::HeadlessVendor::Codex {
        "resume"
    } else {
        "--resume"
    };
    assert!(
        argv.windows(2).any(|pair| pair == [selector, id]),
        "{argv:?}"
    );
    let prompt = argv.last().expect("resume must receive a prompt");
    // Policy and the current operator scope must arrive together as one new
    // message, even when the resumed thread predates the policy change.
    // trace:BUG-2546 | ai:codex
    assert!(
        prompt.contains("Operator scope: prior findings plus delta."),
        "{argv:?}"
    );
    assert_eq!(
        argv.iter()
            .filter(|arg| arg.contains("Reviewer policy:"))
            .count(),
        1,
        "policy must be delivered exactly once: {argv:?}"
    );
    if vendor == crate::session::HeadlessVendor::Codex {
        assert!(!prompt.starts_with('/'), "{argv:?}");
        assert!(prompt.contains(".aida/review-verdicts/"), "{argv:?}");
    } else {
        assert!(prompt.starts_with("/aida-review --pr 59"), "{argv:?}");
    }
    assert!(prompt.contains("do not run Cargo or local test/build commands unless explicitly requested by the operator"), "{argv:?}");
    assert!(prompt.contains("exit immediately"), "{argv:?}");
    assert!(
        prompt.contains("Use source and existing CI evidence"),
        "{argv:?}"
    );
    assert!(
        prompt.contains("After successfully recording your verdict"),
        "{argv:?}"
    );
    assert!(
        !prompt.contains("If recording the verdict fails"),
        "{argv:?}"
    );
}

/// BUG-1607: the vendor half of the `aida review` launch kernel on its own.
/// `review_spec_resolve_vendor` only checks that the mock binary exists
/// (`is_file`), so unlike the launch test below it needs no shell mock and
/// runs on every OS, Windows included.
// trace:BUG-1607 trace:BUG-1648 | ai:claude
// trace:TASK-1748 | ai:antigravity
#[test]
fn review_spec_resolve_vendor_picks_codex_for_codex_only_project() {
    if crate::test_env::run_path_isolated_test() {
        return;
    }
    let tmp = tempfile::tempdir().unwrap();
    let (home, project) = codex_only_project(tmp.path());
    let mock = tmp.path().join("mock-agent");
    std::fs::write(&mock, "").unwrap();

    let _env = crate::test_env::EnvVarsGuard::apply(&[
        ("AIDA_HEADLESS_VENDOR", None),
        ("AIDA_HOME", Some(home.to_str().unwrap())),
        ("HOME", Some(home.to_str().unwrap())),
        ("AIDA_AGENT_CMD", Some(mock.to_str().unwrap())),
    ]);
    crate::session::set_headless_vendor_override(None);

    let vendor = review_spec_resolve_vendor(&project, false)
        .expect("codex-only project must resolve cleanly")
        .expect("no_agent is false, so a vendor must be resolved");
    assert_eq!(vendor, crate::session::HeadlessVendor::Codex);

    crate::session::set_headless_vendor_override(None);
}

/// BUG-1607: the `aida review <spec>` / `aida human review <spec>` launch
/// kernel — `review_spec_resolve_vendor` (resolves + preflights, the code
/// `handle_review_spec` runs before acquiring its review lease) followed by
/// `review_spec_launch_reviewer` (the code it runs at the actual launch
/// site). Same codex-only fixture + `AIDA_AGENT_CMD` mock as above; this is
/// `handle_review_spec`'s real vendor-resolution-and-launch code, not a
/// re-implemented stand-in for it — `handle_review_spec` itself cannot run
/// here because it gates on a real interactive TTY.
// trace:BUG-1607 | ai:claude
// The mock is a `#!/bin/sh` script, which Windows cannot spawn (os error
// 193); same unix gating as the other shell-mock launch tests.
// trace:BUG-1646 | ai:claude
#[cfg(unix)]
// trace:TASK-1748 | ai:antigravity
#[test]
fn review_spec_resolve_and_launch_uses_codex_for_codex_only_project() {
    if crate::test_env::run_path_isolated_test() {
        return;
    }
    let tmp = tempfile::tempdir().unwrap();
    let (home, project) = codex_only_project(tmp.path());
    let capture = tmp.path().join("captured-argv.txt");
    let mock = write_argv_capture_mock(tmp.path(), &capture);

    let mut env = crate::test_env::EnvVarsGuard::apply(&[
        ("AIDA_HEADLESS_VENDOR", None),
        ("AIDA_HOME", Some(home.to_str().unwrap())),
        ("HOME", Some(home.to_str().unwrap())),
        ("AIDA_AGENT_CMD", Some(mock.to_str().unwrap())),
        (crate::gate::seat_authority::GRANT_ENV, None),
    ]);
    // ADR-66: the reviewer launch issues a scoped child grant validated
    // against the project root (pinned through the ambient seam), so the
    // launcher needs a grant delegating `reviewer`. Minted AFTER the guard so
    // the record lands under the fixture AIDA_HOME.
    // trace:STORY-1473 | ai:claude
    let grant_id = crate::gate::seat_authority::test_support::mint_grant_for(
        &project,
        &crate::current_user_id(None),
        "advisor",
        &["reviewer"],
    );
    env.set_key(crate::gate::seat_authority::GRANT_ENV, &grant_id);
    std::env::set_current_dir(&project).unwrap();
    let outer = crate::test_ambient::replace(Some(crate::test_ambient::Ambient {
        project_root: project.clone(),
        stdin_is_terminal: false,
        stdout_is_terminal: false,
        stderr_is_terminal: false,
    }));
    crate::session::set_headless_vendor_override(None);

    // The exact resolution `handle_review_spec` runs before acquiring its
    // review lease.
    let vendor = review_spec_resolve_vendor(&project, false)
        .expect("codex-only project must resolve cleanly")
        .expect("no_agent is false, so a vendor must be resolved");
    assert_eq!(vendor, crate::session::HeadlessVendor::Codex);

    let prompt = "/aida-review --pr 52";
    let launch = review_spec_launch_reviewer(vendor, "review-story-52", prompt, "session-52");
    crate::test_ambient::replace(outer);
    let (status, _grant) = launch.expect("launch with a reachable mock must succeed");
    assert!(status.success());

    let argv = read_captured_argv(&capture);
    let mut prefix = 0;
    while prefix + 1 < argv.len()
        && argv[prefix] == "-c"
        && argv[prefix + 1].starts_with("shell_environment_policy.set.")
    {
        prefix += 2;
    }
    assert!(
        prefix > 0,
        "child metadata overrides must precede vendor args"
    );
    let argv = argv[prefix..].to_vec();
    assert_eq!(
        argv,
        crate::session::codex_session_args(prompt, false, None),
        "review_spec_launch_reviewer must spawn codex with codex_session_args' argv, not claude"
    );

    crate::session::set_headless_vendor_override(None);
}

/// BUG-1607: `no_agent` never resolves or launches anything — including on
/// a codex-only project — matching `handle_review_spec`'s degrade-honest
/// `--no-agent` path.
// trace:BUG-1607 | ai:claude
#[test]
fn review_spec_resolve_vendor_no_agent_skips_resolution() {
    let tmp = tempfile::tempdir().unwrap();
    let (_home, project) = codex_only_project(tmp.path());
    assert_eq!(review_spec_resolve_vendor(&project, true).unwrap(), None);
}
