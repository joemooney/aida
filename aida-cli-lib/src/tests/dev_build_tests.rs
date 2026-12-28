//! STORY-1646: `aida dev build` / `aida dev rollback` pipeline tests.
//!
//! Every test runs against temp dirs (target, live, link) and fake
//! [`BuildSteps`]; the stamp regression builds a tiny throwaway crate. Nothing
//! here touches the host's live binaries or signals MCP servers.
// trace:STORY-1646 | ai:claude

use super::*;
use std::fs;

struct Fixture {
    _tmp: tempfile::TempDir,
    layout: DevLayout,
}

fn fixture() -> Fixture {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let layout = DevLayout {
        repo: root.join("repo"),
        target_dir: root.join("repo").join("target"),
        live_dir: root.join("share").join("aida").join("live"),
        link_dir: root.join("bin"),
    };
    fs::create_dir_all(&layout.repo).unwrap();
    Fixture { _tmp: tmp, layout }
}

fn write(path: &Path, body: &str) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, body).unwrap();
}

fn read(path: &Path) -> String {
    fs::read_to_string(path).unwrap()
}

fn put_live(layout: &DevLayout, tag: &str) {
    for n in LIVE_BINARIES {
        write(&layout.live(n), &format!("{tag}-{n}"));
    }
}

/// HEAD of the fake clean checkout; the fake staged banner reports its prefix.
const HEAD: &str = "abc1234567890def1234567890abc1234567890d";

fn clean_main() -> CheckoutState {
    CheckoutState {
        branch: Some("main".into()),
        has_upstream: true,
        head: Some(HEAD.into()),
        ..Default::default()
    }
}

/// Fake steps: `build` writes `<tag>-<name>` into target/agent; failures are
/// switchable; every call is recorded.
struct FakeSteps {
    states: Vec<CheckoutState>,
    build_tag: String,
    fail_build: bool,
    fail_smoke: bool,
    confirm_answer: bool,
    fail_guard: bool,
    fail_mail_wake: bool,
    /// What `aida` on PATH resolves to (None: not on PATH).
    path_aida: Option<PathBuf>,
    /// The `aida` path and its contents at each smoke test.
    smoked: Vec<(PathBuf, String)>,
    /// Runs inside the build, before the binaries are written.
    on_build: Option<Box<dyn FnMut()>>,
    /// Runs inside the smoke test (e.g. a concurrent build rewriting target/).
    on_smoke: Option<Box<dyn FnMut()>>,
    /// What `version_sha` reports for the staged `aida`.
    staged_sha: Option<String>,
    /// What `rerecord_retention` reports (the fresh scan's outcome).
    rerecord: RetentionRerecord,
    /// Answers to successive green-main CI checks (missing = allowed).
    // trace:STORY-2897 | ai:claude
    green: Vec<Option<String>>,
    /// The promotion policy the fake reports.
    promote: crate::landing_policy::PromoteFrom,
    read_promotion_policy: bool,
    /// The error of the first landing policy read only.
    first_policy_error: Option<String>,
    /// Answers to successive no-new-failures decisions (missing = allowed).
    // trace:STORY-2912 | ai:claude
    nnf: Vec<crate::promotion_failures::Decision>,
    calls: Vec<String>,
}

impl FakeSteps {
    fn new(state: CheckoutState) -> Self {
        Self {
            states: vec![state],
            build_tag: "NEW".into(),
            fail_build: false,
            fail_smoke: false,
            confirm_answer: false,
            fail_guard: false,
            fail_mail_wake: false,
            path_aida: None,
            smoked: Vec::new(),
            on_build: None,
            on_smoke: None,
            staged_sha: Some("abc1234567+dirty".into()),
            rerecord: RetentionRerecord::NothingRecorded,
            green: Vec::new(),
            promote: crate::landing_policy::PromoteFrom::CleanMain,
            read_promotion_policy: false,
            first_policy_error: None,
            nnf: Vec::new(),
            calls: Vec::new(),
        }
    }
    fn called(&self, step: &str) -> bool {
        self.calls.iter().any(|c| c == step)
    }
    fn guarded(&self, binary: &Path) -> bool {
        self.called(&format!("guard:{}", binary.display()))
    }
}

impl BuildSteps for FakeSteps {
    fn landing_policy(
        &mut self,
        repo: &Path,
    ) -> Result<crate::landing_policy::LandingPolicy, String> {
        match self.first_policy_error.take() {
            Some(why) => Err(why),
            None if self.read_promotion_policy => RealSteps.landing_policy(repo),
            None => Ok(RealSteps.landing_policy(repo).unwrap_or_default()),
        }
    }
    fn promote_from(
        &mut self,
        repo: &Path,
    ) -> Result<crate::landing_policy::PromoteFrom, PromotionRefused> {
        self.calls.push("promote_from".into());
        if self.read_promotion_policy {
            RealSteps.promote_from(repo)
        } else {
            Ok(self.promote)
        }
    }
    fn green_main_refusal(
        &mut self,
        _repo: &Path,
        sha: Option<&str>,
    ) -> Result<Option<String>, PromotionRefused> {
        self.calls.push(format!("green:{}", sha.unwrap_or("-")));
        Ok(if self.green.is_empty() {
            None
        } else {
            self.green.remove(0)
        })
    }
    fn no_new_failures(
        &mut self,
        _layout: &DevLayout,
        candidate: Option<&str>,
    ) -> crate::promotion_failures::Decision {
        self.calls.push(format!("nnf:{}", candidate.unwrap_or("-")));
        if self.nnf.is_empty() {
            nnf_decision(true, &[])
        } else {
            self.nnf.remove(0)
        }
    }
    fn probe(&mut self, _repo: &Path) -> Result<CheckoutState> {
        self.calls.push("probe".into());
        let s = if self.states.len() > 1 {
            self.states.remove(0)
        } else {
            self.states[0].clone()
        };
        Ok(s)
    }
    fn guard(&mut self, _repo: &Path, binary: &Path, _after_wave: bool) -> Result<()> {
        self.calls.push(format!("guard:{}", binary.display()));
        if self.fail_guard {
            bail!("refusing to replace the binary pinned by live wave w-1 (pid 42); retry with --after-wave");
        }
        Ok(())
    }
    fn path_aida(&mut self) -> Option<PathBuf> {
        self.path_aida.clone()
    }
    fn clean_full(&mut self, _l: &DevLayout) -> Result<()> {
        self.calls.push("clean_full".into());
        Ok(())
    }
    fn build(&mut self, l: &DevLayout) -> Result<()> {
        self.calls.push("build".into());
        if let Some(hook) = self.on_build.as_mut() {
            hook();
        }
        if self.fail_build {
            bail!("error[E0425]: cannot find value");
        }
        for n in LIVE_BINARIES {
            write(&l.built(n), &format!("{}-{n}", self.build_tag));
        }
        Ok(())
    }
    fn smoke_companions(&mut self, dir: &Path) -> Result<()> {
        self.smoked.push((dir.join("aida-tui"), String::new()));
        Ok(())
    }
    fn smoke(&mut self, _repo: &Path, aida: &Path) -> Result<()> {
        self.calls.push("smoke".into());
        self.smoked.push((
            aida.to_path_buf(),
            fs::read_to_string(aida).unwrap_or_default(),
        ));
        if let Some(hook) = self.on_smoke.as_mut() {
            hook();
        }
        if self.fail_smoke {
            bail!("`aida list --limit 1` exited non-zero");
        }
        Ok(())
    }
    fn version_sha(&mut self, _aida: &Path) -> Option<String> {
        self.calls.push("version_sha".into());
        self.staged_sha.clone()
    }
    fn restart_mcp(&mut self, _l: &DevLayout) -> Result<()> {
        self.calls.push("restart_mcp".into());
        Ok(())
    }
    fn restart_mail_wake(&mut self, out: &mut dyn Write) -> Result<()> {
        self.calls.push("restart_mail_wake".into());
        if self.fail_mail_wake {
            bail!("user manager unavailable");
        }
        writeln!(
            out,
            "Restarted mail-wake service: aida-mail-wake-test.service"
        )?;
        Ok(())
    }
    fn rerecord_retention(&mut self, _l: &DevLayout) -> RetentionRerecord {
        self.calls.push("rerecord_retention".into());
        self.rerecord.clone()
    }
    fn confirm(&mut self, _prompt: &str) -> bool {
        self.calls.push("confirm".into());
        self.confirm_answer
    }
}

fn run(
    f: &Fixture,
    opts: &DevBuildOptions,
    steps: &mut FakeSteps,
) -> (Result<BuildOutcome>, String) {
    let mut out = Vec::new();
    let r = run_dev_build(&f.layout, opts, steps, &mut out);
    (r, String::from_utf8(out).unwrap())
}

// --- promotion gate (pure) ---------------------------------------------------

#[test]
fn clean_main_at_origin_promotes_without_warnings() {
    assert_eq!(
        plan_promotion(&clean_main(), false, false),
        PromotionPlan::Promote { warnings: vec![] }
    );
}

#[test]
fn untracked_only_warns_but_promotes() {
    let s = CheckoutState {
        untracked: 3,
        ..clean_main()
    };
    match plan_promotion(&s, false, false) {
        PromotionPlan::Promote { warnings } => {
            assert_eq!(warnings.len(), 1);
            assert!(warnings[0].contains("3 untracked"), "{warnings:?}");
        }
        other => panic!("expected promote, got {other:?}"),
    }
}

fn refusal(s: &CheckoutState) -> Vec<String> {
    match plan_promotion(s, false, false) {
        PromotionPlan::Refuse { reasons } => reasons,
        other => panic!("expected refusal for {s:?}, got {other:?}"),
    }
}

#[test]
fn every_refusal_case_refuses_and_allow_dirty_overrides_it() {
    let cases = [
        (
            CheckoutState {
                tracked_changes: vec!["aida-cli-lib/src/lib.rs".into()],
                ..clean_main()
            },
            "uncommitted changes: aida-cli-lib/src/lib.rs",
        ),
        (
            CheckoutState {
                branch: Some("feature".into()),
                ..clean_main()
            },
            "on branch `feature`",
        ),
        (
            CheckoutState {
                branch: None,
                ..clean_main()
            },
            "detached",
        ),
        (
            CheckoutState {
                behind: 2,
                ..clean_main()
            },
            "2 commit(s) behind origin/main",
        ),
        (
            CheckoutState {
                ahead: 1,
                behind: 4,
                ..clean_main()
            },
            "diverged from origin/main (1 ahead, 4 behind)",
        ),
        (
            CheckoutState {
                ahead: 1,
                ..clean_main()
            },
            "ahead of origin/main",
        ),
        (
            CheckoutState {
                has_upstream: false,
                ..clean_main()
            },
            "no `origin/main`",
        ),
    ];
    for (state, needle) in cases {
        let reasons = refusal(&state);
        assert!(
            reasons.iter().any(|r| r.contains(needle)),
            "{needle:?} not in {reasons:?}"
        );
        match plan_promotion(&state, false, true) {
            PromotionPlan::Promote { warnings } => assert!(
                warnings
                    .iter()
                    .any(|w| w.contains("--allow-dirty") && w.contains(needle)),
                "{warnings:?}"
            ),
            other => panic!("--allow-dirty should promote {state:?}, got {other:?}"),
        }
    }
}

#[test]
fn worktree_never_promotes_even_with_allow_dirty() {
    let s = CheckoutState {
        is_linked_worktree: true,
        ..clean_main()
    };
    for allow in [false, true] {
        assert_eq!(
            plan_promotion(&s, false, allow),
            PromotionPlan::BuildOnly(BuildOnlyReason::Worktree)
        );
    }
    assert_eq!(
        plan_promotion(&clean_main(), true, true),
        PromotionPlan::BuildOnly(BuildOnlyReason::NoPromote)
    );
}

// --- probe against real temp git repos ----------------------------------------

fn git(dir: &Path, args: &[&str]) {
    let out = crate::test_git::git_command()
        .arg("-C")
        .arg(dir)
        .args(["-c", "user.name=t", "-c", "user.email=t@example.com"])
        .args([
            "-c",
            "commit.gpgsign=false",
            "-c",
            "core.hooksPath=/dev/null",
        ])
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env_remove("GIT_INDEX_FILE")
        .args(args)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

/// origin (bare) + a primary clone on main with one pushed commit.
fn git_fixture() -> (tempfile::TempDir, PathBuf, PathBuf) {
    let tmp = tempfile::tempdir().unwrap();
    let origin = tmp.path().join("origin.git");
    let clone = tmp.path().join("clone");
    fs::create_dir_all(&origin).unwrap();
    git(&origin, &["init", "--bare", "-q", "-b", "main"]);
    fs::create_dir_all(&clone).unwrap();
    git(&clone, &["init", "-q", "-b", "main"]);
    git(
        &clone,
        &["remote", "add", "origin", origin.to_str().unwrap()],
    );
    write(&clone.join("a.txt"), "one");
    git(&clone, &["add", "a.txt"]);
    git(&clone, &["commit", "-q", "-m", "one"]);
    git(&clone, &["push", "-q", "origin", "main"]);
    (tmp, origin, clone)
}

fn probe_plan(repo: &Path) -> PromotionPlan {
    plan_promotion(&probe_checkout(repo).unwrap(), false, false)
}

#[test]
fn probe_clean_and_untracked_only_promote() {
    let (_t, _o, clone) = git_fixture();
    assert_eq!(
        probe_plan(&clone),
        PromotionPlan::Promote { warnings: vec![] }
    );
    write(&clone.join("scratch.py"), "x");
    match probe_plan(&clone) {
        PromotionPlan::Promote { warnings } => assert!(warnings[0].contains("1 untracked")),
        other => panic!("{other:?}"),
    }
}

#[test]
fn probe_tracked_dirty_refuses() {
    let (_t, _o, clone) = git_fixture();
    write(&clone.join("a.txt"), "edited");
    assert!(
        matches!(probe_plan(&clone), PromotionPlan::Refuse { reasons } if reasons[0].contains("a.txt"))
    );
}

#[test]
fn probe_off_main_refuses() {
    let (_t, _o, clone) = git_fixture();
    git(&clone, &["checkout", "-q", "-b", "feature"]);
    assert!(
        matches!(probe_plan(&clone), PromotionPlan::Refuse { reasons } if reasons.iter().any(|r| r.contains("`feature`")))
    );
}

#[test]
fn probe_behind_and_diverged_refuse() {
    let (tmp, origin, clone) = git_fixture();
    // A second clone pushes a commit; fetching it leaves `clone` behind.
    let other = tmp.path().join("other");
    let out = crate::test_git::git_command()
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .args([
            "clone",
            "-q",
            origin.to_str().unwrap(),
            other.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert!(out.status.success());
    write(&other.join("b.txt"), "two");
    git(&other, &["add", "b.txt"]);
    git(&other, &["commit", "-q", "-m", "two"]);
    git(&other, &["push", "-q", "origin", "main"]);
    git(&clone, &["fetch", "-q", "origin"]);
    assert!(
        matches!(probe_plan(&clone), PromotionPlan::Refuse { reasons } if reasons.iter().any(|r| r.contains("1 commit(s) behind")))
    );
    // A local commit on top makes it diverged.
    write(&clone.join("c.txt"), "three");
    git(&clone, &["add", "c.txt"]);
    git(&clone, &["commit", "-q", "-m", "three"]);
    assert!(
        matches!(probe_plan(&clone), PromotionPlan::Refuse { reasons } if reasons.iter().any(|r| r.contains("diverged")))
    );
}

#[test]
fn probe_linked_worktree_is_build_only() {
    let (tmp, _o, clone) = git_fixture();
    let wt = tmp.path().join("wt");
    git(
        &clone,
        &[
            "worktree",
            "add",
            "-q",
            "-b",
            "wt-branch",
            wt.to_str().unwrap(),
        ],
    );
    let state = probe_checkout(&wt).unwrap();
    assert!(state.is_linked_worktree);
    assert!(!probe_checkout(&clone).unwrap().is_linked_worktree);
    assert_eq!(
        plan_promotion(&state, false, true),
        PromotionPlan::BuildOnly(BuildOnlyReason::Worktree)
    );
}

// STORY-2737 slice (a): `integration` is a landing branch. A clean
// integration checkout, even a linked worktree, promotes when it matches
// `origin/integration`; its refusals name `origin/integration`; any other
// worktree branch stays build-only.
// trace:STORY-2737 | ai:claude
fn clean_integration_worktree() -> CheckoutState {
    CheckoutState {
        is_linked_worktree: true,
        branch: Some("integration".into()),
        ..clean_main()
    }
}

#[test]
fn story_2737_clean_integration_worktree_promotes() {
    assert_eq!(
        plan_promotion(&clean_integration_worktree(), false, false),
        PromotionPlan::Promote { warnings: vec![] }
    );
    assert_eq!(
        plan_promotion(&clean_integration_worktree(), true, false),
        PromotionPlan::BuildOnly(BuildOnlyReason::NoPromote)
    );
}

#[test]
fn story_2737_integration_refusals_name_origin_integration() {
    let behind = CheckoutState {
        behind: 3,
        ..clean_integration_worktree()
    };
    let reasons = refusal(&behind);
    assert!(
        reasons
            .iter()
            .any(|r| r.contains("3 commit(s) behind origin/integration")),
        "{reasons:?}"
    );
    let missing = CheckoutState {
        has_upstream: false,
        ..clean_integration_worktree()
    };
    assert!(refusal(&missing)
        .iter()
        .any(|r| r.contains("no `origin/integration`")));
    let dirty = CheckoutState {
        tracked_changes: vec!["x.rs".into()],
        ..clean_integration_worktree()
    };
    assert!(matches!(
        plan_promotion(&dirty, false, true),
        PromotionPlan::Promote { warnings } if warnings.iter().any(|w| w.contains("--allow-dirty"))
    ));
}

#[test]
fn story_2737_probe_integration_worktree_compares_with_origin_integration() {
    let (tmp, _o, clone) = git_fixture();
    git(&clone, &["branch", "integration"]);
    git(&clone, &["push", "-q", "origin", "integration"]);
    let wt = tmp.path().join("integ");
    git(
        &clone,
        &["worktree", "add", "-q", wt.to_str().unwrap(), "integration"],
    );
    assert_eq!(probe_plan(&wt), PromotionPlan::Promote { warnings: vec![] });
    // An unpushed integration commit is ahead of origin/integration, while
    // origin/main is irrelevant to the integration checkout.
    write(&wt.join("i.txt"), "integ");
    git(&wt, &["add", "i.txt"]);
    git(&wt, &["commit", "-q", "-m", "integ"]);
    assert!(
        matches!(probe_plan(&wt), PromotionPlan::Refuse { reasons } if reasons.iter().any(|r| r.contains("ahead of origin/integration")))
    );
    git(&wt, &["push", "-q", "origin", "integration"]);
    git(&clone, &["fetch", "-q", "origin"]);
    assert_eq!(probe_plan(&wt), PromotionPlan::Promote { warnings: vec![] });
}

// --- pipeline -------------------------------------------------------------------

#[test]
fn failed_build_leaves_live_untouched_and_suggests_clean() {
    let f = fixture();
    put_live(&f.layout, "OLD");
    let mut steps = FakeSteps::new(clean_main());
    steps.fail_build = true;
    let (r, _) = run(&f, &DevBuildOptions::default(), &mut steps);
    let err = format!("{:#}", r.unwrap_err());
    assert!(
        err.contains("build failed") && err.contains("E0425"),
        "{err}"
    );
    assert!(err.contains("aida dev build --clean"), "{err}");
    assert!(!steps.called("smoke") && !steps.called("restart_mcp"));
    assert_eq!(read(&f.layout.live("aida")), "OLD-aida");
    assert!(!f.layout.prev_dir().exists());
}

#[test]
fn failed_smoke_test_leaves_live_untouched_and_suggests_clean() {
    let f = fixture();
    put_live(&f.layout, "OLD");
    let mut steps = FakeSteps::new(clean_main());
    steps.fail_smoke = true;
    let (r, _) = run(&f, &DevBuildOptions::default(), &mut steps);
    let err = format!("{:#}", r.unwrap_err());
    assert!(
        err.contains("smoke test") && err.contains("aida list --limit 1"),
        "{err}"
    );
    assert!(err.contains("aida dev build --clean"), "{err}");
    for n in LIVE_BINARIES {
        assert_eq!(read(&f.layout.live(n)), format!("OLD-{n}"));
    }
    assert!(!f.layout.prev_dir().exists());
}

#[test]
fn successful_build_promotes_keeps_prev_and_restarts_mcp() {
    let f = fixture();
    put_live(&f.layout, "OLD");
    let mut steps = FakeSteps::new(clean_main());
    let (r, out) = run(&f, &DevBuildOptions::default(), &mut steps);
    assert_eq!(r.unwrap(), BuildOutcome::Promoted);
    for n in LIVE_BINARIES {
        assert_eq!(read(&f.layout.live(n)), format!("NEW-{n}"));
        assert_eq!(read(&f.layout.prev(n)), format!("OLD-{n}"));
        // The build stays in target/ for incremental reuse.
        assert_eq!(read(&f.layout.built(n)), format!("NEW-{n}"));
    }
    assert!(steps.guarded(&f.layout.live("aida")) && steps.called("restart_mcp"));
    // trace:BUG-2424 | ai:codex
    assert!(steps.called("restart_mail_wake"));
    assert!(out.contains("Restarted mail-wake service:"));
    assert!(out.contains("Promoted"), "{out}");
    // No staging leftovers.
    let mut names: Vec<_> = fs::read_dir(&f.layout.live_dir)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();
    // `.lock` is the persistent live-dir lock file.
    assert_eq!(
        names,
        [
            ".inventory.json",
            ".lock",
            ".promoted",
            "aida",
            "aida-flow",
            "aida-porcelain",
            "aida-tui",
            "prev"
        ]
    );
}

/// STORY-2897: CI that turns red during the build stops the promotion at
/// the swap; the live binaries are untouched and staging is cleaned.
// trace:STORY-2897 | ai:claude
#[test]
fn story2897_ci_red_at_the_swap_leaves_live_untouched() {
    let f = fixture();
    put_live(&f.layout, "OLD");
    let mut steps = FakeSteps::new(clean_main());
    steps.green = vec![
        None,
        Some("CI on abc1234567 failed: Build (ubuntu-latest)".into()),
    ];
    let (r, _) = run(&f, &DevBuildOptions::default(), &mut steps);
    let err = format!("{:#}", r.unwrap_err());
    assert!(
        err.contains("not green") && err.contains("failed: Build"),
        "{err}"
    );
    let checks: Vec<&String> = steps
        .calls
        .iter()
        .filter(|c| c.starts_with("green:"))
        .collect();
    assert_eq!(
        checks.len(),
        2,
        "checked before the build and at the swap: {checks:?}"
    );
    for n in LIVE_BINARIES {
        assert_eq!(read(&f.layout.live(n)), format!("OLD-{n}"));
    }
    assert!(!f.layout.prev_dir().exists());
    let staged: Vec<_> = fs::read_dir(&f.layout.live_dir)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .filter(|n| n.contains("incoming"))
        .collect();
    assert!(staged.is_empty(), "staging cleaned: {staged:?}");
}

/// STORY-2897: `--allow-dirty` never promotes a dirty or mismatched build
/// under green-main. trace:STORY-2897 | ai:claude
#[test]
fn story2897_allow_dirty_does_not_override_green_main() {
    for staged in ["abc1234567+dirty", "fff0000000"] {
        let f = fixture();
        put_live(&f.layout, "OLD");
        let mut steps = FakeSteps::new(clean_main());
        steps.promote = crate::landing_policy::PromoteFrom::GreenMain;
        steps.staged_sha = Some(staged.into());
        let opts = DevBuildOptions {
            allow_dirty: true,
            ..DevBuildOptions::default()
        };
        let (r, _) = run(&f, &opts, &mut steps);
        let err = format!("{:#}", r.unwrap_err());
        assert!(err.contains("does not override"), "{staged}: {err}");
        for n in LIVE_BINARIES {
            assert_eq!(read(&f.layout.live(n)), format!("OLD-{n}"), "{staged}");
        }
    }
}

/// STORY-2897: green-main governs an integration promotion too, refusing
/// before any build.
// trace:STORY-2897 | ai:claude
#[test]
fn story2897_green_main_refuses_an_integration_promotion_up_front() {
    let f = fixture();
    put_live(&f.layout, "OLD");
    let mut state = clean_main();
    state.branch = Some("integration".into());
    let mut steps = FakeSteps::new(state);
    steps.green = vec![Some("there are no CI checks on abc1234567".into())];
    let (r, _) = run(&f, &DevBuildOptions::default(), &mut steps);
    let err = format!("{:#}", r.unwrap_err());
    assert!(err.contains("no CI checks"), "{err}");
    assert!(!steps.called("build"), "refused before building");
    for n in LIVE_BINARIES {
        assert_eq!(read(&f.layout.live(n)), format!("OLD-{n}"));
    }
}

// trace:TASK-HOME-2143.AC3 | ai:claude
#[test]
fn story2897_task_home_2143_review_gated_refuses_red_main() {
    if crate::test_env::run_path_isolated_test() {
        return;
    }
    let f = fixture();
    let repo = &f.layout.repo;
    git(repo, &["init", "-qb", "main"]);
    git(repo, &["commit", "--allow-empty", "-qm", "green"]);
    let green = git_out(repo, &["rev-parse", "HEAD"]).unwrap();
    let config = "[landing]\nmode = \"review-gated\"\n[forge]\nprovider = \"github\"\n";
    write(&repo.join(".aida/config.toml"), config);
    git(repo, &["add", "."]);
    git(repo, &["commit", "-qm", "red"]);
    git(repo, &["update-ref", "refs/remotes/origin/main", "HEAD"]);
    let gh = f._tmp.path().join("gh");
    let gh_script = r#"#!/bin/sh
sha=${4#*/commits/}; sha=${sha%%/*}
case "$4" in */check-runs\?*) echo '{"total_count":0,"check_runs":[]}'; exit;; esac
state=success; [ "$sha" != "$(git rev-parse HEAD)" ] || state=failure
printf '{"sha":"%s","total_count":1,"statuses":[{"context":"Build (ubuntu-latest)","state":"%s"}]}\n' "$sha" "$state"
"#;
    crate::test_exec::write_executable(&gh, gh_script);
    let _gh = crate::test_env::EnvVarGuard::set("AIDA_TEST_GH_BINARY", &gh);
    put_live(&f.layout, "OLD");
    let opts = &Default::default();
    let result = run_dev_build(&f.layout, opts, &mut RealSteps, &mut Vec::new());
    let err = result.unwrap_err().to_string();
    assert!(err.contains("failed: Build"), "{err}");
    assert!(err.contains(&format!("is {}", &green[..12])), "{err}");
    for n in LIVE_BINARIES {
        assert_eq!(read(&f.layout.live(n)), format!("OLD-{n}"));
    }
}

/// BUG-2411 ruling C: a promote whose fresh scan finds every mail writer on
/// the new build re-records the retention activation, after the MCP restart.
// trace:BUG-2411 | ai:claude
#[test]
fn bug_2411_promote_rerecords_retention_activation_when_the_scan_passes() {
    let f = fixture();
    put_live(&f.layout, "OLD");
    let mut steps = FakeSteps::new(clean_main());
    steps.rerecord = RetentionRerecord::Recorded;
    let (r, out) = run(&f, &DevBuildOptions::default(), &mut steps);
    assert_eq!(r.unwrap(), BuildOutcome::Promoted);
    let at = |step: &str| steps.calls.iter().position(|c| c == step).unwrap();
    assert!(
        at("restart_mcp") < at("restart_mail_wake")
            && at("restart_mail_wake") < at("rerecord_retention"),
        "{:?}",
        steps.calls
    );
    assert!(
        out.contains("activation re-recorded for the new build"),
        "{out}"
    );
    assert!(!out.contains(RETENTION_RECORD_COMMAND), "{out}");
}

/// BUG-2411 ruling C: when the scan finds a writer on another build, nothing
/// is re-recorded; the promote still succeeds and prints the operator command.
// trace:BUG-2411 | ai:claude
#[test]
fn bug_2411_promote_prints_the_operator_command_when_another_build_writes_mail() {
    let f = fixture();
    put_live(&f.layout, "OLD");
    let mut steps = FakeSteps::new(clean_main());
    steps.rerecord = RetentionRerecord::NotRecorded {
        why: "other mail writers are running: pid 42 /old/aida (it runs a different build than this one)".into(),
    };
    let (r, out) = run(&f, &DevBuildOptions::default(), &mut steps);
    assert_eq!(r.unwrap(), BuildOutcome::Promoted);
    assert!(out.contains("was not re-recorded"), "{out}");
    assert!(out.contains("pid 42"), "{out}");
    assert!(
        out.contains(&format!("`{RETENTION_RECORD_COMMAND}`")),
        "{out}"
    );
    assert!(!out.contains("activation re-recorded"), "{out}");
}

/// Building without promoting never touches the retention activation.
// trace:BUG-2411 | ai:claude
#[test]
fn bug_2411_build_only_never_rerecords_retention_activation() {
    let f = fixture();
    let mut steps = FakeSteps::new(clean_main());
    steps.rerecord = RetentionRerecord::Recorded;
    let opts = DevBuildOptions {
        no_promote: true,
        ..Default::default()
    };
    let (r, _out) = run(&f, &opts, &mut steps);
    assert!(matches!(r.unwrap(), BuildOutcome::BuiltOnly(_)));
    assert!(!steps.called("rerecord_retention"));
    assert!(!steps.called("restart_mail_wake"));
}

#[test]
fn first_promotion_has_no_prev() {
    let f = fixture();
    let mut steps = FakeSteps::new(clean_main());
    run(&f, &DevBuildOptions::default(), &mut steps).0.unwrap();
    assert_eq!(read(&f.layout.live("aida")), "NEW-aida");
    assert!(!f.layout.prev_dir().exists());
}

#[test]
fn refusal_builds_nothing_and_leaves_live_untouched() {
    let f = fixture();
    put_live(&f.layout, "OLD");
    let mut steps = FakeSteps::new(CheckoutState {
        tracked_changes: vec!["x.rs".into()],
        ..clean_main()
    });
    let (r, _) = run(&f, &DevBuildOptions::default(), &mut steps);
    let err = format!("{:#}", r.unwrap_err());
    assert!(
        err.contains("refusing to promote") && err.contains("--allow-dirty"),
        "{err}"
    );
    assert!(!steps.called("build"));
    assert_eq!(read(&f.layout.live("aida")), "OLD-aida");
}

#[test]
fn allow_dirty_promotes_with_warning() {
    let f = fixture();
    let mut steps = FakeSteps::new(CheckoutState {
        tracked_changes: vec!["x.rs".into()],
        ..clean_main()
    });
    let opts = DevBuildOptions {
        allow_dirty: true,
        ..Default::default()
    };
    let (r, out) = run(&f, &opts, &mut steps);
    assert_eq!(r.unwrap(), BuildOutcome::Promoted);
    assert!(out.contains("warning: --allow-dirty"), "{out}");
    assert_eq!(read(&f.layout.live("aida")), "NEW-aida");
}

#[test]
fn checkout_change_during_build_blocks_promotion() {
    let f = fixture();
    put_live(&f.layout, "OLD");
    let mut steps = FakeSteps::new(clean_main());
    steps.states.push(CheckoutState {
        tracked_changes: vec!["late.rs".into()],
        ..clean_main()
    });
    let (r, _) = run(&f, &DevBuildOptions::default(), &mut steps);
    let err = format!("{:#}", r.unwrap_err());
    assert!(
        err.contains("changed during the build") && err.contains("late.rs"),
        "{err}"
    );
    assert_eq!(read(&f.layout.live("aida")), "OLD-aida");
}

// A linked integration worktree that leaves `integration` while building plans
// `BuildOnly`, not `Refuse`, at the promote-time re-check; it must still not
// promote, even with --allow-dirty.
// trace:STORY-2737 | ai:claude
#[test]
fn story_2737_integration_worktree_leaving_branch_during_build_blocks_promotion() {
    for allow_dirty in [false, true] {
        let f = fixture();
        put_live(&f.layout, "OLD");
        let mut steps = FakeSteps::new(clean_integration_worktree());
        steps.states.push(CheckoutState {
            branch: Some("feature".into()),
            ..clean_integration_worktree()
        });
        let opts = DevBuildOptions {
            allow_dirty,
            ..Default::default()
        };
        let (r, _) = run(&f, &opts, &mut steps);
        let err = format!("{:#}", r.unwrap_err());
        assert!(
            err.contains("changed during the build") && err.contains("no longer on `integration`"),
            "{err}"
        );
        assert_eq!(read(&f.layout.live("aida")), "OLD-aida");
    }
}

#[test]
fn worktree_build_smoke_tests_but_never_promotes() {
    let f = fixture();
    put_live(&f.layout, "OLD");
    let mut steps = FakeSteps::new(CheckoutState {
        is_linked_worktree: true,
        branch: Some("story-x".into()),
        tracked_changes: vec!["wip.rs".into()],
        ..Default::default()
    });
    let (r, out) = run(&f, &DevBuildOptions::default(), &mut steps);
    assert_eq!(
        r.unwrap(),
        BuildOutcome::BuiltOnly(BuildOnlyReason::Worktree)
    );
    assert!(steps.called("smoke") && steps.guarded(&f.layout.built("aida")));
    assert!(!steps.guarded(&f.layout.live("aida")));
    // Build-only smoke-tests the build in place and never stages into or
    // locks the live dir.
    assert_eq!(steps.smoked[0].0, f.layout.built("aida"));
    assert!(!f.layout.live_dir.join(".incoming").exists());
    assert!(!f.layout.live_dir.join(".lock").exists());
    assert!(!steps.called("restart_mcp"));
    assert!(out.contains("aida dev activate"), "{out}");
    assert_eq!(read(&f.layout.live("aida")), "OLD-aida");
    assert!(!f.layout.prev_dir().exists());
}

#[test]
fn no_promote_builds_and_tests_only() {
    let f = fixture();
    put_live(&f.layout, "OLD");
    let mut steps = FakeSteps::new(clean_main());
    let opts = DevBuildOptions {
        no_promote: true,
        ..Default::default()
    };
    let (r, out) = run(&f, &opts, &mut steps);
    assert_eq!(
        r.unwrap(),
        BuildOutcome::BuiltOnly(BuildOnlyReason::NoPromote)
    );
    assert!(steps.called("smoke") && out.contains("--no-promote"));
    assert_eq!(read(&f.layout.live("aida")), "OLD-aida");
}

// --- --clean ------------------------------------------------------------------------

#[test]
fn clean_deletes_only_the_incremental_dir() {
    let f = fixture();
    let t = &f.layout.target_dir;
    write(&t.join("agent/incremental/aida_cli-1/s-abc/x.o"), "inc");
    write(&t.join("agent/deps/libserde.rlib"), "dep");
    write(&t.join("agent/build/x/out"), "build");
    write(&t.join("release/aida"), "rel");
    let mut steps = FakeSteps::new(CheckoutState {
        is_linked_worktree: true,
        ..clean_main()
    });
    // Clean ran before the build: the incremental dir is already gone when
    // the build starts.
    let inc = f.layout.incremental_dir();
    let seen_at_build = std::rc::Rc::new(std::cell::Cell::new(true));
    let seen = seen_at_build.clone();
    steps.on_build = Some(Box::new(move || seen.set(inc.exists())));
    let opts = DevBuildOptions {
        clean: Some(DevCleanMode::Incremental),
        ..Default::default()
    };
    let (r, out) = run(&f, &opts, &mut steps);
    r.unwrap();
    assert!(!t.join("agent/incremental").exists());
    assert!(t.join("agent/deps/libserde.rlib").exists());
    assert!(t.join("agent/build/x/out").exists());
    assert!(t.join("release/aida").exists());
    assert!(!steps.called("clean_full"));
    assert!(out.contains("deleted"), "{out}");
    assert!(steps.called("build"));
    assert!(
        !seen_at_build.get(),
        "incremental dir still existed when the build ran"
    );
}

#[test]
fn clean_full_runs_cargo_clean_then_the_normal_pipeline() {
    let f = fixture();
    let mut steps = FakeSteps::new(clean_main());
    let opts = DevBuildOptions {
        clean: Some(DevCleanMode::Full),
        ..Default::default()
    };
    assert_eq!(
        run(&f, &opts, &mut steps).0.unwrap(),
        BuildOutcome::Promoted
    );
    let pos = |s: &str| steps.calls.iter().position(|c| c == s).unwrap();
    assert!(pos("clean_full") < pos("build") && pos("build") < pos("smoke"));
}

// A real Cargo build exercises the CLI stamp helper and its
// cached output, rather than merely checking command arguments.
// trace:BUG-2499 | ai:codex
#[test]
fn dev_build_restamps_after_fast_forward_with_cached_git_watches() {
    let f = fixture();
    write(
        &f.layout.repo.join("Cargo.toml"),
        "[package]\nname = \"stamp-probe\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n\
         [workspace]\n[profile.agent]\ninherits = \"dev\"\n",
    );
    write(&f.layout.repo.join(".gitignore"), "/target/\n");
    write(
        &f.layout.repo.join("build_git_stamp.rs"),
        include_str!("../../build_git_stamp.rs"),
    );
    write(
        &f.layout.repo.join("build.rs"),
        "include!(\"build_git_stamp.rs\");\nfn main() { emit_git_stamps(); }\n",
    );
    write(
        &f.layout.repo.join("src/main.rs"),
        "fn main() { println!(\"{}\", env!(\"AIDA_BUILD_GIT_SHA\")); }\n",
    );
    git(&f.layout.repo, &["init", "-q", "-b", "main"]);
    git(&f.layout.repo, &["add", "."]);
    git(&f.layout.repo, &["commit", "-qm", "initial"]);
    let build = || {
        let output = dev_build_command(&f.layout)
            // Keep status assertions stable under CI's forced colour output.
            // trace:BUG-2499 | ai:codex
            .env("CARGO_TERM_COLOR", "never")
            .arg("--verbose")
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let actual = Command::new(f.layout.target_dir.join("agent/stamp-probe"))
            .output()
            .unwrap();
        assert!(actual.status.success());
        assert_eq!(
            String::from_utf8_lossy(&actual.stdout).trim(),
            git_out(&f.layout.repo, &["rev-parse", "--short", "HEAD"]).unwrap()
        );
        String::from_utf8_lossy(&output.stderr).into_owned()
    };
    build();
    assert!(build().contains("Fresh stamp-probe"));

    for clean in [false, true] {
        git(&f.layout.repo, &["checkout", "-qb", "advance"]);
        write(
            &f.layout.repo.join("note"),
            if clean { "two" } else { "one" },
        );
        git(&f.layout.repo, &["add", "note"]);
        git(&f.layout.repo, &["commit", "-qm", "advance"]);
        git(&f.layout.repo, &["checkout", "-q", "main"]);
        git(&f.layout.repo, &["merge", "--ff-only", "advance"]);
        git(&f.layout.repo, &["branch", "-D", "advance"]);
        // Make every Git watch older than Cargo's cached build-script output.
        // The revision input must invalidate it even if metadata mtimes miss
        // the move (for example with a restored/reused target cache).
        for path in ["HEAD", "index", "logs/HEAD", "refs/heads/main"] {
            let status = Command::new("touch")
                .args(["-d", "@1"])
                .arg(f.layout.repo.join(".git").join(path))
                .status()
                .unwrap();
            assert!(status.success());
        }
        if clean {
            clean_incremental(&f.layout).unwrap();
        }
        assert!(build().contains("Compiling stamp-probe"));
        assert!(build().contains("Fresh stamp-probe"));
    }
}

#[test]
fn full_clean_command_is_scoped_to_the_agent_profile_and_target_dir() {
    let f = fixture();
    let cmd = full_clean_command(&f.layout);
    let args: Vec<String> = cmd
        .get_args()
        .map(|a| a.to_string_lossy().into_owned())
        .collect();
    assert_eq!(cmd.get_program(), "cargo");
    assert_eq!(&args[..3], ["clean", "--profile", "agent"]);
    assert!(args.contains(&f.layout.target_dir.to_string_lossy().into_owned()));
}

/// Real `cargo clean --profile agent` against a throwaway crate with a temp
/// target dir: removes target/agent and nothing else. No compilation happens.
#[test]
fn full_clean_removes_exactly_the_agent_profile_dir() {
    if Command::new("cargo").arg("--version").output().is_err() {
        return;
    }
    let f = fixture();
    write(
        &f.layout.repo.join("Cargo.toml"),
        "[package]\nname = \"scratch\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n\
         [workspace]\n\n[profile.agent]\ninherits = \"release\"\n",
    );
    write(&f.layout.repo.join("src/lib.rs"), "");
    let t = &f.layout.target_dir;
    // Newer cargo refuses to clean a target dir without cargo's own tag file.
    write(
        &t.join("CACHEDIR.TAG"),
        "Signature: 8a477f597d28d172789f06886806bc55\n",
    );
    write(&t.join("agent/incremental/x"), "inc");
    write(&t.join("agent/deps/y"), "dep");
    write(&t.join("release/aida"), "rel");
    write(&t.join("debug/aida"), "dbg");
    let out = full_clean_command(&f.layout)
        .env_remove("CARGO_TARGET_DIR")
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(!t.join("agent").exists());
    assert!(t.join("release/aida").exists() && t.join("debug/aida").exists());
}

// --- rollback -----------------------------------------------------------------------

// trace:STORY-3962 | ai:codex
#[test]
fn story_3962_rollback_legacy_pair_and_roll_forward() {
    let f = fixture();
    let l = &f.layout;
    put_live(l, "LIVE");
    write(&l.prev("aida"), "OLD-aida");
    write(&l.prev("aida-server"), "OLD-server");
    rollback(l).unwrap();
    assert_eq!(read(&l.live("aida")), "OLD-aida");
    assert_eq!(read(&l.live("aida-server")), "OLD-server");
    rollback(l).unwrap();
    assert_eq!(read(&l.live("aida")), "LIVE-aida");
}

// trace:STORY-3962 | ai:codex
#[test]
fn story_3962_promote_and_rollback_ignore_retired_server() {
    let f = fixture();
    let l = &f.layout;
    pairs_a_b(&f, false, false);
    for dir in [&l.live_dir, &l.prev_dir()] {
        fs::remove_file(dir.join("aida-tui")).unwrap();
        write(&dir.join("aida-server"), "old");
        write(
            &dir.join(INVENTORY),
            r#"["aida","aida-server","aida-porcelain"]"#,
        );
    }
    let mut steps = FakeSteps::new(clean_main());
    rollback(l).unwrap();
    assert_eq!(read(&l.live("aida")), "B-aida");
    assert_eq!(read(&l.prev("aida")), "A-aida");
    write(&l.link("aida-server"), "old link");
    run(&f, &DevBuildOptions::default(), &mut steps).0.unwrap();
    assert_eq!(steps.smoked[1].0, l.live_dir.join(".incoming/aida-tui"));
    install_links(l, false, &mut steps, &mut Vec::new()).unwrap();
    let tui = "aida-tui";
    assert_eq!(fs::read_link(l.link(tui)).unwrap(), l.live(tui));
    assert_eq!(read(&l.link("aida-server")), "old link");
    assert!(!l.prev("aida-server").exists());
    assert_eq!(read(&l.live("aida-server")), "old");
    assert_eq!(
        fs::read_link(l.live("aida-flow")).unwrap(),
        PathBuf::from("aida-porcelain")
    );
    for name in LIVE_BINARIES {
        assert_eq!(read(&l.live(name)), format!("NEW-{name}"));
    }
    rollback(l).unwrap();
    assert_eq!(read(&l.live("aida")), "B-aida");
    assert_eq!(read(&l.live("aida-porcelain")), "B-aida-porcelain");
    assert!(!l.live("aida-tui").exists());
    assert!(l.live("aida-flow").symlink_metadata().is_err());
    assert!(!l.prev("aida-server").exists());
}

/// Every entry under `dir`: file bytes, link targets, folders.
fn tree(dir: &Path) -> Vec<(PathBuf, Vec<u8>)> {
    let mut out = Vec::new();
    let mut todo = vec![dir.to_path_buf()];
    while let Some(d) = todo.pop() {
        for e in fs::read_dir(&d).unwrap() {
            let p = e.unwrap().path();
            let m = p.symlink_metadata().unwrap();
            let body = if m.file_type().is_symlink() {
                fs::read_link(&p)
                    .unwrap()
                    .into_os_string()
                    .into_encoded_bytes()
            } else if m.is_dir() {
                todo.push(p.clone());
                b"dir".to_vec()
            } else {
                fs::read(&p).unwrap()
            };
            out.push((p.strip_prefix(dir).unwrap().to_path_buf(), body));
        }
    }
    out.sort();
    out
}

// A promotion replaces an `aida-tui` that no live generation lists only when
// it is our own program; otherwise live/ stays byte for byte.
// trace:STORY-3962 | ai:claude
#[test]
fn story_3962_promotion_replaces_only_its_own_unlisted_tui() {
    for case in ["script", "dangling", "alone", "own-elf"] {
        let f = fixture();
        let l = &f.layout;
        for n in LIVE_BINARIES {
            write(&l.built(n), &format!("NEW-{n}"));
        }
        if case != "alone" {
            put_live(l, "OLD");
            write(&l.prev("aida"), "PREV-aida");
            write(&l.live_dir.join(INVENTORY), r#"["aida","aida-porcelain"]"#);
            write_meta(&l.live_dir, &meta("aaaaaaaaaa", false));
        }
        let tui = l.live("aida-tui");
        let _ = fs::remove_file(&tui);
        fs::create_dir_all(&l.live_dir).unwrap();
        match case {
            "dangling" => std::os::unix::fs::symlink("missing", &tui).unwrap(),
            "own-elf" => fs::write(&tui, b"\x7fELF\0old aida-tui\0").unwrap(),
            _ => write(&tui, "#!/bin/sh\necho foreign\n"),
        }
        stage_incoming(l).unwrap();
        let before = tree(&l.live_dir);
        let result = commit_staged(l, &meta("bbbbbbbbbb", false));
        if case == "own-elf" {
            result.unwrap();
            for n in LIVE_BINARIES {
                assert_eq!(read(&l.live(n)), format!("NEW-{n}"));
            }
            continue;
        }
        assert_eq!(
            result.unwrap_err().to_string(),
            format!("refusing to replace unrelated {}", tui.display()),
            "{case}"
        );
        assert_eq!(tree(&l.live_dir), before, "{case}");
    }
}

#[test]
fn rollback_swaps_prev_back_and_again_rolls_forward() {
    let f = fixture();
    put_live(&f.layout, "OLD");
    let mut steps = FakeSteps::new(clean_main());
    run(&f, &DevBuildOptions::default(), &mut steps).0.unwrap();
    assert!(rollback(&f.layout).unwrap().is_empty());
    for n in LIVE_BINARIES {
        assert_eq!(read(&f.layout.live(n)), format!("OLD-{n}"));
        assert_eq!(read(&f.layout.prev(n)), format!("NEW-{n}"));
    }
    rollback(&f.layout).unwrap();
    assert_eq!(read(&f.layout.live("aida")), "NEW-aida");
    assert!(!f.layout.live_dir.join(".rollback").exists());
}

#[test]
fn rollback_without_prev_errors_and_changes_nothing() {
    let f = fixture();
    put_live(&f.layout, "OLD");
    let err = format!("{:#}", rollback(&f.layout).unwrap_err());
    assert!(err.contains("no previous build"), "{err}");
    assert_eq!(read(&f.layout.live("aida")), "OLD-aida");
    assert!(!f.layout.prev_dir().exists());
    // Half a prev pair is also refused before anything moves.
    write(&f.layout.prev("aida"), "PREV-aida");
    assert!(rollback(&f.layout).is_err());
    assert_eq!(read(&f.layout.live("aida")), "OLD-aida");
    assert_eq!(read(&f.layout.prev("aida")), "PREV-aida");
}

// --- --install-links ----------------------------------------------------------------

#[test]
fn install_links_creates_missing_links() {
    let f = fixture();
    put_live(&f.layout, "LIVE");
    let mut steps = FakeSteps::new(clean_main());
    let mut out = Vec::new();
    install_links(&f.layout, false, &mut steps, &mut out).unwrap();
    for n in LIVE_BINARIES {
        assert_eq!(fs::read_link(f.layout.link(n)).unwrap(), f.layout.live(n));
    }
    assert_eq!(
        fs::read_link(f.layout.link("aida-flow")).unwrap(),
        PathBuf::from("aida-porcelain")
    );
    // Idempotent.
    assert!(!steps.called("confirm"));
    install_links(&f.layout, false, &mut steps, &mut Vec::new()).unwrap();
    assert!(!steps.called("confirm"));
}

#[test]
fn install_links_shows_and_confirms_before_replacing() {
    let f = fixture();
    put_live(&f.layout, "LIVE");
    fs::create_dir_all(&f.layout.link_dir).unwrap();
    std::os::unix::fs::symlink("/old/target/agent/aida", f.layout.link("aida")).unwrap();
    write(&f.layout.link("aida-porcelain"), "REAL-FILE");

    // Declined: nothing changes.
    let mut steps = FakeSteps::new(clean_main());
    let mut out = Vec::new();
    let err = install_links(&f.layout, false, &mut steps, &mut out).unwrap_err();
    let shown = String::from_utf8(out).unwrap();
    assert!(steps.called("confirm"));
    assert!(
        shown.contains("/old/target/agent/aida") && shown.contains("regular file"),
        "{shown}"
    );
    assert!(format!("{err:#}").contains("--yes"));
    assert_eq!(
        fs::read_link(f.layout.link("aida")).unwrap(),
        PathBuf::from("/old/target/agent/aida")
    );
    assert_eq!(read(&f.layout.link("aida-porcelain")), "REAL-FILE");

    // Confirmed: replaced, and the real file is kept as a backup.
    steps.confirm_answer = true;
    install_links(&f.layout, false, &mut steps, &mut Vec::new()).unwrap();
    for n in LIVE_BINARIES {
        assert_eq!(fs::read_link(f.layout.link(n)).unwrap(), f.layout.live(n));
    }
    assert_eq!(
        read(&f.layout.link_dir.join("aida-porcelain.pre-live")),
        "REAL-FILE"
    );
}

#[test]
fn install_links_yes_skips_the_prompt_and_directories_are_never_replaced() {
    let f = fixture();
    put_live(&f.layout, "LIVE");
    fs::create_dir_all(&f.layout.link_dir).unwrap();
    std::os::unix::fs::symlink("/stale", f.layout.link("aida")).unwrap();
    let mut steps = FakeSteps::new(clean_main());
    install_links(&f.layout, true, &mut steps, &mut Vec::new()).unwrap();
    assert!(!steps.called("confirm"));
    assert_eq!(
        fs::read_link(f.layout.link("aida")).unwrap(),
        f.layout.live("aida")
    );

    fs::remove_file(f.layout.link("aida-porcelain")).unwrap();
    fs::create_dir_all(f.layout.link("aida-porcelain")).unwrap();
    let err = install_links(&f.layout, true, &mut steps, &mut Vec::new()).unwrap_err();
    assert!(format!("{err:#}").contains("directory"));
}

#[test]
fn install_links_requires_a_live_build() {
    let f = fixture();
    let mut steps = FakeSteps::new(clean_main());
    let err = install_links(&f.layout, true, &mut steps, &mut Vec::new()).unwrap_err();
    assert!(format!("{err:#}").contains("nothing to link"));
    assert!(!f.layout.link_dir.exists());
}

#[test]
fn build_with_install_links_promotes_then_links() {
    let f = fixture();
    let mut steps = FakeSteps::new(clean_main());
    let opts = DevBuildOptions {
        install_links: true,
        ..Default::default()
    };
    run(&f, &opts, &mut steps).0.unwrap();
    assert_eq!(
        fs::read_link(f.layout.link("aida")).unwrap(),
        f.layout.live("aida")
    );
}

// --- status helpers -----------------------------------------------------------------

#[test]
fn banner_sha_token_keeps_dirty_suffix() {
    assert_eq!(
        banner_sha_token("aida 0.15.0 (built 2026-10-10 23:42:03 -07:00, sha 9116ba7f23+dirty)")
            .as_deref(),
        Some("9116ba7f23+dirty")
    );
    assert_eq!(
        banner_sha_token("aida 0.15.0 (built x, sha 36c906f453)").as_deref(),
        Some("36c906f453")
    );
    assert_eq!(banner_sha_token("aida-porcelain 0.15.0"), None);
}

#[test]
fn live_status_notes_flag_differences_and_dirty_builds() {
    assert!(live_status_notes(None, None, None, Some("abc"))[0].contains("no live binary"));
    assert!(live_status_notes(Some("abc"), None, Some("def"), Some("abc")).is_empty());
    let n = live_status_notes(Some("abc+dirty"), None, None, Some("123"));
    assert!(
        n.iter().any(|s| s.contains("dirty checkout (abc+dirty)")),
        "{n:?}"
    );
    assert!(
        n.iter()
            .any(|s| s.contains("latest build (123) is not the live one")),
        "{n:?}"
    );
}

// --- CLI surface --------------------------------------------------------------------

#[test]
fn cli_parses_build_flags_and_rebuild_is_gone() {
    let parse = |args: &[&str]| crate::TEST_CLI.try_parse_from(args);
    let clean_of = |args: &[&str]| match parse(args)
        .unwrap()
        .command
        .registered::<crate::dev_cmd::DevArgs>()
        .inner
    {
        crate::cli::DevCommand::Build { clean, .. } => clean,
        other => panic!("unexpected parse: {other:?}"),
    };
    assert_eq!(clean_of(&["aida", "dev", "build"]), None);
    assert_eq!(
        clean_of(&["aida", "dev", "build", "--clean"]),
        Some(DevCleanMode::Incremental)
    );
    assert_eq!(
        clean_of(&["aida", "dev", "build", "--clean=full"]),
        Some(DevCleanMode::Full)
    );
    assert!(parse(&["aida", "dev", "rollback"]).is_ok());
    assert!(
        parse(&["aida", "dev", "build", "--yes"]).is_err(),
        "--yes needs --install-links"
    );
    assert!(parse(&["aida", "dev", "rebuild"]).is_err());
    assert!(!crate::dev_cmd::SHELL_HELPERS.contains("dev rebuild"));
}

// --- review round 1: live binary in target/, staged smoke, lock, recovery ---------

/// Make `<link_dir>/aida` a symlink to `<target>/agent/aida`, the pre-live
/// layout where the PATH binary is the build output itself.
fn link_into_target(layout: &DevLayout) {
    write(&layout.built("aida"), "CURRENT-aida");
    fs::create_dir_all(&layout.link_dir).unwrap();
    std::os::unix::fs::symlink(layout.built("aida"), layout.link("aida")).unwrap();
}

#[test]
fn clean_full_refuses_while_the_path_binary_lives_in_target() {
    let f = fixture();
    link_into_target(&f.layout);
    let mut steps = FakeSteps::new(clean_main());
    let opts = DevBuildOptions {
        clean: Some(DevCleanMode::Full),
        ..Default::default()
    };
    let (r, _) = run(&f, &opts, &mut steps);
    let err = format!("{:#}", r.unwrap_err());
    assert!(
        err.contains("refusing --clean=full") && err.contains("--install-links"),
        "{err}"
    );
    assert!(!steps.called("clean_full") && !steps.called("build"));
    assert_eq!(read(&f.layout.built("aida")), "CURRENT-aida");
}

#[test]
fn clean_full_refuses_when_path_aida_resolves_into_target() {
    let f = fixture();
    write(&f.layout.built("aida"), "CURRENT-aida");
    let mut steps = FakeSteps::new(clean_main());
    steps.path_aida = Some(f.layout.built("aida"));
    let opts = DevBuildOptions {
        clean: Some(DevCleanMode::Full),
        ..Default::default()
    };
    assert!(run(&f, &opts, &mut steps).0.is_err());
    assert!(!steps.called("clean_full"));
}

#[test]
fn plain_build_warns_while_the_path_binary_lives_in_target() {
    let f = fixture();
    link_into_target(&f.layout);
    let mut steps = FakeSteps::new(clean_main());
    let (r, out) = run(&f, &DevBuildOptions::default(), &mut steps);
    r.unwrap();
    assert!(
        out.contains("warning: the binary on your PATH lives in this build's target dir")
            && out.contains("--install-links"),
        "{out}"
    );
    // Incremental --clean never touches binaries, so it is allowed (with the warning).
    let mut steps = FakeSteps::new(clean_main());
    let opts = DevBuildOptions {
        clean: Some(DevCleanMode::Incremental),
        ..Default::default()
    };
    run(&f, &opts, &mut steps).0.unwrap();
}

#[test]
fn links_into_the_live_dir_do_not_warn() {
    let f = fixture();
    put_live(&f.layout, "OLD");
    fs::create_dir_all(&f.layout.link_dir).unwrap();
    std::os::unix::fs::symlink(f.layout.live("aida"), f.layout.link("aida")).unwrap();
    let mut steps = FakeSteps::new(clean_main());
    let (r, out) = run(&f, &DevBuildOptions::default(), &mut steps);
    r.unwrap();
    assert!(!out.contains("warning: the binary on your PATH"), "{out}");
}

#[test]
fn promote_smoke_tests_the_staged_copy_and_promotes_exactly_that() {
    let f = fixture();
    put_live(&f.layout, "OLD");
    let mut steps = FakeSteps::new(clean_main());
    // A concurrent build rewrites target/ while the smoke test runs.
    let layout = f.layout.clone();
    steps.on_smoke = Some(Box::new(move || {
        for n in LIVE_BINARIES {
            write(&layout.built(n), &format!("RACE-{n}"));
        }
    }));
    run(&f, &DevBuildOptions::default(), &mut steps).0.unwrap();
    let (path, body) = &steps.smoked[0];
    assert_eq!(path, &f.layout.live_dir.join(".incoming").join("aida"));
    assert_eq!(body, "NEW-aida");
    for n in LIVE_BINARIES {
        assert_eq!(read(&f.layout.live(n)), format!("NEW-{n}"));
    }
}

#[test]
fn staged_smoke_failure_leaves_no_staging_behind() {
    let f = fixture();
    put_live(&f.layout, "OLD");
    let mut steps = FakeSteps::new(clean_main());
    steps.fail_smoke = true;
    assert!(run(&f, &DevBuildOptions::default(), &mut steps).0.is_err());
    assert!(!f.layout.live_dir.join(".incoming").exists());
    assert_eq!(read(&f.layout.live("aida")), "OLD-aida");
}

#[test]
fn a_held_live_lock_blocks_promote_and_rollback() {
    let f = fixture();
    put_live(&f.layout, "OLD");
    write(&f.layout.prev("aida"), "PREV-aida");
    write(&f.layout.prev("aida-server"), "PREV-aida-server");
    let held = lock_live_dir(&f.layout).unwrap();

    let mut steps = FakeSteps::new(clean_main());
    let err = format!(
        "{:#}",
        run(&f, &DevBuildOptions::default(), &mut steps)
            .0
            .unwrap_err()
    );
    assert!(err.contains("another `aida dev build`"), "{err}");
    assert!(
        !steps.called("smoke"),
        "smoke must not run without the lock"
    );
    let err = format!("{:#}", rollback(&f.layout).unwrap_err());
    assert!(err.contains("another `aida dev build`"), "{err}");
    assert_eq!(read(&f.layout.live("aida")), "OLD-aida");
    assert_eq!(read(&f.layout.prev("aida")), "PREV-aida");

    drop(held);
    rollback(&f.layout).unwrap();
    assert_eq!(read(&f.layout.live("aida")), "PREV-aida");
}

#[test]
fn recovery_restores_prev_after_a_promote_crashed_mid_rotation() {
    let f = fixture();
    put_live(&f.layout, "LIVE");
    // Crash after `prev -> .prev-old`, before `.prev-new -> prev`.
    for n in LIVE_BINARIES {
        write(
            &f.layout.live_dir.join(".prev-old").join(n),
            &format!("PREV-{n}"),
        );
        write(
            &f.layout.live_dir.join(".prev-new").join(n),
            &format!("LIVE-{n}"),
        );
        write(&f.layout.live_dir.join(".incoming").join(n), "STAGED");
    }
    let notes = rollback(&f.layout).unwrap();
    assert!(
        notes.iter().any(|n| n.contains("interrupted promote")),
        "{notes:?}"
    );
    for n in LIVE_BINARIES {
        assert_eq!(read(&f.layout.live(n)), format!("PREV-{n}"));
        assert_eq!(read(&f.layout.prev(n)), format!("LIVE-{n}"));
    }
    for d in [".prev-old", ".prev-new", ".incoming", ".rollback"] {
        assert!(!f.layout.live_dir.join(d).exists(), "{d} left behind");
    }
}

#[test]
fn recovery_finishes_a_rollback_interrupted_mid_swap() {
    let f = fixture();
    // Rollback parked LIVE in .rollback, moved prev/aida live, then died
    // before moving the parked aida into prev/.
    write(&f.layout.live("aida"), "PREV-aida");
    write(&f.layout.live("aida-porcelain"), "LIVE-aida-porcelain");
    write(&f.layout.prev("aida-porcelain"), "PREV-aida-porcelain");
    let swap = f.layout.live_dir.join(".rollback");
    write(&swap.join("aida"), "LIVE-aida");
    write(&swap.join("aida-porcelain"), "LIVE-aida-porcelain");
    let _lock = lock_live_dir(&f.layout).unwrap();
    let notes = recover_live_dir(&f.layout).unwrap();
    assert_eq!(notes.len(), 1, "{notes:?}");
    assert_eq!(read(&f.layout.prev("aida")), "LIVE-aida");
    assert_eq!(
        read(&f.layout.prev("aida-porcelain")),
        "PREV-aida-porcelain"
    );
    assert!(!swap.exists());
}

#[test]
fn rollback_respects_the_live_wave_guard_unless_forced() {
    let f = fixture();
    put_live(&f.layout, "LIVE");
    write(&f.layout.prev("aida"), "PREV-aida");
    write(&f.layout.prev("aida-server"), "PREV-aida-server");
    let mut steps = FakeSteps::new(clean_main());
    steps.fail_guard = true;
    let mut out = Vec::new();
    let err = format!(
        "{:#}",
        run_dev_rollback(&f.layout, false, false, &mut steps, &mut out).unwrap_err()
    );
    assert!(
        err.contains("live wave") && err.contains("--force"),
        "{err}"
    );
    assert!(steps.guarded(&f.layout.live("aida")));
    assert_eq!(read(&f.layout.live("aida")), "LIVE-aida");

    let mut steps = FakeSteps::new(clean_main());
    steps.fail_guard = true;
    run_dev_rollback(&f.layout, false, true, &mut steps, &mut Vec::new()).unwrap();
    assert!(!steps.calls.iter().any(|c| c.starts_with("guard:")));
    assert!(steps.called("restart_mcp"));
    assert!(steps.called("restart_mail_wake"));
    assert_eq!(read(&f.layout.live("aida")), "PREV-aida");
}

#[test]
fn an_existing_pre_live_backup_is_never_overwritten() {
    let f = fixture();
    put_live(&f.layout, "LIVE");
    write(&f.layout.link_dir.join("aida.pre-live"), "FIRST-BACKUP");
    write(&f.layout.link("aida"), "SECOND-REAL-FILE");
    let mut steps = FakeSteps::new(clean_main());
    install_links(&f.layout, true, &mut steps, &mut Vec::new()).unwrap();
    assert_eq!(
        read(&f.layout.link_dir.join("aida.pre-live")),
        "FIRST-BACKUP"
    );
    let second: Vec<_> = fs::read_dir(&f.layout.link_dir)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .filter(|n| n.starts_with("aida.pre-live."))
        .collect();
    assert_eq!(second.len(), 1, "{second:?}");
    assert_eq!(
        read(&f.layout.link_dir.join(&second[0])),
        "SECOND-REAL-FILE"
    );
}

#[test]
fn refusal_says_the_gate_does_not_fetch() {
    let msg = refusal_message(&["HEAD is 1 commit(s) behind origin/main".into()]);
    assert!(
        msg.contains("does not fetch") && msg.contains("git fetch"),
        "{msg}"
    );
}

#[test]
fn cli_parses_rollback_flags() {
    let parse = |args: &[&str]| crate::TEST_CLI.try_parse_from(args);
    match parse(&["aida", "dev", "rollback", "--force"])
        .unwrap()
        .command
        .registered::<crate::dev_cmd::DevArgs>()
        .inner
    {
        crate::cli::DevCommand::Rollback { force, after_wave } => {
            assert!(force && !after_wave)
        }
        other => panic!("unexpected parse: {other:?}"),
    }
    assert!(parse(&["aida", "dev", "rollback", "--after-wave"]).is_ok());
    assert!(parse(&["aida", "dev", "rollback", "--force", "--after-wave"]).is_err());
}

// --- promotion metadata (review fixes) ---------------------------------------------

fn status_notes(f: &Fixture, live_banner: &str) -> Vec<String> {
    let meta = read_promotion_meta(&f.layout.live_dir);
    live_status_notes(Some(live_banner), meta.as_ref(), None, None)
}

#[test]
fn clean_promote_with_untracked_files_shows_no_dirty_warning() {
    let f = fixture();
    let mut steps = FakeSteps::new(CheckoutState {
        untracked: 4,
        ..clean_main()
    });
    run(&f, &DevBuildOptions::default(), &mut steps).0.unwrap();
    let meta = read_promotion_meta(&f.layout.live_dir).expect("live/.promoted written");
    assert_eq!(meta.sha, HEAD);
    assert!(!meta.allow_dirty);
    // Untracked files leave the stamp clean. The promotion record also wins
    // when a binary carries a dirty stamp from build time.
    // trace:TASK-3898 | ai:codex
    for banner in ["abc1234567", "abc1234567+dirty"] {
        let notes = status_notes(&f, banner);
        assert!(notes.iter().all(|n| !n.contains("dirty")), "{notes:?}");
    }
}

#[test]
fn allow_dirty_promote_records_it_and_status_warns() {
    let f = fixture();
    let mut steps = FakeSteps::new(CheckoutState {
        tracked_changes: vec!["x.rs".into()],
        ..clean_main()
    });
    let opts = DevBuildOptions {
        allow_dirty: true,
        ..Default::default()
    };
    run(&f, &opts, &mut steps).0.unwrap();
    assert!(read_promotion_meta(&f.layout.live_dir).unwrap().allow_dirty);
    let notes = status_notes(&f, "abc1234567+dirty");
    assert!(
        notes
            .iter()
            .any(|n| n.contains("--allow-dirty") && n.contains(HEAD)),
        "{notes:?}"
    );
    // --allow-dirty skips the staged-sha check.
    assert!(!steps.called("version_sha"));
}

#[test]
fn status_falls_back_to_the_banner_without_a_record() {
    let f = fixture();
    let notes = status_notes(&f, "abc1234567+dirty");
    assert!(
        notes.iter().any(|n| n.contains("dirty checkout")),
        "{notes:?}"
    );
}

#[test]
fn rollback_swaps_the_promotion_records() {
    let f = fixture();
    let opts = DevBuildOptions {
        allow_dirty: true,
        ..Default::default()
    };
    let mut steps = FakeSteps::new(CheckoutState {
        tracked_changes: vec!["x.rs".into()],
        ..clean_main()
    });
    run(&f, &opts, &mut steps).0.unwrap();
    let mut steps = FakeSteps::new(clean_main());
    run(&f, &DevBuildOptions::default(), &mut steps).0.unwrap();
    let prev_dir = f.layout.prev_dir();
    assert!(!read_promotion_meta(&f.layout.live_dir).unwrap().allow_dirty);
    assert!(read_promotion_meta(&prev_dir).unwrap().allow_dirty);

    rollback(&f.layout).unwrap();
    assert!(read_promotion_meta(&f.layout.live_dir).unwrap().allow_dirty);
    assert!(!read_promotion_meta(&prev_dir).unwrap().allow_dirty);
    rollback(&f.layout).unwrap();
    assert!(!read_promotion_meta(&f.layout.live_dir).unwrap().allow_dirty);
    assert!(read_promotion_meta(&prev_dir).unwrap().allow_dirty);
}

#[test]
fn rollback_to_a_pair_without_a_record_moves_the_live_record_to_prev() {
    let f = fixture();
    put_live(&f.layout, "OLD");
    let mut steps = FakeSteps::new(clean_main());
    run(&f, &DevBuildOptions::default(), &mut steps).0.unwrap();
    assert!(read_promotion_meta(&f.layout.prev_dir()).is_none());
    rollback(&f.layout).unwrap();
    assert!(read_promotion_meta(&f.layout.live_dir).is_none());
    assert_eq!(read_promotion_meta(&f.layout.prev_dir()).unwrap().sha, HEAD);
}

#[test]
fn staged_build_not_matching_head_is_not_promoted() {
    let f = fixture();
    put_live(&f.layout, "OLD");
    let mut steps = FakeSteps::new(clean_main());
    steps.staged_sha = Some("fff0000000".into());
    let (r, _) = run(&f, &DevBuildOptions::default(), &mut steps);
    let err = format!("{:#}", r.unwrap_err());
    assert!(
        err.contains("does not match HEAD") && err.contains("fff0000000") && err.contains(HEAD),
        "{err}"
    );
    assert_eq!(read(&f.layout.live("aida")), "OLD-aida");
    assert!(!f.layout.prev_dir().exists());
    assert!(!f.layout.live_dir.join(".incoming").exists());

    // An unreadable banner is refused too.
    steps.staged_sha = None;
    let err = format!(
        "{:#}",
        run(&f, &DevBuildOptions::default(), &mut steps)
            .0
            .unwrap_err()
    );
    assert!(err.contains("could not read a sha"), "{err}");
    assert_eq!(read(&f.layout.live("aida")), "OLD-aida");
}

#[test]
fn check_staged_sha_accepts_a_head_prefix_only() {
    assert!(check_staged_sha(Some("abc1234567"), HEAD).is_ok());
    assert!(check_staged_sha(Some("abc1234567+dirty"), HEAD).is_ok());
    assert!(check_staged_sha(Some("abc1234568"), HEAD).is_err());
    assert!(check_staged_sha(Some("abc"), HEAD).is_err());
    assert!(check_staged_sha(Some("abc1234567"), "").is_err());
}

#[test]
fn live_dir_inside_target_is_refused() {
    let f = fixture();
    let inside = DevLayout {
        live_dir: f.layout.target_dir.join("live"),
        ..f.layout.clone()
    };
    let err = format!("{:#}", inside.check_live_outside_target().unwrap_err());
    assert!(
        err.contains("inside cargo's target dir") && err.contains("AIDA_DEV_LIVE_DIR"),
        "{err}"
    );
    // Also through a symlink that resolves into target/.
    fs::create_dir_all(&f.layout.target_dir).unwrap();
    let alias = f.layout.repo.join("alias");
    std::os::unix::fs::symlink(&f.layout.target_dir, &alias).unwrap();
    let via_link = DevLayout {
        live_dir: alias.join("agent").join("live"),
        ..f.layout.clone()
    };
    assert!(via_link.check_live_outside_target().is_err());
    assert!(f.layout.check_live_outside_target().is_ok());
}

#[test]
fn install_links_refusal_after_promote_says_the_promote_succeeded() {
    let f = fixture();
    fs::create_dir_all(&f.layout.link_dir).unwrap();
    write(&f.layout.link("aida"), "REAL-FILE");
    let mut steps = FakeSteps::new(clean_main());
    let opts = DevBuildOptions {
        install_links: true,
        ..Default::default()
    };
    let err = format!("{:#}", run(&f, &opts, &mut steps).0.unwrap_err());
    assert!(
        err.contains("WAS promoted") && err.contains("only the PATH links were left alone"),
        "{err}"
    );
    assert_eq!(read(&f.layout.live("aida")), "NEW-aida");
    assert_eq!(read(&f.layout.link("aida")), "REAL-FILE");
}

// --- review follow-ups ------------------------------------------------------------
// trace:BUG-1959 | ai:claude

fn meta(sha: &str, allow_dirty: bool) -> PromotionMeta {
    PromotionMeta {
        sha: sha.into(),
        allow_dirty,
        promoted_at: "2026-10-12T00:00:00Z".into(),
        repo: None,
        ci_comparison: None,
        provisional: None,
    }
}

fn write_meta(dir: &Path, m: &PromotionMeta) {
    write(
        &dir.join(PROMOTED_FILE),
        &serde_json::to_string_pretty(m).unwrap(),
    );
}

#[test]
fn smoke_command_removes_the_git_env_vars() {
    let cmd = smoke_command(Path::new("/nonexistent/aida"));
    for var in ["GIT_DIR", "GIT_WORK_TREE", "GIT_INDEX_FILE"] {
        assert!(
            cmd.get_envs()
                .any(|(k, v)| k == std::ffi::OsStr::new(var) && v.is_none()),
            "{var} is not removed from the smoke command"
        );
    }
}

#[test]
fn status_shows_unknown_for_an_empty_promoted_sha() {
    let line = promoted_line(&meta("", true));
    assert_eq!(
        line,
        "Promoted:     HEAD unknown at 2026-10-12T00:00:00Z (--allow-dirty)"
    );
    assert_eq!(
        promoted_line(&meta(HEAD, false)),
        format!("Promoted:     HEAD {HEAD} at 2026-10-12T00:00:00Z")
    );
    let notes = live_status_notes(Some("abc1234567+dirty"), Some(&meta("", true)), None, None);
    assert!(
        notes.iter().any(|n| n.contains("HEAD unknown")),
        "{notes:?}"
    );
}

// --- rollback crash points ----------------------------------------------------------
// trace:BUG-1959 | ai:claude

/// Live pair A and prev pair B, each with its record when asked for.
/// Returns (A's record, B's record).
fn pairs_a_b(
    f: &Fixture,
    a_rec: bool,
    b_rec: bool,
) -> (Option<PromotionMeta>, Option<PromotionMeta>) {
    put_live(&f.layout, "A");
    for n in LIVE_BINARIES {
        write(&f.layout.prev(n), &format!("B-{n}"));
    }
    let a = a_rec.then(|| meta("aaaaaaaaaa", false));
    let b = b_rec.then(|| meta("bbbbbbbbbb", true));
    if let Some(a) = &a {
        write_meta(&f.layout.live_dir, a);
    }
    if let Some(b) = &b {
        write_meta(&f.layout.prev_dir(), b);
    }
    (a, b)
}

fn swap_dir(f: &Fixture) -> PathBuf {
    f.layout.live_dir.join(".rollback")
}

fn recover(f: &Fixture) {
    let _lock = lock_live_dir(&f.layout).unwrap();
    recover_live_dir(&f.layout).unwrap();
}

/// Shape `.rollback/` the way a finished parking step leaves it.
fn parked_state(f: &Fixture, a: &Option<PromotionMeta>, b: &Option<PromotionMeta>) -> PathBuf {
    let swap = swap_dir(f);
    for n in LIVE_BINARIES {
        write(&swap.join(n), &format!("A-{n}"));
    }
    let _ = fs::remove_file(f.layout.live_dir.join(PROMOTED_FILE));
    let _ = fs::remove_file(f.layout.prev_dir().join(PROMOTED_FILE));
    if let Some(a) = a {
        write(
            &swap.join(PARKED_LIVE_RECORD),
            &serde_json::to_string(a).unwrap(),
        );
    }
    if let Some(b) = b {
        write(
            &swap.join(PARKED_PREV_RECORD),
            &serde_json::to_string(b).unwrap(),
        );
    }
    write(&swap.join(ROLLBACK_MARKER), "");
    swap
}

/// Every binary is in exactly one slot and each record sits beside the pair
/// whose `aida` it describes (records follow `aida` in a mixed pair).
fn assert_consistent(f: &Fixture, a: &Option<PromotionMeta>, b: &Option<PromotionMeta>, ctx: &str) {
    let rec_for = |tag: &str| {
        if tag.starts_with("A-") {
            a.clone()
        } else {
            b.clone()
        }
    };
    let live_aida = read(&f.layout.live("aida"));
    let prev_aida = read(&f.layout.prev("aida"));
    assert_ne!(live_aida[..2], prev_aida[..2], "{ctx}");
    for n in LIVE_BINARIES {
        let mut both = [read(&f.layout.live(n)), read(&f.layout.prev(n))];
        both.sort();
        assert_eq!(both, [format!("A-{n}"), format!("B-{n}")], "{ctx}");
    }
    assert_eq!(
        read_promotion_meta(&f.layout.live_dir),
        rec_for(&live_aida),
        "{ctx}: live record"
    );
    assert_eq!(
        read_promotion_meta(&f.layout.prev_dir()),
        rec_for(&prev_aida),
        "{ctx}: prev record"
    );
    assert!(!swap_dir(f).exists(), "{ctx}: .rollback/ left behind");
}

#[test]
fn a_rollback_crashing_after_any_step_recovers_consistent_records() {
    // Count the steps of a clean run, then crash after each one in turn,
    // for every combination of records present.
    let f = fixture();
    pairs_a_b(&f, true, true);
    let mut total = 0;
    rollback_with_steps(&f.layout, &mut |_| {
        total += 1;
        Ok(())
    })
    .unwrap();
    assert!(total >= 13, "{total}");
    for (a_rec, b_rec) in [(true, true), (true, false), (false, true), (false, false)] {
        for crash_at in 1..=total {
            let f = fixture();
            let (a, b) = pairs_a_b(&f, a_rec, b_rec);
            let mut seen = 0;
            let mut label = "";
            let r = rollback_with_steps(&f.layout, &mut |s| {
                seen += 1;
                if seen == crash_at {
                    label = s;
                    bail!("simulated crash")
                }
                Ok(())
            });
            let ctx = format!("records ({a_rec}, {b_rec}), crash after step {crash_at} ({label})");
            assert!(r.is_err(), "{ctx}");
            recover(&f);
            assert_consistent(&f, &a, &b, &ctx);
            // A second recovery is a no-op.
            fs::create_dir_all(swap_dir(&f)).unwrap();
            recover(&f);
            assert_consistent(&f, &a, &b, &format!("{ctx}, recovered twice"));
        }
    }
}

#[test]
fn rollback_parks_both_records_before_the_marker() {
    let f = fixture();
    pairs_a_b(&f, true, true);
    let swap = swap_dir(&f);
    let mut checked = false;
    rollback_with_steps(&f.layout, &mut |s| {
        if s == "marked" {
            assert!(
                swap.join(ROLLBACK_MARKER).is_file(),
                "no marker at the marker step"
            );
            assert!(swap.join(PARKED_LIVE_RECORD).is_file());
            assert!(swap.join(PARKED_PREV_RECORD).is_file());
            assert!(!f.layout.live_dir.join(PROMOTED_FILE).exists());
            assert!(!f.layout.prev_dir().join(PROMOTED_FILE).exists());
            for n in LIVE_BINARIES {
                assert!(swap.join(n).is_file());
                assert!(f.layout.prev(n).is_file(), "no binary moved yet");
            }
            checked = true;
        } else if s == "parked-prev-record" {
            assert!(
                !swap.join(ROLLBACK_MARKER).exists(),
                "marker before parking finished"
            );
        }
        Ok(())
    })
    .unwrap();
    assert!(checked);
    assert!(!swap.exists());
}

#[test]
fn a_leftover_marker_after_a_finished_rollback_moves_no_record() {
    // Path 1: live A with a record, prev B without; rollback finished but
    // the marker was left behind.
    let f = fixture();
    let (a, b) = pairs_a_b(&f, true, false);
    rollback(&f.layout).unwrap();
    write(&swap_dir(&f).join(ROLLBACK_MARKER), "");
    recover(&f);
    assert_eq!(read(&f.layout.live("aida")), "B-aida");
    assert_eq!(read_promotion_meta(&f.layout.live_dir), b);
    assert_eq!(read_promotion_meta(&f.layout.prev_dir()), a);
    assert_consistent(&f, &a, &b, "leftover marker");
}

#[test]
fn a_partly_deleted_rollback_dir_with_the_marker_moves_no_record() {
    // Path 2: marker down, nothing swapped, records already settled back,
    // then a recovery died mid-delete after removing parked `aida`.
    let f = fixture();
    let (a, b) = pairs_a_b(&f, false, true);
    let swap = swap_dir(&f);
    write(&swap.join("aida-porcelain"), "A-aida-porcelain");
    write(&swap.join(ROLLBACK_MARKER), "");
    recover(&f);
    assert_eq!(read(&f.layout.live("aida")), "A-aida");
    assert_eq!(read_promotion_meta(&f.layout.live_dir), None);
    assert_eq!(read_promotion_meta(&f.layout.prev_dir()), b.clone());
    assert_consistent(&f, &a, &b, "partly deleted .rollback/");
}

#[test]
fn recovery_after_a_crash_while_parking_leaves_the_records_alone() {
    // `.rollback/` holding only `aida`, and empty (crash right after
    // fresh_dir): parking never finished, so nothing was swapped.
    for parked in [&["aida"][..], &[][..]] {
        let f = fixture();
        let (a, b) = pairs_a_b(&f, false, true);
        let swap = swap_dir(&f);
        fs::create_dir_all(&swap).unwrap();
        for n in parked {
            write(&swap.join(n), &format!("A-{n}"));
        }
        recover(&f);
        assert_eq!(read_promotion_meta(&f.layout.live_dir), None, "{parked:?}");
        assert_eq!(
            read_promotion_meta(&f.layout.prev_dir()),
            b.clone(),
            "{parked:?}"
        );
        assert_eq!(read(&f.layout.live("aida")), "A-aida");
        assert_consistent(&f, &a, &b, &format!("{parked:?}"));
    }
}

#[test]
fn recovery_after_parking_but_before_any_swap_restores_both_records() {
    let f = fixture();
    let (a, b) = pairs_a_b(&f, true, true);
    parked_state(&f, &a, &b);
    recover(&f);
    assert_eq!(read(&f.layout.live("aida")), "A-aida");
    assert_eq!(read_promotion_meta(&f.layout.live_dir), a.clone());
    assert_eq!(read_promotion_meta(&f.layout.prev_dir()), b.clone());
    assert_consistent(&f, &a, &b, "parked, nothing swapped");
}

#[test]
fn recovery_between_the_two_binary_swaps_moves_the_records_with_aida() {
    // `aida` fully swapped (A parked into prev/), `aida-porcelain` not started.
    let f = fixture();
    let (a, b) = pairs_a_b(&f, true, true);
    let swap = parked_state(&f, &a, &b);
    fs::rename(f.layout.prev("aida"), f.layout.live("aida")).unwrap();
    fs::rename(swap.join("aida"), f.layout.prev("aida")).unwrap();
    recover(&f);
    assert_eq!(read(&f.layout.live("aida")), "B-aida");
    assert_eq!(read(&f.layout.live("aida-porcelain")), "A-aida-porcelain");
    assert_eq!(read_promotion_meta(&f.layout.live_dir), b.clone());
    assert_eq!(read_promotion_meta(&f.layout.prev_dir()), a.clone());
    assert_consistent(&f, &a, &b, "between binary swaps");
}

#[test]
fn recovery_finishes_the_record_swap_after_both_binaries_were_swapped() {
    let f = fixture();
    let (a, b) = pairs_a_b(&f, true, true);
    let swap = parked_state(&f, &a, &b);
    for n in LIVE_BINARIES {
        fs::rename(f.layout.prev(n), f.layout.live(n)).unwrap();
        fs::rename(swap.join(n), f.layout.prev(n)).unwrap();
    }
    recover(&f);
    assert_eq!(read_promotion_meta(&f.layout.live_dir), b.clone());
    assert_eq!(read_promotion_meta(&f.layout.prev_dir()), a.clone());
    assert_consistent(&f, &a, &b, "both binaries swapped");
}

#[test]
fn recovery_mid_record_swap_keeps_the_parked_record() {
    // Both binaries swapped; B's record already went live, A's is still
    // parked.
    let f = fixture();
    let (a, b) = pairs_a_b(&f, true, true);
    let swap = parked_state(&f, &a, &b);
    for n in LIVE_BINARIES {
        fs::rename(f.layout.prev(n), f.layout.live(n)).unwrap();
        fs::rename(swap.join(n), f.layout.prev(n)).unwrap();
    }
    fs::rename(
        swap.join(PARKED_PREV_RECORD),
        f.layout.live_dir.join(PROMOTED_FILE),
    )
    .unwrap();
    recover(&f);
    assert_eq!(read_promotion_meta(&f.layout.live_dir), b.clone());
    assert_eq!(read_promotion_meta(&f.layout.prev_dir()), a.clone());
    assert_consistent(&f, &a, &b, "mid record swap");
}

#[test]
fn a_completed_rollback_leaves_no_marker_or_swap_dir() {
    let f = fixture();
    let (a, b) = pairs_a_b(&f, true, false);
    rollback(&f.layout).unwrap();
    assert_eq!(read(&f.layout.live("aida")), "B-aida");
    assert_consistent(&f, &a, &b, "completed rollback");
}

// trace:BUG-1999 | ai:antigravity
#[test]
fn recovery_with_old_format_promoted_before_binary_swap_restores_records() {
    // Old binary (STORY-1646) parked binaries and moved live .promoted to
    // .rollback/.promoted, then crashed before any binary swaps began.
    let f = fixture();
    let (a, b) = pairs_a_b(&f, true, true);
    let swap = swap_dir(&f);
    fs::create_dir_all(&swap).unwrap();
    for n in LIVE_BINARIES {
        write(&swap.join(n), &format!("A-{n}"));
    }
    fs::remove_file(f.layout.live_dir.join(PROMOTED_FILE)).unwrap();
    write(
        &swap.join(PROMOTED_FILE),
        &serde_json::to_string(&a).unwrap(),
    );
    // Notice: no ROLLBACK_MARKER, no PARKED_LIVE_RECORD, no PARKED_PREV_RECORD.
    // prev/.promoted still exists in prev_dir.
    recover(&f);
    assert_eq!(read(&f.layout.live("aida")), "A-aida");
    assert_eq!(read_promotion_meta(&f.layout.live_dir), a.clone());
    assert_eq!(read_promotion_meta(&f.layout.prev_dir()), b.clone());
    assert_consistent(&f, &a, &b, "old format before binary swap");
}

// trace:BUG-1999 | ai:antigravity
#[test]
fn recovery_with_old_format_promoted_after_binary_swap_swaps_records() {
    // Old binary swapped both binaries, then crashed before moving records.
    let f = fixture();
    let (a, b) = pairs_a_b(&f, true, true);
    let swap = swap_dir(&f);
    fs::create_dir_all(&swap).unwrap();
    for n in LIVE_BINARIES {
        write(&f.layout.live(n), &format!("B-{n}"));
        write(&f.layout.prev(n), &format!("A-{n}"));
    }
    fs::remove_file(f.layout.live_dir.join(PROMOTED_FILE)).unwrap();
    write(
        &swap.join(PROMOTED_FILE),
        &serde_json::to_string(&a).unwrap(),
    );
    recover(&f);
    assert_eq!(read(&f.layout.live("aida")), "B-aida");
    assert_eq!(read_promotion_meta(&f.layout.live_dir), b.clone());
    assert_eq!(read_promotion_meta(&f.layout.prev_dir()), a.clone());
    assert_consistent(&f, &a, &b, "old format after binary swap");
}

// trace:BUG-1999 | ai:antigravity
#[test]
fn recovery_with_old_format_promoted_when_live_already_has_record() {
    // Old binary swapped both binaries and moved prev/.promoted into live/.promoted,
    // then crashed before moving .rollback/.promoted into prev/.promoted.
    let f = fixture();
    let (a, b) = pairs_a_b(&f, true, true);
    let swap = swap_dir(&f);
    fs::create_dir_all(&swap).unwrap();
    for n in LIVE_BINARIES {
        write(&f.layout.live(n), &format!("B-{n}"));
        write(&f.layout.prev(n), &format!("A-{n}"));
    }
    // live has B's record already
    write_meta(&f.layout.live_dir, b.as_ref().unwrap());
    fs::remove_file(f.layout.prev_dir().join(PROMOTED_FILE)).unwrap();
    // swap has old live record (.promoted)
    write(
        &swap.join(PROMOTED_FILE),
        &serde_json::to_string(&a).unwrap(),
    );
    recover(&f);
    assert_eq!(read(&f.layout.live("aida")), "B-aida");
    assert_eq!(read_promotion_meta(&f.layout.live_dir), b.clone());
    assert_eq!(read_promotion_meta(&f.layout.prev_dir()), a.clone());
    assert_consistent(&f, &a, &b, "old format when live already has record");
}

// trace:BUG-1999 | ai:antigravity
#[test]
fn recovery_with_old_format_promoted_without_prev_record() {
    // Live A has a record, prev B has no record.
    let f = fixture();
    let (a, b) = pairs_a_b(&f, true, false);
    let swap = swap_dir(&f);
    fs::create_dir_all(&swap).unwrap();
    for n in LIVE_BINARIES {
        write(&f.layout.live(n), &format!("B-{n}"));
        write(&f.layout.prev(n), &format!("A-{n}"));
    }
    fs::remove_file(f.layout.live_dir.join(PROMOTED_FILE)).unwrap();
    write(
        &swap.join(PROMOTED_FILE),
        &serde_json::to_string(&a).unwrap(),
    );
    recover(&f);
    assert_eq!(read(&f.layout.live("aida")), "B-aida");
    assert_eq!(read_promotion_meta(&f.layout.live_dir), None);
    assert_eq!(read_promotion_meta(&f.layout.prev_dir()), a.clone());
    assert_consistent(&f, &a, &b, "old format without prev record");
}

/// Apply the first `k` steps of the pre-BUG-1959 (STORY-1646) rollback.
fn apply_old_rollback_steps(f: &Fixture, k: usize) {
    let l = &f.layout;
    let swap = swap_dir(f);
    let steps: Vec<Box<dyn Fn()>> = vec![
        Box::new(|| {
            fs::create_dir_all(&swap).unwrap();
        }),
        Box::new(|| {
            fs::copy(l.live("aida"), swap.join("aida")).unwrap();
        }),
        Box::new(|| {
            fs::copy(l.live("aida-porcelain"), swap.join("aida-porcelain")).unwrap();
        }),
        Box::new(|| {
            let m = l.live_dir.join(PROMOTED_FILE);
            if m.is_file() {
                fs::rename(&m, swap.join(PROMOTED_FILE)).unwrap();
            }
        }),
        Box::new(|| {
            fs::rename(l.prev("aida"), l.live("aida")).unwrap();
        }),
        Box::new(|| {
            fs::rename(swap.join("aida"), l.prev("aida")).unwrap();
        }),
        Box::new(|| {
            fs::rename(l.prev("aida-porcelain"), l.live("aida-porcelain")).unwrap();
        }),
        Box::new(|| {
            fs::rename(swap.join("aida-porcelain"), l.prev("aida-porcelain")).unwrap();
        }),
        Box::new(|| {
            let (lm, pm) = (
                l.live_dir.join(PROMOTED_FILE),
                l.prev_dir().join(PROMOTED_FILE),
            );
            if pm.is_file() && !lm.exists() {
                fs::rename(&pm, &lm).unwrap();
            }
        }),
        Box::new(|| {
            let (p, pm) = (swap.join(PROMOTED_FILE), l.prev_dir().join(PROMOTED_FILE));
            if p.is_file() && !pm.exists() {
                fs::rename(&p, &pm).unwrap();
            }
        }),
        Box::new(|| {
            let _ = fs::remove_dir(&swap);
        }),
    ];
    for s in steps.iter().take(k) {
        s();
    }
}

// trace:BUG-1999 | ai:antigravity
#[test]
fn recovery_with_old_format_crash_during_normalization_preserves_records() {
    // trace:TASK-1365 | ai:claude
    // Every named step must actually crash in some iteration, so dropping a
    // `step(..)` call from recovery cannot pass by skipping every case.
    let mut crashed: std::collections::BTreeSet<&str> = std::collections::BTreeSet::new();
    for (a_rec, b_rec) in [(true, true), (true, false)] {
        for k in 4..=9 {
            for crash_step in ["marker", "parked_prev", "parked_live"] {
                let f = fixture();
                let (a, b) = pairs_a_b(&f, a_rec, b_rec);
                apply_old_rollback_steps(&f, k);
                assert!(swap_dir(&f).join(PROMOTED_FILE).is_file());
                let ctx = format!("recs ({a_rec},{b_rec}) old-step {k} crash-at {crash_step}");
                let first = {
                    let _l = lock_live_dir(&f.layout).unwrap();
                    recover_live_dir_with_steps(&f.layout, &mut |s| {
                        if s == crash_step {
                            bail!("simulated crash at {s}");
                        }
                        Ok(())
                    })
                };
                if first.is_ok() {
                    continue;
                }
                assert!(first.is_err(), "{ctx}: expected crash");
                crashed.insert(crash_step);
                recover(&f);
                assert_consistent(&f, &a, &b, &ctx);
                recover(&f);
                assert_consistent(&f, &a, &b, &format!("{ctx} twice"));
            }
        }
    }
    assert_eq!(
        crashed.into_iter().collect::<Vec<_>>(),
        vec!["marker", "parked_live", "parked_prev"],
        "every normalization step must fire and crash in at least one case"
    );
}

// trace:BUG-1999 | ai:antigravity
#[test]
fn recovery_with_old_format_crash_between_binary_swaps() {
    // Old binary crashed between the two binary swaps: aida has been swapped
    // (B moved live, A moved to prev/), aida-porcelain not yet started.
    let f = fixture();
    let (a, b) = pairs_a_b(&f, true, true);
    let swap = swap_dir(&f);
    fs::create_dir_all(&swap).unwrap();
    for n in LIVE_BINARIES {
        write(&swap.join(n), &format!("A-{n}"));
    }
    fs::remove_file(f.layout.live_dir.join(PROMOTED_FILE)).unwrap();
    write(
        &swap.join(PROMOTED_FILE),
        &serde_json::to_string(&a).unwrap(),
    );
    fs::rename(f.layout.prev("aida"), f.layout.live("aida")).unwrap();
    fs::rename(swap.join("aida"), f.layout.prev("aida")).unwrap();

    recover(&f);
    assert_eq!(read(&f.layout.live("aida")), "B-aida");
    assert_eq!(read(&f.layout.live("aida-porcelain")), "A-aida-porcelain");
    assert_eq!(read_promotion_meta(&f.layout.live_dir), b.clone());
    assert_eq!(read_promotion_meta(&f.layout.prev_dir()), a.clone());
    assert_consistent(&f, &a, &b, "old format between binary swaps");
}

// trace:BUG-2135 | ai:antigravity
#[test]
fn sccache_missing_tmpdir_detected() {
    let tmp = tempfile::tempdir().unwrap();
    let proc_dir = tmp.path().join("proc");
    let pid_dir = proc_dir.join("12345");
    fs::create_dir_all(&pid_dir).unwrap();

    fs::write(pid_dir.join("comm"), "sccache\n").unwrap();

    let missing = tmp.path().join("deleted_tmp");
    let mut environ = Vec::new();
    environ.extend_from_slice(b"FOO=bar\0");
    environ.extend_from_slice(format!("TMPDIR={}\0", missing.display()).as_bytes());
    environ.extend_from_slice(b"BAZ=qux\0");
    fs::write(pid_dir.join("environ"), &environ).unwrap();

    let found = sccache_missing_tmpdir_in(&proc_dir, Some("12345"));
    assert_eq!(found, Some(missing));

    // Existing temp dir is not flagged
    let valid = tmp.path().join("valid_tmp");
    fs::create_dir_all(&valid).unwrap();
    let mut environ_valid = Vec::new();
    environ_valid.extend_from_slice(format!("TMPDIR={}\0", valid.display()).as_bytes());
    fs::write(pid_dir.join("environ"), &environ_valid).unwrap();

    let found_valid = sccache_missing_tmpdir_in(&proc_dir, Some("12345"));
    assert_eq!(found_valid, None);
}

// trace:BUG-2135 | ai:antigravity
#[test]
fn sccache_missing_tmpdir_ignores_non_sccache() {
    let tmp = tempfile::tempdir().unwrap();
    let proc_dir = tmp.path().join("proc");
    let pid_dir = proc_dir.join("67890");
    fs::create_dir_all(&pid_dir).unwrap();

    fs::write(pid_dir.join("comm"), "cargo\n").unwrap();
    let missing = tmp.path().join("deleted_tmp");
    fs::write(
        pid_dir.join("environ"),
        format!("TMPDIR={}\0", missing.display()).as_bytes(),
    )
    .unwrap();

    let found = sccache_missing_tmpdir_in(&proc_dir, Some("67890"));
    assert_eq!(found, None);
}

// TASK-2272 (TASK-2301, TASK-1-475): a rollback pins the SHA it rolled away
// from, so the scheduled autopromote skips it as `failed-sha` until main moves.
// trace:TASK-2272 | ai:claude
#[test]
fn rollback_pins_the_rolled_away_sha_against_the_autopromote_tick() {
    let f = fixture();
    let (a, _) = pairs_a_b(&f, true, true);
    rollback(&f.layout).unwrap();
    let state = crate::dev_autopromote::read_state(&f.layout.live_dir).expect("pinned");
    assert_eq!(state.sha, a.unwrap().sha);
    assert_eq!(state.phase, crate::dev_autopromote::Phase::Failed);
    assert!(
        state.reported,
        "a rollback is never routed as a build failure"
    );
    assert_eq!(
        state.error.as_deref(),
        Some(crate::dev_autopromote::ROLLED_BACK_ERROR)
    );
}

// trace:BUG-2424 | ai:codex
#[test]
fn mail_wake_discovery_failure_reports_swap_and_does_not_skip_retention_scan() {
    let f = fixture();
    put_live(&f.layout, "OLD");
    let mut steps = FakeSteps::new(clean_main());
    steps.fail_mail_wake = true;
    let (result, out) = run(&f, &DevBuildOptions::default(), &mut steps);
    assert_eq!(result.unwrap(), BuildOutcome::Promoted);
    assert_eq!(read(&f.layout.live("aida")), "NEW-aida");
    assert!(out.contains("live binaries were swapped"));
    assert!(out.contains("user manager unavailable"));
    assert!(steps.called("rerecord_retention"));
}

// trace:TASK-2790 | ai:codex
#[test]
fn cargo_diagnostics_only_flag_fetch_failures_and_preserve_output() {
    for (message, expected) in [
        ("error[E0308]: mismatched types\n", false),
        ("test assertion failed\n", false),
        ("error: failed to download crate\n", true),
        ("error: Read-only file system (os error 30)\n", true),
        ("error: failed to update registry\n", true),
    ] {
        let mut output = Vec::new();
        assert_eq!(
            stream_cargo_diagnostics(message.as_bytes(), &mut output).unwrap(),
            expected,
            "{message}"
        );
        assert_eq!(output, message.as_bytes());
    }
}

// trace:TASK-2790 | ai:codex
#[test]
fn cargo_diagnostics_detect_marker_split_across_reads() {
    // The marker crosses the reader's 8192-byte chunk boundary.
    let message = format!("{}FAILED TO DOWNLOAD crate\n", "x".repeat(8188));
    let mut output = Vec::new();
    assert!(stream_cargo_diagnostics(message.as_bytes(), &mut output).unwrap());
    assert_eq!(output, message.as_bytes());
}

/// A failing command whose stderr carries `stderr_line`, run with an injected
/// cargo home and no sccache problem.
#[cfg(unix)]
fn failing_run(stderr_line: &str, cargo_home: Option<PathBuf>) -> String {
    let mut cmd = Command::new("sh");
    cmd.args(["-c", &format!("echo '{stderr_line}' >&2; exit 101")]);
    run_checked_in(&mut cmd, "cargo build", cargo_home, || None)
        .unwrap_err()
        .to_string()
}

// trace:TASK-2802 | ai:claude
#[cfg(unix)]
#[test]
fn run_checked_fetch_error_on_read_only_cargo_home_adds_the_note() {
    // SAFETY: geteuid never fails and has no preconditions.
    if unsafe { libc::geteuid() } == 0 {
        eprintln!("SKIP (root ignores directory write bits)");
        return;
    }
    use std::os::unix::fs::PermissionsExt;
    let tmp = tempfile::tempdir().unwrap();
    let ro = tmp.path().join("cargo-home");
    fs::create_dir(&ro).unwrap();
    let original = fs::metadata(&ro).unwrap().permissions();
    fs::set_permissions(&ro, fs::Permissions::from_mode(0o555)).unwrap();
    let fetch = failing_run("error: failed to download `serde`", Some(ro.clone()));
    let plain = failing_run("error[E0308]: mismatched types", Some(ro.clone()));
    // Restore write access so the temporary directory can be removed.
    fs::set_permissions(&ro, original).unwrap();

    assert!(
        fetch.contains("CARGO_HOME is read-only here; new dependencies are fetched on the host"),
        "{fetch}"
    );
    // An ordinary compile failure is not blamed on the read-only home.
    assert_eq!(plain, "cargo build exited with exit status: 101");
}

// trace:TASK-2802 | ai:claude
#[cfg(unix)]
#[test]
fn run_checked_fetch_error_on_writable_or_unknown_cargo_home_stays_plain() {
    let tmp = tempfile::tempdir().unwrap();
    let writable = failing_run(
        "error: failed to download `serde`",
        Some(tmp.path().to_path_buf()),
    );
    assert_eq!(writable, "cargo build exited with exit status: 101");
    let unknown = failing_run("error: failed to download `serde`", None);
    assert_eq!(unknown, "cargo build exited with exit status: 101");
}

// trace:TASK-2802 | ai:claude
#[test]
fn cargo_tty_env_is_set_only_for_a_terminal_and_never_overrides() {
    fn env_of<'a>(cmd: &'a Command, key: &str) -> Option<&'a std::ffi::OsStr> {
        cmd.get_envs().find(|(k, _)| *k == key).and_then(|(_, v)| v)
    }
    // The host environment may already set these; then nothing is injected.
    let host_sets = |key: &str| std::env::var_os(key).is_some();

    let mut piped = Command::new("cargo");
    inherit_cargo_tty_env(&mut piped, None);
    assert_eq!(piped.get_envs().count(), 0);

    let mut explicit = Command::new("cargo");
    explicit.env("CARGO_TERM_COLOR", "never");
    explicit.env("CARGO_TERM_PROGRESS_WHEN", "never");
    inherit_cargo_tty_env(&mut explicit, Some(Some(120)));
    assert_eq!(
        env_of(&explicit, "CARGO_TERM_COLOR"),
        Some(std::ffi::OsStr::new("never"))
    );
    assert_eq!(
        env_of(&explicit, "CARGO_TERM_PROGRESS_WHEN"),
        Some(std::ffi::OsStr::new("never"))
    );

    // `auto` would still see the pipe, so the bar needs `always` plus a width.
    let mut terminal = Command::new("cargo");
    inherit_cargo_tty_env(&mut terminal, Some(Some(120)));
    if !host_sets("CARGO_TERM_PROGRESS_WHEN") && !host_sets("CARGO_TERM_PROGRESS_WIDTH") {
        assert_eq!(
            env_of(&terminal, "CARGO_TERM_PROGRESS_WHEN"),
            Some(std::ffi::OsStr::new("always"))
        );
        assert_eq!(
            env_of(&terminal, "CARGO_TERM_PROGRESS_WIDTH"),
            Some(std::ffi::OsStr::new("120"))
        );
    }

    // Cargo rejects `always` without a width: an unknown width keeps colour only.
    let mut no_width = Command::new("cargo");
    inherit_cargo_tty_env(&mut no_width, Some(None));
    assert_eq!(env_of(&no_width, "CARGO_TERM_PROGRESS_WHEN"), None);
    assert_eq!(env_of(&no_width, "CARGO_TERM_PROGRESS_WIDTH"), None);
}

// trace:TASK-1954 | ai:claude  trace:TASK-1771 | ai:claude
#[test]
fn rustc_wrapper_for_prefers_the_child_override() {
    let mut cmd = Command::new("cargo");
    cmd.env("RUSTC_WRAPPER", "");
    assert_eq!(rustc_wrapper_for(&cmd).as_deref(), Some(""));
    cmd.env("RUSTC_WRAPPER", "sccache");
    assert_eq!(rustc_wrapper_for(&cmd).as_deref(), Some("sccache"));
    cmd.env_remove("RUSTC_WRAPPER");
    assert_eq!(rustc_wrapper_for(&cmd), None);
}

// trace:STORY-2704 | ai:codex
#[test]
fn rollback_first_porcelain_adoption_restores_generation_membership() {
    let f = fixture();
    put_live(&f.layout, "LIVE");
    write(&f.layout.prev("aida"), "PREV-aida");
    write(&f.layout.prev("aida-server"), "PREV-aida-server");
    std::os::unix::fs::symlink("aida-porcelain", f.layout.live("aida-flow")).unwrap();
    rollback(&f.layout).unwrap();
    assert_eq!(read(&f.layout.live("aida")), "PREV-aida");
    assert!(f.layout.live("aida-flow").symlink_metadata().is_err());
    assert!(!f.layout.live("aida-porcelain").exists());
    assert_eq!(
        read(&f.layout.prev("aida-porcelain")),
        "LIVE-aida-porcelain"
    );
    rollback(&f.layout).unwrap();
    assert_eq!(read(&f.layout.live("aida")), "LIVE-aida");
}

// trace:STORY-2704 | ai:codex
#[test]
fn rollback_generation_inventory_recovers_ready_snapshot() {
    let f = fixture();
    put_live(&f.layout, "LIVE");
    write(&f.layout.prev("aida"), "PREV-aida");
    write(&f.layout.prev("aida-server"), "PREV-aida-server");
    std::os::unix::fs::symlink("aida-porcelain", f.layout.live("aida-flow")).unwrap();
    assert!(rollback_with_steps(&f.layout, &mut |step| {
        if step == "generation-ready" {
            anyhow::bail!("simulated interruption");
        }
        Ok(())
    })
    .is_err());
    recover_live_dir(&f.layout).unwrap();
    recover_live_dir(&f.layout).unwrap();
    assert_eq!(read(&f.layout.live("aida")), "PREV-aida");
    assert!(f.layout.live("aida-flow").symlink_metadata().is_err());
    rollback(&f.layout).unwrap();
    assert_eq!(
        read(&f.layout.live("aida-porcelain")),
        "LIVE-aida-porcelain"
    );
    assert_eq!(
        std::fs::read_link(f.layout.live("aida-flow")).unwrap(),
        PathBuf::from("aida-porcelain")
    );
}

// --- STORY-2912: no-new-failures through the pipeline ------------------------
// trace:STORY-2912 | ai:claude

fn nnf_decision(allowed: bool, new: &[&str]) -> crate::promotion_failures::Decision {
    let mut d: crate::promotion_failures::Decision = serde_json::from_value(serde_json::json!({
        "candidate": HEAD,
        "promoted": LIVE_SHA_2912,
        "candidate_failing": ["aida-cli-lib old::flaky"],
        "promoted_failing": ["aida-cli-lib old::flaky"],
        "promoted_source": "ci",
        "verdict": if allowed { "allowed" } else { "refused" },
        "reason": if allowed { "all 1 failure(s) also fail" } else { "1 failure(s) do not fail at the promoted commit: aida-cli-lib new::broken" },
        "decided_at": "2026-11-18T00:00:00Z",
    }))
    .unwrap();
    d.new_failures = new.iter().map(|s| s.to_string()).collect();
    d
}

const LIVE_SHA_2912: &str = "0000000000000000000000000000000000000001";

/// An allowed no-new-failures decision promotes, keeps the decision in the
/// promotion record and as the last decision, and `aida dev status` shows it.
// trace:STORY-2912.ac77195c | ai:claude
#[test]
fn story2912_allowed_comparison_is_recorded_with_the_promotion() {
    let f = fixture();
    put_live(&f.layout, "OLD");
    let mut steps = FakeSteps::new(clean_main());
    steps.promote = crate::landing_policy::PromoteFrom::NoNewFailures;
    steps.staged_sha = Some("abc1234567".into());
    let (r, out) = run(&f, &DevBuildOptions::default(), &mut steps);
    assert_eq!(r.unwrap(), BuildOutcome::Promoted, "{out}");
    let checks: Vec<_> = steps
        .calls
        .iter()
        .filter(|c| c.starts_with("nnf:"))
        .collect();
    assert_eq!(
        checks.len(),
        2,
        "before the build and at the swap: {checks:?}"
    );
    assert!(
        !steps.called(&format!("green:{HEAD}")),
        "green-main is not consulted"
    );
    let meta = read_promotion_meta(&f.layout.live_dir).expect("record");
    let d = meta
        .ci_comparison
        .clone()
        .expect("comparison kept with the promotion");
    assert!(d.allowed());
    assert_eq!(d.candidate, HEAD);
    assert_eq!(d.promoted.as_deref(), Some(LIVE_SHA_2912));
    let last = crate::promotion_failures::read_last(&f.layout.live_dir).expect("last decision");
    assert_eq!(last, d);
    let lines = ci_decision_lines(Some(&meta), Some(&last));
    assert_eq!(
        lines.len(),
        3,
        "the last decision is the live one: {lines:?}"
    );
    assert!(lines[0].contains("no-new-failures allowed"), "{lines:?}");
    assert!(lines[0].contains("abc123456789"), "{lines:?}");
    // Both failing sets are shown by name, not only counted (finding 7).
    assert!(
        lines[1].contains("failing at the candidate")
            && lines[1].contains("aida-cli-lib old::flaky"),
        "{lines:?}"
    );
    assert!(
        lines[2].contains("failing at the promoted")
            && lines[2].contains("aida-cli-lib old::flaky"),
        "{lines:?}"
    );
    assert!(out.contains("CI gate: no-new-failures allowed"), "{out}");
    assert!(out.contains("CI gate:   failing at the promoted"), "{out}");
}

/// A refused decision refuses before the build, names the new failure,
/// leaves the live pair alone, and stays visible as the last decision.
// trace:STORY-2912.ac77195c | ai:claude
#[test]
fn story2912_new_failure_refuses_and_is_shown_by_status() {
    let f = fixture();
    put_live(&f.layout, "OLD");
    let mut steps = FakeSteps::new(clean_main());
    steps.promote = crate::landing_policy::PromoteFrom::NoNewFailures;
    steps.staged_sha = Some("abc1234567".into());
    steps.nnf = vec![nnf_decision(false, &["aida-cli-lib new::broken"])];
    let (r, _) = run(&f, &DevBuildOptions::default(), &mut steps);
    let err = r.unwrap_err();
    assert!(err.downcast_ref::<PromotionRefused>().is_some(), "{err:#}");
    let err = format!("{err:#}");
    assert!(err.contains("aida-cli-lib new::broken"), "{err}");
    assert!(err.contains("no-new-failures"), "{err}");
    assert!(!steps.called("build"), "refused before building");
    for n in LIVE_BINARIES {
        assert_eq!(read(&f.layout.live(n)), format!("OLD-{n}"));
    }
    let last = crate::promotion_failures::read_last(&f.layout.live_dir).expect("recorded");
    assert!(!last.allowed());
    let lines = ci_decision_lines(None, Some(&last));
    assert!(
        lines.iter().any(|l| l.contains("no-new-failures refused")),
        "{lines:?}"
    );
    assert!(
        lines
            .iter()
            .any(|l| l.contains("new: aida-cli-lib new::broken")),
        "{lines:?}"
    );
}

/// A comparison that turns red between the pre-check and the swap refuses
/// at the swap; a dirty staged build refuses as under green-main.
#[test]
fn story2912_swap_recheck_and_staged_build_fail_closed() {
    let f = fixture();
    put_live(&f.layout, "OLD");
    let mut steps = FakeSteps::new(clean_main());
    steps.promote = crate::landing_policy::PromoteFrom::NoNewFailures;
    steps.staged_sha = Some("abc1234567".into());
    steps.nnf = vec![
        nnf_decision(true, &[]),
        nnf_decision(false, &["aida-cli-lib new::broken"]),
    ];
    let (r, _) = run(&f, &DevBuildOptions::default(), &mut steps);
    let err = format!("{:#}", r.unwrap_err());
    assert!(err.contains("the promoted commit does not have"), "{err}");
    for n in LIVE_BINARIES {
        assert_eq!(read(&f.layout.live(n)), format!("OLD-{n}"));
    }

    let f = fixture();
    put_live(&f.layout, "OLD");
    let mut steps = FakeSteps::new(clean_main());
    steps.promote = crate::landing_policy::PromoteFrom::NoNewFailures;
    steps.staged_sha = Some("abc1234567+dirty".into());
    let opts = DevBuildOptions {
        allow_dirty: true,
        ..DevBuildOptions::default()
    };
    let (r, _) = run(&f, &opts, &mut steps);
    let err = format!("{:#}", r.unwrap_err());
    assert!(err.contains("does not override"), "{err}");
    assert!(err.contains("no-new-failures"), "{err}");
}

// --- STORY-3148: aida dev provisional ------------------------------------------
// trace:STORY-3148 | ai:claude

fn provisional_marker() -> crate::dev_provisional::ProvisionalMarker {
    crate::dev_provisional::ProvisionalMarker {
        pr: Some(4615),
        branch: Some("fix-landing".into()),
        head: HEAD.into(),
        operator: "joe".into(),
        reason: "landing outage".into(),
        at: "2026-11-25T21:30:00Z".into(),
        override_reason: None,
    }
}

/// The fresh detached worktree the provisional build runs in.
fn provisional_checkout() -> CheckoutState {
    CheckoutState {
        is_linked_worktree: true,
        head: Some(HEAD.into()),
        ..Default::default()
    }
}

fn run_provisional(f: &Fixture, steps: &mut FakeSteps) -> (Result<BuildOutcome>, String) {
    let mut out = Vec::new();
    let marker = provisional_marker();
    let r = run_dev_build_with(
        &f.layout,
        &DevBuildOptions::default(),
        Some(&marker),
        steps,
        &mut out,
    );
    (r, String::from_utf8(out).unwrap())
}

#[test]
fn story3148_provisional_promote_writes_the_marker_and_keeps_prev() {
    let f = fixture();
    put_live(&f.layout, "OLD");
    let mut steps = FakeSteps::new(provisional_checkout());
    steps.staged_sha = Some("abc1234567".into());
    // A red CI must not gate an unlanded head.
    steps.green = vec![Some("CI failed".into()), Some("CI failed".into())];
    let (r, out) = run_provisional(&f, &mut steps);
    assert_eq!(r.unwrap(), BuildOutcome::Promoted, "{out}");
    for n in LIVE_BINARIES {
        assert_eq!(read(&f.layout.live(n)), format!("NEW-{n}"));
        assert_eq!(read(&f.layout.prev(n)), format!("OLD-{n}"));
    }
    assert!(!steps.calls.iter().any(|c| c.starts_with("green:")));
    let meta = read_promotion_meta(&f.layout.live_dir).unwrap();
    assert_eq!(meta.sha, HEAD);
    assert_eq!(meta.provisional, Some(provisional_marker()));
    let line = crate::dev_provisional::status_line(meta.provisional.as_ref().unwrap());
    assert!(line.starts_with("PROVISIONAL:") && line.contains("PR #4615 (fix-landing)"));
    assert!(
        line.contains("joe") && line.contains("landing outage"),
        "{line}"
    );
}

#[test]
fn story3148_provisional_refuses_a_dirty_or_other_head_and_a_dirty_build() {
    for state in [
        CheckoutState {
            head: Some("def1234567890def1234567890abc1234567890d".into()),
            ..provisional_checkout()
        },
        CheckoutState {
            tracked_changes: vec!["Cargo.toml".into()],
            ..provisional_checkout()
        },
    ] {
        let f = fixture();
        put_live(&f.layout, "OLD");
        let (r, _) = run_provisional(&f, &mut FakeSteps::new(state));
        assert!(r
            .unwrap_err()
            .to_string()
            .contains("refusing the provisional promote"));
        assert_eq!(read(&f.layout.live("aida")), "OLD-aida");
    }
    // The default fake banner is `+dirty`: never promoted provisionally.
    let f = fixture();
    put_live(&f.layout, "OLD");
    let (r, _) = run_provisional(&f, &mut FakeSteps::new(provisional_checkout()));
    assert!(format!("{:#}", r.unwrap_err()).contains("uncommitted changes"));
    assert_eq!(read(&f.layout.live("aida")), "OLD-aida");
    assert!(read_promotion_meta(&f.layout.live_dir).is_none());
}

#[test]
fn story3148_rollback_clears_the_provisional_marker() {
    let f = fixture();
    put_live(&f.layout, "OLD");
    write_meta(&f.layout.live_dir, &meta(HEAD, false));
    let mut steps = FakeSteps::new(provisional_checkout());
    steps.staged_sha = Some("abc1234567".into());
    run_provisional(&f, &mut steps).0.unwrap();
    let mut out = Vec::new();
    run_dev_rollback(&f.layout, false, true, &mut steps, &mut out).unwrap();
    let out = String::from_utf8(out).unwrap();
    assert_eq!(read(&f.layout.live("aida")), "OLD-aida");
    assert_eq!(
        read_promotion_meta(&f.layout.live_dir).unwrap().provisional,
        None
    );
    assert!(out.contains("PROVISIONAL marker cleared"), "{out}");
    // The marker stays with its build in prev/, so rolling forward shows it again.
    assert_eq!(
        read_promotion_meta(&f.layout.prev_dir())
            .unwrap()
            .provisional,
        Some(provisional_marker())
    );
}

#[test]
fn story3148_only_an_operator_with_a_reason_may_promote_provisionally() {
    use crate::dev_provisional::operator_refusal as refusal;
    assert_eq!(refusal(true, false, false, "advisor", "outage"), None);
    assert_eq!(refusal(true, false, false, "operator", "outage"), None);
    for (tty, headless, lane, role) in [
        (false, false, false, "advisor"),
        (true, true, false, "advisor"),
        (true, false, true, "advisor"),
        (true, false, false, "implementer"),
        (true, false, false, "reviewer"),
    ] {
        let why = refusal(tty, headless, lane, role, "outage").expect("refused");
        assert!(why.contains("only an operator"), "{why}");
    }
    assert!(refusal(true, false, false, "advisor", "  ")
        .unwrap()
        .contains("--reason"));
}

#[test]
fn story3148_target_parses_a_pr_or_a_safe_branch() {
    use crate::dev_provisional::{parse_target, Target};
    assert_eq!(parse_target("4615").unwrap(), Target::Pr(4615));
    assert_eq!(parse_target("#4615").unwrap(), Target::Pr(4615));
    assert_eq!(
        parse_target("fix/landing").unwrap(),
        Target::Branch("fix/landing".into())
    );
    for bad in ["", "-x", "a b", "HEAD~1", "x:y", "a^"] {
        assert!(parse_target(bad).is_err(), "{bad}");
    }
}

#[test]
fn story3148_head_moved_since_review_is_refused_and_live_untouched() {
    use crate::dev_provisional::{expect_head_refusal, promote_expected};
    let f = fixture();
    put_live(&f.layout, "OLD");
    let mut steps = FakeSteps::new(provisional_checkout());
    steps.staged_sha = Some("abc1234567".into());
    let reviewed = "def1234567890def1234567890abc1234567890d";
    let mut out = Vec::new();
    for expect in [Some(reviewed), None, Some(&HEAD[..12])] {
        let err = promote_expected(
            &f.layout,
            &provisional_marker(),
            expect,
            &mut steps,
            &mut out,
        );
        assert!(err.unwrap_err().to_string().contains("Nothing was changed"));
    }
    assert!(steps.calls.is_empty(), "{:?}", steps.calls);
    assert_eq!(read(&f.layout.live("aida")), "OLD-aida");
    assert!(read_promotion_meta(&f.layout.live_dir).is_none());
    assert_eq!(expect_head_refusal(false, None, HEAD), None);
    let upper = HEAD.to_ascii_uppercase();
    let r = promote_expected(
        &f.layout,
        &provisional_marker(),
        Some(&upper),
        &mut steps,
        &mut out,
    );
    assert_eq!(r.unwrap(), BuildOutcome::Promoted);
    assert!(String::from_utf8(out)
        .unwrap()
        .contains(&format!("Resolved head: {HEAD}")));
}

// --- STORY-3148 S4: the diff-class refusal -------------------------------------
// trace:STORY-3148 | ai:claude

fn paths(ps: &[&str]) -> anyhow::Result<Vec<String>> {
    Ok(ps.iter().map(|p| p.to_string()).collect())
}

fn assert_authority_refusal(why: Option<String>, path: &str) {
    let why = why.expect("refused");
    for part in [path, "--override \"<reason>\"", "Nothing was changed"] {
        assert!(why.contains(part), "missing {part:?} in {why}");
    }
}

#[test]
fn story_3148_s4_gate_path_refuses_and_names_it() {
    use crate::dev_provisional::diff_class_refusal as refusal;
    for gate in [
        "aida-cli-lib/src/gate/approval.rs",
        "./aida-cli-lib/src/gate/ledger/x.rs",
        "aida-cli-lib/src/Gate/Approval.rs",
    ] {
        let why = refusal(&paths(&["docs/cli/11-dev.md", gate]), None);
        assert!(!why.as_deref().unwrap_or("").contains("11-dev.md"));
        assert_authority_refusal(why, gate);
    }
    // A component boundary, not a string prefix.
    assert_eq!(refusal(&paths(&["aida-cli-lib/src/gatex.rs"]), None), None);
}

#[test]
fn story_3148_s4_every_listed_path_exists_and_refuses() {
    use crate::dev_provisional::{authority_hits, diff_class_refusal, AUTHORITY_PATHS};
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("..");
    for entry in AUTHORITY_PATHS {
        assert!(root.join(entry).exists(), "stale entry {entry}");
        let changed = format!(
            "{entry}{}",
            if entry.ends_with('/') { "mod.rs" } else { "" }
        );
        assert_authority_refusal(diff_class_refusal(&paths(&[&changed]), None), &changed);
    }
    let hold = "aida-cli-lib/src/merge_hold.rs";
    assert_authority_refusal(diff_class_refusal(&paths(&["README.md", hold]), None), hold);
    // Named here, not taken from the list: dropping an entry turns this red.
    // trace:STORY-3148 | ai:claude
    for named in [
        "aida-cli-lib/src/codex_native_sandbox.rs",
        "aida-cli-lib/src/deputy/policy.rs",
    ] {
        let alone = [named.to_string()];
        assert_eq!(authority_hits(&alone), alone, "not a hit: {named}");
        assert_authority_refusal(diff_class_refusal(&paths(&[named]), None), named);
    }
}

#[test]
fn story_3148_s4_override_admits_and_is_recorded() {
    use crate::dev_provisional::{diff_class_refusal, promote_expected, status_line};
    let gate = paths(&["aida-cli-lib/src/gate/merge_hold_core.rs"]);
    assert_eq!(diff_class_refusal(&gate, Some("only adds a refusal")), None);
    let f = fixture();
    put_live(&f.layout, "OLD");
    let mut steps = FakeSteps::new(provisional_checkout());
    steps.staged_sha = Some("abc1234567".into());
    let marker = crate::dev_provisional::ProvisionalMarker {
        override_reason: Some("only adds a refusal".into()),
        ..provisional_marker()
    };
    let r = promote_expected(&f.layout, &marker, Some(HEAD), &mut steps, &mut Vec::new());
    assert_eq!(r.unwrap(), BuildOutcome::Promoted);
    let meta = read_promotion_meta(&f.layout.live_dir).unwrap();
    assert_eq!(meta.provisional.as_ref(), Some(&marker));
    let line = status_line(&marker);
    assert!(
        line.contains("override: only adds a refusal") && line.contains("joe"),
        "{line}"
    );
    // A marker written before the field existed still reads, with no override.
    let old = r#"{"head":"h","operator":"joe","reason":"r","at":"t"}"#;
    let m: crate::dev_provisional::ProvisionalMarker = serde_json::from_str(old).unwrap();
    assert_eq!(m.override_reason, None);
}

#[test]
fn story_3148_s4_empty_override_is_refused() {
    use crate::dev_provisional::diff_class_refusal as refusal;
    for empty in ["", "  \t"] {
        for changed in [
            paths(&["docs/x.md"]),
            paths(&["aida-cli-lib/src/gate/a.rs"]),
        ] {
            let why = refusal(&changed, Some(empty)).expect("refused");
            assert!(why.contains("--override must say why"), "{why}");
            assert!(why.contains("Nothing was changed"), "{why}");
        }
    }
}

#[test]
fn story_3148_s4_unreadable_diff_or_missing_merge_base_refuses() {
    use crate::dev_provisional::{changed_paths, diff_class_refusal};
    // No origin/main at all: no merge base.
    let tmp = tempfile::tempdir().unwrap();
    git(tmp.path(), &["init", "-q", "-b", "main"]);
    write(&tmp.path().join("a.txt"), "one");
    git(tmp.path(), &["add", "a.txt"]);
    git(tmp.path(), &["commit", "-q", "-m", "one"]);
    // A head unrelated to origin/main: no merge base either.
    let (_t, _origin, clone) = git_fixture();
    git(&clone, &["checkout", "-q", "--orphan", "stray"]);
    git(&clone, &["commit", "-q", "-m", "stray"]);
    for (repo, head) in [
        (tmp.path(), "HEAD"),
        (clone.as_path(), "stray"),
        (clone.as_path(), "nope"),
    ] {
        let changed = changed_paths(repo, head);
        assert!(changed.is_err(), "{changed:?}");
        for over in [None, Some("trust me")] {
            let why = diff_class_refusal(&changed, over).expect("refused");
            assert!(
                why.contains("cannot be read") && why.contains("Nothing was changed"),
                "{why}"
            );
        }
    }
}

#[test]
fn story_3148_s4_docs_only_diff_admits_and_a_gate_rename_refuses() {
    use crate::dev_provisional::{changed_paths, diff_class_refusal};
    let (_t, _origin, clone) = git_fixture();
    let gate = "aida-cli-lib/src/gate/x.rs";
    write(&clone.join(gate), "gate");
    git(&clone, &["add", gate]);
    git(&clone, &["commit", "-q", "-m", "gate"]);
    git(&clone, &["push", "-q", "origin", "main"]);
    git(&clone, &["checkout", "-q", "-b", "fix"]);
    write(&clone.join("docs/outage.md"), "doc");
    git(&clone, &["add", "docs/outage.md"]);
    git(&clone, &["commit", "-q", "-m", "docs"]);
    let changed = changed_paths(&clone, "fix");
    assert_eq!(
        changed.as_ref().unwrap(),
        &vec!["docs/outage.md".to_string()]
    );
    assert_eq!(diff_class_refusal(&changed, None), None);
    // Moving a gate file out of gate/ still names the gate path.
    git(&clone, &["mv", gate, "x.rs"]);
    git(&clone, &["commit", "-q", "-m", "move"]);
    assert_authority_refusal(
        diff_class_refusal(&changed_paths(&clone, "fix"), None),
        gate,
    );
}

/// handle() itself, as an operator at a terminal: a branch on a local origin
/// that touches the merge gate, without --override, is refused naming the
/// path before any build lock, worktree, live dir or marker exists.
// trace:STORY-3148 | ai:claude
#[test]
fn story_3148_s5_handle_refuses_an_authority_change_and_builds_nothing() {
    // Its own process: HOME points at a temp dir, never the real live pair.
    if crate::test_env::run_path_isolated_test() {
        return;
    }
    let (tmp, _origin, clone) = git_fixture();
    let gate = "aida-cli-lib/src/pr_merge_gate.rs";
    git(&clone, &["checkout", "-q", "-b", "fix"]);
    write(&clone.join(gate), "gate");
    git(&clone, &["add", gate]);
    git(&clone, &["commit", "-q", "-m", "gate"]);
    git(&clone, &["push", "-q", "origin", "fix"]);
    git(&clone, &["checkout", "-q", "main"]);
    let home = tmp.path().join("home");
    fs::create_dir_all(&home).unwrap();
    let (live, links) = (home.join("live"), home.join("bin"));
    let mut guard = crate::gate::test_support::AmbientGuard::hermetic_and(
        &clone,
        Some("operator"),
        &[
            ("HOME", home.to_str()),
            ("AIDA_DEV_LIVE_DIR", live.to_str()),
            ("AIDA_DEV_LINK_DIR", links.to_str()),
            ("AIDA_HEADLESS", None),
            ("AIDA_CONTAINMENT_POSTURE", None),
            (crate::gate::kernel_deps::DEPUTY_JOB_ENV, None),
        ],
    );
    guard.set_terminal(true);
    let err = crate::dev_provisional::handle("fix", "outage", None, None);
    drop(guard);
    let why = format!("{:#}", err.unwrap_err());
    assert!(why.contains("refusing the provisional promote"), "{why}");
    assert_authority_refusal(Some(why), gate);
    // The head was fetched (the operator check passed), yet nothing was built.
    let fetched = crate::test_git::git_command()
        .arg("-C")
        .arg(&clone)
        .args(["rev-parse", "--verify", "refs/aida/provisional/head"])
        .output()
        .unwrap();
    assert!(fetched.status.success());
    assert!(!clone.join("target").exists());
    assert!(!live.exists() && !links.exists());
}

#[test]
fn story_3148_s5_restart_notice_names_each_service_and_which_needs_a_restart() {
    let notice = crate::dev_provisional::RESTART_NOTICE;
    for part in [
        "Moves to the new binary by itself, do not stop it:",
        "script deputy (`aida deputy shell run`): when it is idle, never during a job",
        "review-watch and auto-train workers: when their current work ends",
        "`aida advisor loops status`",
        "`aida advisor loops train-status`",
        "Keeps the old binary until you restart it",
        "command deputy (`aida deputy`): stop it with Ctrl-C when no job runs",
        "relay controllers: stop and launch again",
        "\"Review-watch service recovery\" in docs/cli/06-roles-sessions.md",
    ] {
        assert!(notice.contains(part), "missing {part:?} in {notice}");
    }
    assert!(!notice.contains("nothing was restarted"), "{notice}");
    let (moves, keeps) = notice.split_once("Keeps the old binary").unwrap();
    assert!(moves.contains("script deputy") && !keeps.contains("script deputy"));
    assert!(!moves.contains("Ctrl-C") && !notice.contains("rebind"));
}

const GREEN_POLICY: &str = "[landing]\npromote_live_binary_from = 'green-main' # required\n";

fn assert_unreadable_policy(why: &str) {
    for part in [
        "the project's landing policy cannot be read",
        "git show failed",
        ".aida/config.toml",
        "live binary stays where it is",
        "aida dev build --no-promote",
    ] {
        assert!(why.contains(part), "missing {part:?} in {why}");
    }
    assert!(!why.contains("not green"), "{why}");
}

// trace:TASK-HOME-2161 | ai:codex
#[test]
fn task_2161_real_promote_from_refuses_missing_blob() {
    let f = fixture();
    crate::trusted_config::task_2161_commit_policy(&f.layout.repo, GREEN_POLICY)();
    let err = RealSteps.promote_from(&f.layout.repo).unwrap_err();
    assert_unreadable_policy(&err.to_string());
}

#[test]
fn task_2161_real_green_main_refuses_missing_blob() {
    let f = fixture();
    crate::trusted_config::task_2161_commit_policy(&f.layout.repo, GREEN_POLICY)();
    let why = RealSteps
        .green_main_refusal(&f.layout.repo, None)
        .unwrap_err();
    assert_unreadable_policy(&why.to_string());
}

#[test]
fn task_2161_pipeline_refuses_before_build_and_cleans_staged_failure() {
    for during_build in [false, true] {
        let f = fixture();
        put_live(&f.layout, "OLD");
        let remove = crate::trusted_config::task_2161_commit_policy(&f.layout.repo, GREEN_POLICY);
        let mut steps = FakeSteps::new(clean_main());
        steps.read_promotion_policy = true;
        if during_build {
            steps.on_build = Some(Box::new(remove));
        } else {
            remove();
        }
        let mut opts = DevBuildOptions::default();
        opts.allow_dirty = true;
        let err = run(&f, &opts, &mut steps).0.unwrap_err();
        assert!(err.is::<PromotionRefused>(), "{err:#}");
        assert_unreadable_policy(&err.to_string());
        assert_eq!(steps.called("build"), during_build);
        assert_eq!(!steps.smoked.is_empty(), during_build);
        assert!(!f.layout.live_dir.join(".incoming").exists());
        for name in LIVE_BINARIES {
            assert_eq!(read(&f.layout.live(name)), format!("OLD-{name}"));
        }
    }
}

// trace:TASK-4364 | ai:claude
#[test]
fn task_4364_failure_of_only_the_first_policy_read_refuses() {
    let f = fixture();
    put_live(&f.layout, "OLD");
    let mut steps = FakeSteps::new(clean_main());
    steps.first_policy_error = Some("git show failed: .aida/config.toml".into());
    let opts = DevBuildOptions::default();
    let err = run(&f, &opts, &mut steps).0.unwrap_err();
    assert!(err.is::<PromotionRefused>(), "{err:#}");
    assert_unreadable_policy(&err.to_string());
    assert!(!steps.called("build"), "{:?}", steps.calls);
    assert_eq!(read(&f.layout.live("aida")), "OLD-aida");
    // The next reads succeed: the same build is promoted.
    let outcome = run(&f, &opts, &mut steps).0.unwrap();
    assert_eq!(outcome, BuildOutcome::Promoted);
}

#[test]
fn task_2161_unreadable_policy_allows_build_only_provisional_and_rollback() {
    let f = fixture();
    put_live(&f.layout, "OLD");
    crate::trusted_config::task_2161_commit_policy(&f.layout.repo, GREEN_POLICY)();
    for (state, no_promote) in [(clean_main(), true), (provisional_checkout(), false)] {
        let mut steps = FakeSteps::new(state);
        steps.read_promotion_policy = true;
        let mut opts = DevBuildOptions::default();
        opts.no_promote = no_promote;
        let (result, out) = run(&f, &opts, &mut steps);
        assert!(matches!(result.unwrap(), BuildOutcome::BuiltOnly(_)));
        assert!(!steps.called("promote_from"));
        assert!(!out.contains("landing policy"), "{out}");
    }
    let mut steps = FakeSteps::new(provisional_checkout());
    steps.read_promotion_policy = true;
    steps.staged_sha = Some("abc1234567".into());
    let (result, out) = run_provisional(&f, &mut steps);
    assert_eq!(result.unwrap(), BuildOutcome::Promoted, "{out}");
    let warning = "warning: the project's landing policy cannot be read";
    assert_eq!(out.matches(warning).count(), 1, "{out}");
    assert!(out.contains("git show failed"), "{out}");
    run_dev_rollback(&f.layout, false, true, &mut steps, &mut Vec::new()).unwrap();
    for name in LIVE_BINARIES {
        assert_eq!(read(&f.layout.live(name)), format!("OLD-{name}"));
    }
}

#[test]
fn task_2161_absent_and_malformed_config_keep_clean_main() {
    use crate::landing_policy::PromoteFrom::CleanMain;
    let absent = fixture();
    crate::test_git::commit_fixture(&absent.layout.repo);
    let malformed = fixture();
    let repo = &malformed.layout.repo;
    let _remove = crate::trusted_config::task_2161_commit_policy(repo, "[landing");
    for repo in [&absent.layout.repo, repo] {
        assert_eq!(RealSteps.promote_from(repo).unwrap(), CleanMain);
    }
}

// --- STORY-3962: the retired aida-server ------------------------------------------
// trace:STORY-3962 | ai:claude

/// Two generations from before the inventory: only `aida` and `aida-server`.
fn legacy_server_pairs(f: &Fixture) {
    for (dir, tag) in [(f.layout.live_dir.clone(), "A"), (f.layout.prev_dir(), "B")] {
        for n in ["aida", "aida-server"] {
            write(&dir.join(n), &format!("{tag}-{n}"));
        }
    }
}

#[test]
fn story_3962_interrupted_legacy_rollback_keeps_the_retired_server() {
    let f = fixture();
    legacy_server_pairs(&f);
    let mut total = 0;
    rollback_with_steps(&f.layout, &mut |_| {
        total += 1;
        Ok(())
    })
    .unwrap();
    assert!(total > 0);
    for crash_at in 1..=total {
        let f = fixture();
        legacy_server_pairs(&f);
        let mut seen = 0;
        let r = rollback_with_steps(&f.layout, &mut |_| {
            seen += 1;
            if seen == crash_at {
                bail!("simulated crash")
            }
            Ok(())
        });
        assert!(r.is_err(), "crash after step {crash_at}");
        recover(&f);
        for n in ["aida", "aida-server"] {
            let mut both = [read(&f.layout.live(n)), read(&f.layout.prev(n))];
            both.sort();
            let ctx = format!("crash after step {crash_at} of {total}: {n}");
            assert_eq!(both, [format!("A-{n}"), format!("B-{n}")], "{ctx}");
        }
        rollback(&f.layout).unwrap();
    }
}

/// The old installed `aida-server` link points at a file in target/agent.
fn server_link_into_target(layout: &DevLayout) {
    write(&layout.built("aida-server"), "OLD-aida-server");
    fs::create_dir_all(&layout.link_dir).unwrap();
    std::os::unix::fs::symlink(layout.built("aida-server"), layout.link("aida-server")).unwrap();
}

fn full_clean() -> DevBuildOptions {
    DevBuildOptions {
        clean: Some(DevCleanMode::Full),
        ..Default::default()
    }
}

#[test]
fn story_3962_clean_full_refuses_for_the_old_server_link_alone() {
    let f = fixture();
    server_link_into_target(&f.layout);
    let mut steps = FakeSteps::new(clean_main());
    let err = format!("{:#}", run(&f, &full_clean(), &mut steps).0.unwrap_err());
    let link = f.layout.link("aida-server").display().to_string();
    assert!(
        err.contains("refusing --clean=full") && err.contains(&link),
        "{err}"
    );
    assert!(err.contains("AIDA no longer builds aida-server"), "{err}");
    assert!(
        !err.contains("Run `aida dev build --install-links` first"),
        "{err}"
    );
    assert!(!steps.called("clean_full") && !steps.called("build"));
    assert_eq!(read(&f.layout.built("aida-server")), "OLD-aida-server");
}

#[test]
fn story_3962_plain_build_does_not_warn_about_the_old_server_link() {
    let f = fixture();
    server_link_into_target(&f.layout);
    let mut steps = FakeSteps::new(clean_main());
    let (r, out) = run(&f, &DevBuildOptions::default(), &mut steps);
    r.unwrap();
    assert!(steps.called("build"));
    assert!(
        !out.contains("lives in this build's target dir") && !out.contains("aida-server"),
        "{out}"
    );
}

#[test]
fn story_3962_clean_full_names_both_when_both_links_are_in_target() {
    let f = fixture();
    link_into_target(&f.layout);
    server_link_into_target(&f.layout);
    let mut steps = FakeSteps::new(clean_main());
    let err = format!("{:#}", run(&f, &full_clean(), &mut steps).0.unwrap_err());
    assert!(
        err.contains("Run `aida dev build --install-links` first"),
        "{err}"
    );
    assert!(err.contains("AIDA no longer builds aida-server"), "{err}");
    assert!(
        err.contains(&f.layout.link("aida-server").display().to_string()),
        "{err}"
    );
    assert!(!steps.called("clean_full"));
}
