//! TASK-2712: the native Codex write set's pure parts, and the ratchet that
//! every Codex spawn path gets it from the one shared helper. The write set
//! against a real seat clone is tested beside the BUG-2169 clone fixture
//! (`bug_2169_contained_clone_bwrap_tests.rs`), the publication end to end
//! beside the seat-publish fixture (`bug_home_038_seat_publish_tests.rs`).
//! trace:TASK-2712 | ai:claude

use super::*;

fn s(v: &[&str]) -> Vec<String> {
    v.iter().map(|x| x.to_string()).collect()
}

/// Outside a git repository there are no write roots, so the posture carries
/// no `--add-dir` at all: the write set fails closed.
#[test]
fn no_write_roots_means_the_bare_posture() {
    let tmp = tempfile::tempdir().unwrap();
    let flags =
        codex_native_sandbox_flags_for_roots(None, tmp.path(), &[], Some("reviewer")).unwrap();
    assert_eq!(flags, s(&CODEX_NATIVE_POSTURE));
    assert!(carries_native_posture(&flags));
}

/// A tree outside git rescopes to the bare posture; the `--add-dir` run the
/// helper emitted is replaced, the arguments around it are kept, and an
/// argv without the native posture is never touched.
#[test]
fn rescope_replaces_only_the_emitted_add_dir_run() {
    let tmp = tempfile::tempdir().unwrap();
    let mut args = s(&[
        "--no-daemon",
        "--sandbox",
        "workspace-write",
        "--ask-for-approval",
        "never",
        "--add-dir",
        "/old/main/.aida-store",
        "--add-dir",
        "/old/main/.aida/cache-db",
        "--model",
        "m",
    ]);
    rescope_codex_native_flags(None, &mut args, tmp.path(), None).unwrap();
    assert_eq!(
        args,
        s(&[
            "--no-daemon",
            "--sandbox",
            "workspace-write",
            "--ask-for-approval",
            "never",
            "--model",
            "m",
        ])
    );

    let mut other = s(&[
        "--dangerously-bypass-approvals-and-sandbox",
        "--add-dir",
        "/x",
    ]);
    let before = other.clone();
    rescope_codex_native_flags(None, &mut other, tmp.path(), None).unwrap();
    assert_eq!(other, before);
}

/// Advisor F7: a rescope strips EVERY `--add-dir`, not only the run after
/// the posture: a user `--add-dir` elsewhere (either spelling) is gone.
// trace:TASK-2712 | ai:claude
#[test]
fn rescope_strips_every_user_add_dir() {
    let tmp = tempfile::tempdir().unwrap();
    let mut args = s(&[
        "--add-dir",
        "/early",
        "--sandbox",
        "workspace-write",
        "--ask-for-approval",
        "never",
        "--add-dir",
        "/old/main/.aida-store",
        "--model",
        "m",
        "--add-dir",
        "/",
        "--add-dir=/etc",
    ]);
    rescope_codex_native_flags(None, &mut args, tmp.path(), Some("reviewer")).unwrap();
    assert_eq!(
        args,
        s(&[
            "--sandbox",
            "workspace-write",
            "--ask-for-approval",
            "never",
            "--model",
            "m",
        ])
    );
}

/// Advisor F7: the `--bg` override check refuses a foreign `--add-dir`
/// (outside AIDA's own run, `=`-spelled, `/` itself, or with no native
/// posture at all) and accepts AIDA's own run.
// trace:TASK-2712 | ai:claude
#[test]
fn foreign_add_dir_is_refused_and_the_own_run_is_accepted() {
    let posture = s(&CODEX_NATIVE_POSTURE);
    let mut own = posture.clone();
    own.extend(s(&[
        "--add-dir",
        "/m/.aida-store",
        "--add-dir",
        "/m/.aida/cache-db",
    ]));
    refuse_foreign_add_dir(&own).unwrap();
    crate::agent_launch::agent_codex_background::refuse_posture_overrides(&own).unwrap();

    let mut cases: Vec<Vec<String>> = Vec::new();
    let mut later = own.clone();
    later.extend(s(&["--model", "m", "--add-dir", "/"]));
    cases.push(later);
    let mut adjacent_root = own.clone();
    adjacent_root.extend(s(&["--add-dir", "/"]));
    cases.push(adjacent_root);
    let mut relative = posture.clone();
    relative.extend(s(&["--add-dir", "etc"]));
    cases.push(relative);
    let mut equals = own.clone();
    equals.push("--add-dir=/etc".into());
    cases.push(equals);
    cases.push(s(&["--add-dir", "/m/.aida-store", "exec", "p"]));
    for args in cases {
        let err = refuse_foreign_add_dir(&args).unwrap_err().to_string();
        assert!(err.contains("outside AIDA's own"), "{args:?}: {err}");
        let err = crate::agent_launch::agent_codex_background::refuse_posture_overrides(&args)
            .unwrap_err()
            .to_string();
        assert!(err.contains("--bg"), "{args:?}: {err}");
    }
}

/// Advisor F7: the agents.toml / `--extra-flag` passthrough never forwards
/// a write root.
// trace:TASK-2712 | ai:claude
#[test]
fn user_passthrough_add_dir_is_refused() {
    refuse_user_add_dir(&s(&["--model", "m"]), "--extra-flag").unwrap();
    for flags in [
        s(&["--add-dir", "/"]),
        s(&["--model", "m", "--add-dir=/home"]),
    ] {
        let err = refuse_user_add_dir(&flags, "[agents.codex] default_flags")
            .unwrap_err()
            .to_string();
        assert!(err.contains("default_flags"), "{err}");
        assert!(err.contains("outside AIDA's own write set"), "{err}");
    }
}

/// Advisor F8: a native resume takes the write set of the RESUMED lane's
/// tree, not this process's cwd: a lane outside git gets the bare posture
/// even though this test process runs inside a git checkout.
// trace:TASK-2712 | ai:claude
// The outside-repository fixture uses Linux's /tmp rather than inherited TMPDIR.
// trace:BUG-2634 | ai:codex
#[cfg(target_os = "linux")]
#[test]
fn a_native_resume_uses_the_resumed_lanes_tree() {
    // TMPDIR can be the lane's cargo scratch directory beneath a checkout.
    // This case specifically needs a tree outside Git, independent of TMPDIR.
    // trace:BUG-2634 | ai:codex
    let tmp = tempfile::tempdir_in("/tmp").unwrap();
    assert!(crate::find_project_root_from(tmp.path()).is_err());
    let lane = crate::session::CodexLane {
        tree: tmp.path(),
        role: Some("reviewer"),
        host_main: None,
    };
    let args =
        crate::session::codex_interactive_resume_args("t-1", Some(lane), false, false).unwrap();
    let mut want = s(&CODEX_NATIVE_POSTURE);
    want.extend(s(&["resume", "t-1"]));
    assert_eq!(args, want);
}

/// A plan lane (BUG-2394 read-only) drops the write set with the posture.
#[test]
fn a_read_only_plan_lane_drops_every_add_dir() {
    let args = crate::session::codex_read_only_args(s(&[
        "--sandbox",
        "workspace-write",
        "--ask-for-approval",
        "never",
        "--add-dir",
        "/m/.aida-store",
        "--add-dir=/m/.aida/cache-db",
        "exec",
        "p",
    ]));
    assert_eq!(
        args,
        s(&[
            "--sandbox",
            "read-only",
            "--ask-for-approval",
            "never",
            "exec",
            "p"
        ])
    );
}

/// N1 with the N3 fallback: only a native Codex lane is refused publication,
/// and outside a seat clone the refusal names the reason and the way out.
/// (The in-clone refusal, which points at the host commit, is tested beside
/// the seat-publish fixture.)
#[test]
fn publication_outside_a_clone_is_refused_only_for_native_codex() {
    let tmp = tempfile::tempdir().unwrap();
    let tree = tmp.path();
    aida_testkit::test_git::commit_fixture(tree);
    for result in [
        refuse_native_publication(Some("native"), tree),
        crate::native_publication::declare(tree, None, "fix: example", false, false),
    ] {
        let err = result.unwrap_err().to_string();
        assert!(err.contains("go to the claimed feature worktree"));
        assert!(!err.contains('`'), "{err}");
    }
    for posture in [None, Some("aida"), Some("none")] {
        refuse_native_publication(posture, tmp.path()).unwrap();
    }
}

/// Advisor ruling 2026-11-03 18:32: the gate ledger is a reviewer grant
/// only. The one role constant is `reviewer`.
#[test]
fn the_gate_ledger_role_is_the_reviewer() {
    assert_eq!(GATE_LEDGER_ROLE, "reviewer");
}

/// The source of `src/<file>`.
fn production_source(file: &str) -> String {
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("src")
        .join(file);
    std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("{}: {e}", path.display()))
}

/// N4 ratchet: the native posture is spelled once, here; every Codex spawn
/// path gets its argv from this module, directly or through
/// `tool_contained_flags("codex")`, which delegates to it; and the detached
/// `--bg` lane (`agent_codex_background.rs`) rescopes the set to its own tree
/// and asks for a seat clone.
#[test]
fn every_codex_spawn_path_gets_the_shared_write_set() {
    let src_dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    let mut offenders = Vec::new();
    let mut stack = vec![src_dir.clone()];
    while let Some(dir) = stack.pop() {
        for entry in std::fs::read_dir(&dir).unwrap().flatten() {
            let path = entry.path();
            if path.is_dir() {
                if path.file_name().is_some_and(|n| n != "tests") {
                    stack.push(path);
                }
                continue;
            }
            if path.extension().is_none_or(|e| e != "rs") {
                continue;
            }
            let rel = path
                .strip_prefix(&src_dir)
                .unwrap()
                .to_string_lossy()
                .to_string();
            if rel == "codex_native_sandbox.rs" || rel.ends_with("_tests.rs") {
                continue;
            }
            let src = production_source(&rel);
            // trace:STORY-2539 | ai:codex
            // Inline test fixtures can spell argv directly; only production
            // builders must delegate to the shared write-set helper.
            let lines: Vec<_> = src.lines().collect();
            let tests = crate::seat_clone::clone_git_ratchet_tests::test_module_lines(&lines);
            let flat: String = lines
                .iter()
                .enumerate()
                .filter(|(line, _)| !tests.contains(line))
                .flat_map(|(_, text)| text.split_whitespace())
                .collect();
            // An argv that spells the posture itself instead of asking the
            // helper. `config_cmd.rs` renders it for display only.
            let builds = flat.contains("\"--sandbox\".to_string(),\"workspace-write\"")
                || (rel != "config_cmd.rs"
                    && flat.contains("\"--sandbox\".into(),\"workspace-write\""));
            if builds {
                offenders.push(rel);
            }
        }
    }
    assert!(
        offenders.is_empty(),
        "these files build the native Codex posture without the shared write set \
         (use crate::codex_native_sandbox): {offenders:?}"
    );

    let launch: String = production_source("agent_launch.rs")
        .split_whitespace()
        .collect();
    assert!(
        launch.contains(
            "\"codex\"=>crate::codex_native_sandbox::codex_native_sandbox_flags(host_main)?"
        ),
        "tool_contained_flags(\"codex\") must delegate to the shared helper"
    );
    assert!(
        launch.contains("crate::codex_native_sandbox::rescope_codex_native_flags("),
        "rescope_contained_settings must rescope a Codex launch"
    );
    let bg: String = production_source("agent_codex_background.rs")
        .split_whitespace()
        .collect();
    assert!(
        bg.contains(
            "crate::agent_launch::rescope_contained_settings(&mutconfig,&plan.launch_cwd,plan.role.as_deref(),)?"
        ),
        "the --bg lane must rescope its write set to its own tree and role"
    );
    assert!(
        bg.contains(
            "prepare_agent_launch_attempt_on_branch(&project_root,role,spec,\"codex\",name,cwd_ref,true,"
        ),
        "the --bg lane must ask for a seat clone"
    );
    // Every agent-new launch passes the plan's role, so the gate ledger
    // follows the role (reviewer only).
    assert_eq!(
        launch
            .matches(
                "rescope_contained_settings(&mutconfig,&plan.launch_cwd,plan.role.as_deref())?"
            )
            .count(),
        2,
        "both agent-new paths must rescope with the plan's role"
    );

    // Advisor F2: every reviewer-capable Codex path passes the lane's role
    // to the one helper: headless spawns and coordinators by seat,
    // `exec_codex_session` and the queue-work resume by the lane's role, the
    // interactive reviewer plan and the reviewer resume as `reviewer`.
    let session: String = [
        "session/list.rs",
        "session/interactive.rs",
        "session/headless.rs",
        "session/containment.rs",
        "session/lease_lock.rs",
    ]
    .map(production_source)
    .join("\n")
    .split_whitespace()
    .collect();
    assert!(
        session.contains(
            "rescope_native_codex_for_seat(host_main,vendor,&mutargs,&headless_worktree_root(),seat.as_str(),)?"
        ),
        "the headless spawn must rescope by its seat"
    );
    assert!(
        session.contains("rescope_native_codex_for_seat(host_main,vendor,&mutargs,cwd,seat)?"),
        "the headless resume must rescope by its seat, in the resumed tree"
    );
    assert!(
        session.contains(
            "crate::codex_native_sandbox::codex_native_sandbox_flags_in(host_main,&headless_worktree_root(),Some(\"reviewer\"),)?"
        ),
        "the interactive reviewer plan must ask for the reviewer write set"
    );
    assert!(
        session.contains(
            "crate::codex_native_sandbox::codex_native_sandbox_flags_in(host_main,&headless_worktree_root(),role,)?"
        ),
        "exec_codex_session must pass its role"
    );
    assert_eq!(
        session
            .matches("crate::tool_contained_flags(None,\"codex\")")
            .count()
            + session
                .matches("crate::tool_contained_flags(host_main,\"codex\")")
                .count(),
        1,
        "only the interactive session config (rescoped by agent new) may take \
         the cwd-resolved, role-less set in session.rs"
    );
    // trace:STORY-2539 | ai:codex
    // Headless composition moved behind the vendor profile. Keep the same
    // role-less-helper count and seat-rescoping requirement across that move.
    let headless: String = production_source("vendors/headless.rs")
        .split_whitespace()
        .collect();
    assert_eq!(headless.matches("crate::tool_contained_flags(").count(), 1);
    assert!(
        headless
            .contains("Some(crate::tool_contained_flags(host_main,vendor.profile().executable,)?)"),
        "headless_vendor_args must obtain its profile's posture from the shared helper"
    );
    let queue: String = production_source("queue_cmd/work.rs")
        .split_whitespace()
        .collect();
    // trace:BUG-2699 | ai:claude — the brief-delivery hook trails the role;
    // the lane's role still selects its write set.
    assert!(queue.contains(
        "child_grant_id.as_deref(),Some(&crate::canonical_role_name(&role)),on_brief_delivery,);"
    ));
    // TASK-2032: the reviewer resume carries the pinned host main.
    assert!(queue.contains("role:Some(\"reviewer\"),host_main,"));
}

/// Advisor F2: a composed native Codex argv rescoped by seat. Outside git
/// (no write roots) the posture survives and nothing else is granted; a
/// non-Codex argv is untouched. The ledger itself is asserted against a real
/// seat clone beside the BUG-2169 fixture.
// trace:TASK-2712 | ai:claude
#[test]
fn rescope_by_seat_touches_only_native_codex() {
    let tmp = tempfile::tempdir().unwrap();
    let mut codex = s(&CODEX_NATIVE_POSTURE);
    codex.extend(s(&["--add-dir", "/x", "exec", "p"]));
    crate::session::rescope_native_codex_for_seat(
        None,
        crate::session::HeadlessVendor::Codex,
        &mut codex,
        tmp.path(),
        "reviewer",
    )
    .unwrap();
    let mut want = s(&CODEX_NATIVE_POSTURE);
    want.extend(s(&["exec", "p"]));
    assert_eq!(codex, want);
    let mut claude = s(&["--add-dir", "/x", "-p"]);
    let before = claude.clone();
    crate::session::rescope_native_codex_for_seat(
        None,
        crate::session::HeadlessVendor::Claude,
        &mut claude,
        tmp.path(),
        "reviewer",
    )
    .unwrap();
    assert_eq!(claude, before);
}
/// BUG-2985: the workspace and each extra grant clear the host hooks. trace:BUG-2985 | ai:claude
#[test]
fn bug_2985_codex_checks_workspace_and_extra_grants() {
    if aida_testkit::test_env::run_path_isolated_test_in_scratch() {
        return;
    }
    use crate::contained_boundary::hook_overlap_refusal as refusal;
    let home = std::fs::canonicalize(crate::home_dir().unwrap()).unwrap();
    let hooks = home.join(".config/aida/hooks");
    crate::test_git::commit_fixture(&home);
    let err = codex_native_sandbox_flags_in(None, &home, None).unwrap_err();
    assert_eq!(err.to_string(), refusal(&home, &hooks));
    let main = home.join("main");
    let mailbox = main.join(".aida/mailbox");
    std::fs::create_dir_all(&mailbox).unwrap();
    crate::test_git::commit_fixture(&main);
    crate::test_git::submodule::git(&main, &["worktree", "add", "-q", "../wt"]);
    let flags = codex_native_sandbox_flags_in(None, &home.join("wt"), None).unwrap();
    let grant = ["--add-dir", mailbox.to_str().unwrap()];
    assert!(flags.windows(2).any(|w| w == grant), "{flags:?}");
    std::fs::create_dir_all(hooks.parent().unwrap()).unwrap();
    std::os::unix::fs::symlink(&mailbox, &hooks).unwrap();
    let err = codex_native_sandbox_flags_in(None, &home.join("wt"), None).unwrap_err();
    assert_eq!(err.to_string(), refusal(&mailbox, &mailbox));
}
/// BUG-2985: `aida agent new` through its real boundary, contained by the
/// project config, from `launcher`; a fake vendor records that it ran.
fn bug_2985_agent_new(
    vendor: &'static str,
    bg: bool,
    launcher: &Path,
    child: &Path,
) -> Result<bool> {
    use crate::agent_launch::*;
    let bin = tempfile::tempdir().unwrap();
    let fake = bin.path().join("vendor");
    crate::test_exec::write_executable(&fake, "#!/bin/sh\ntouch \"$0.ran\"\n");
    std::fs::create_dir_all(child.join(".aida")).unwrap();
    let policy = "[contained]\nenable = true\n[contained.vendors]\ncodex = \"native\"\n";
    std::fs::write(child.join(".aida/config.toml"), policy).unwrap();
    if child.join(".git").exists() {
        let git = |args: &[&str]| crate::test_git::submodule::git(child, args);
        git(&["add", ".aida/config.toml"]);
        let commit = "-c user.name=f -c user.email=f@localhost commit -qm p --allow-empty";
        git(&commit.split(' ').collect::<Vec<_>>());
    }
    let os_wrap = [("AIDA_OS_WRAP", Some("0"))];
    let guard = crate::test_env::AmbientGuard::hermetic_with_seat_and;
    let _ambient = guard(child, "advisor", &["implementer"], &os_wrap);
    let _launcher = crate::session::contained_cwd_seam::pin(launcher);
    let config = AgentLaunchConfig {
        delegate_seats: Vec::new(),
        agent_type: vendor,
        binary: Box::leak(fake.display().to_string().into_boxed_str()),
        default_args: Vec::new(),
        prompt_style: AgentPromptStyle::Positional,
        contained: false,
    };
    let launch = [agent_new_with_config, agent_new_bg_dispatch][usize::from(bg)];
    launch(
        config,
        None,
        None,
        false,
        Some(child),
        AgentContextOptions::new(false, false),
        false,
        false,
        false,
        false,
        AgentPromptOptions::new(Some("work".into()), false),
        AgentResumeOptions::new(false, None, false, false),
        AgentDefaultFlagOptions::new(true, Vec::new(), None),
        None,
        None,
        false,
    )?;
    Ok(bin.path().join("vendor.ran").exists())
}
/// BUG-2985: a Codex launch and a Claude `--bg` dispatch check the child's
/// final write set, not the launcher's Git root. trace:BUG-2985 | ai:claude
#[test]
fn bug_2985_agent_new_checks_the_final_write_set() {
    if aida_testkit::test_env::run_path_isolated_test_in_scratch() {
        return;
    }
    use crate::contained_boundary::hook_overlap_refusal as refusal;
    let home = std::fs::canonicalize(crate::home_dir().unwrap()).unwrap();
    let (child, over) = (home.join("child"), home.join(".config"));
    for dir in [&home, &child, &over] {
        std::fs::create_dir_all(dir).unwrap();
        crate::test_git::commit_fixture(dir);
    }
    let want = refusal(&over, &over.join("aida/hooks"));
    for (vendor, bg) in [("codex", false), ("claude", true)] {
        assert!(
            bug_2985_agent_new(vendor, bg, &home, &child).unwrap(),
            "{vendor}"
        );
        let err = bug_2985_agent_new(vendor, bg, &home, &over).unwrap_err();
        assert_eq!(format!("{err:#}"), want, "{vendor}");
    }
}
/// BUG-2985: a fresh Claude launch outside Git checks its cwd (no write
/// roots, no grants). trace:BUG-2985 | ai:claude
#[test]
fn bug_2985_fresh_claude_outside_git_checks_its_cwd() {
    if aida_testkit::test_env::run_path_isolated_test_in_scratch() {
        return;
    }
    use crate::contained_boundary::hook_overlap_refusal as refusal;
    let home = std::fs::canonicalize(crate::home_dir().unwrap()).unwrap();
    let cwd = home.join(".config");
    std::fs::create_dir(&cwd).unwrap();
    assert!(crate::session::contained_session_write_roots_from(&cwd).is_empty());
    let launcher = tempfile::tempdir().unwrap();
    let err = bug_2985_agent_new("claude", false, launcher.path(), &cwd).unwrap_err();
    assert_eq!(format!("{err:#}"), refusal(&cwd, &cwd.join("aida/hooks")));
}
/// BUG-2985: a full `codex --bg` launch from `child` with its lanes under
/// `lanes`; a started worker leaves `~/codex.ran`. trace:BUG-2985 | ai:claude
fn bug_2985_codex_bg(lanes: &str) -> anyhow::Result<()> {
    use crate::agent_launch::*;
    let home = std::fs::canonicalize(crate::home_dir().unwrap()).unwrap();
    let (child, over) = (home.join("child"), home.join(".config"));
    for dir in [&home, &child, &over] {
        std::fs::create_dir_all(dir).unwrap();
        crate::test_git::commit_fixture(dir);
    }
    let bin = tempfile::tempdir().unwrap();
    let ran = home.join("codex.ran").display().to_string(); // native: no script shim
    let c = format!("int creat(const char*,int);int main(){{creat(\"{ran}\",384);}}");
    std::fs::write(bin.path().join("codex.c"), c).unwrap();
    let mut cc = std::process::Command::new("cc");
    let cc = cc.current_dir(bin.path()).args(["-o", "codex", "codex.c"]);
    assert!(cc.status().unwrap().success());
    std::fs::create_dir_all(child.join(".aida")).unwrap();
    let policy = "[contained]\nenable = true\n[contained.vendors]\ncodex = \"native\"\n";
    let lanes = aida_core::toml_quote::toml_string(&home.join(lanes).display().to_string());
    let pool = format!("{policy}[worktree_pool]\nworktree_parent = {lanes}\n");
    std::fs::write(child.join(".aida/config.toml"), pool).unwrap();
    crate::test_git::submodule::git(&child, &["add", ".aida/config.toml"]);
    crate::test_git::commit_fixture(&child);
    let path = format!("{}:/usr/bin:/bin", bin.path().display());
    let env = [("AIDA_OS_WRAP", Some("0")), ("PATH", Some(path.as_str()))];
    let guard = crate::test_env::AmbientGuard::hermetic_with_seat_and;
    let _ambient = guard(&child, "advisor", &["implementer"], &env);
    let _launcher = crate::session::contained_cwd_seam::pin(&home);
    agent_codex_background::agent_new_codex_bg(agent_codex_background::CodexBgRequest {
        role: Some("implementer".into()),
        spec: Some("BUG-1".into()),
        force: false,
        cwd: None,
        bypass_sandbox: false,
        context: AgentContextOptions::new(false, false),
        noexec: false,
        show_prompt: false,
        verbose: false,
        prompt: AgentPromptOptions::new(Some("work".into()), false),
        resume: AgentResumeOptions::new(false, None, false, true),
        flag_options: AgentDefaultFlagOptions::new(true, Vec::new(), None),
        name: None,
        description: None,
        no_mail_wake: false,
        branch: None,
        base: None,
    })
}
/// BUG-2985: a planned lane over the hook folder is refused; no worker starts.
#[test]
fn bug_2985_codex_bg_refuses_a_planned_lane_over_the_hooks() {
    if aida_testkit::test_env::run_path_isolated_test_in_scratch() {
        return;
    }
    let home = std::fs::canonicalize(crate::home_dir().unwrap()).unwrap();
    let child = crate::home_dir().unwrap().join("child"); // the launcher's folder
    std::fs::create_dir_all(&child).unwrap();
    std::env::set_current_dir(child).unwrap();
    let err = format!("{:#}", bug_2985_codex_bg(".config/aida/hooks").unwrap_err());
    let hooks = home.join(".config/aida/hooks").display().to_string();
    let lane = format!("writable folder '{hooks}/");
    let tail = format!("overlaps the host hook folder '{hooks}'.");
    assert!(err.contains(&lane) && err.ends_with(&tail), "{err}");
    assert!(!home.join("codex.ran").exists(), "no worker starts");
}
/// BUG-2985: a disjoint planned lane gets past the last folder check. After it
/// the launch issues the grant (no keyring: first refusal), and only a child
/// with that grant is probed (the fake prints no evidence: second refusal).
#[test]
fn bug_2985_codex_bg_passes_a_disjoint_planned_lane() {
    if aida_testkit::test_env::run_path_isolated_test_in_scratch() {
        return;
    }
    let child = crate::home_dir().unwrap().join("child"); // the launcher's folder
    std::fs::create_dir_all(&child).unwrap();
    std::env::set_current_dir(child).unwrap();
    let err = bug_2985_codex_bg("lanes").map_or_else(|e| format!("{e:#}"), |()| String::new());
    let keyring = "its grant key could not be put in a session keyring"; // trace:BUG-2985 | ai:claude
    let p = "Codex requested-seat preflight returned no validated seat evidence";
    assert!(["", p].contains(&&*err) || err.contains(keyring), "{err}");
}
/// BUG-2985: an unresolvable grant refuses before any flag renders.
#[test]
fn bug_2985_unresolvable_grant_refuses() {
    if aida_testkit::test_env::run_path_isolated_test_in_scratch() {
        return;
    }
    let tmp = tempfile::tempdir().unwrap();
    let gone = tmp.path().join("gone");
    std::os::unix::fs::symlink(tmp.path().join("nowhere"), &gone).unwrap();
    let err = codex_native_sandbox_flags_for_roots(None, &gone, &[], None).unwrap_err();
    let want = format!("'{}' could not be resolved.", gone.display());
    assert!(err.to_string().ends_with(&want), "{err}");
}
/// BUG-2985: a dangling hook-folder ancestor refuses before any flag renders.
#[test]
fn bug_2985_dangling_hook_ancestor_refuses() {
    if aida_testkit::test_env::run_path_isolated_test_in_scratch() {
        return;
    }
    let home = std::fs::canonicalize(crate::home_dir().unwrap()).unwrap();
    std::os::unix::fs::symlink(home.join("nowhere"), home.join(".config")).unwrap();
    let tmp = tempfile::tempdir().unwrap();
    let err = codex_native_sandbox_flags_for_roots(None, tmp.path(), &[], None).unwrap_err();
    assert!(err.to_string().contains("host hook folder"), "{err}");
}
