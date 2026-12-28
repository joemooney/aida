//! STORY-1690: the merge train. Builder fixtures use a real git repository;
//! the drive engine runs against scripted rails; the regression demo runs the
//! #2599/#2597 shape (a whole-repo guard plus an offender, each green alone)
//! through the dry-run rails and shows main never goes red.
// trace:STORY-1690 | ai:claude

// trace:BUG-2017 | ai:codex — explicit positive global-ID fixture.
use super::*;
use std::path::Path;

// trace:TASK-3789 | ai:codex
#[test]
fn train_progress_prefixes_local_wall_clock_time() {
    let line = train_progress(format_args!("train PR #{} is green", 901));
    let pattern =
        regex::Regex::new(r"^  ([0-1][0-9]|2[0-3]):[0-5][0-9]:[0-5][0-9] train PR #901 is green$")
            .unwrap();
    assert!(pattern.is_match(&line), "unexpected progress line: {line}");
}

// trace:BUG-2584 | ai:claude
#[test]
fn final_gate_phase_line_names_the_phase_its_duration_and_store_reads() {
    let quiet = final_gate_phase_line(
        "recheck: member #3924 gate",
        std::time::Duration::from_millis(41_250),
        0,
        std::time::Duration::ZERO,
    );
    let pattern = regex::Regex::new(
        r"^  \d\d:\d\d:\d\d final gate: recheck: member #3924 gate took 41\.[23]s$",
    )
    .unwrap();
    assert!(pattern.is_match(&quiet), "unexpected phase line: {quiet}");

    let one = final_gate_phase_line(
        "fetch main",
        std::time::Duration::from_secs(2),
        1,
        std::time::Duration::from_millis(800),
    );
    assert!(
        one.ends_with("final gate: fetch main took 2.0s (1 store read, 0.8s)"),
        "{one}"
    );
    let many = final_gate_phase_line(
        "proof: member #7 evidence",
        std::time::Duration::from_secs(9),
        7,
        std::time::Duration::from_millis(5_600),
    );
    assert!(
        many.ends_with("proof: member #7 evidence took 9.0s (7 store reads, 5.6s)"),
        "{many}"
    );
}

// trace:BUG-2584 | ai:claude
#[test]
fn final_gate_phase_counts_the_store_reads_made_inside_it() {
    let dir = tempfile::tempdir().unwrap();
    let before = crate::gate::dispatch_deps::store_load_totals();
    let value = final_gate_phase("test phase", || {
        // No store is reachable from an empty directory; the read still counts.
        assert!(crate::load_store_for_lookup(dir.path()).is_none());
        7
    });
    assert_eq!(value, 7);
    let after = crate::gate::dispatch_deps::store_load_totals();
    assert!(after.0 > before.0, "{before:?} -> {after:?}");
    assert!(after.1 >= before.1);
}

fn git(repo: &Path, args: &[&str]) -> String {
    let out = crate::test_git::git_command()
        .arg("-C")
        .arg(repo)
        .args(args)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "git {args:?} failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

fn write(repo: &Path, file: &str, body: &str) {
    let path = repo.join(file);
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).unwrap();
    }
    std::fs::write(path, body).unwrap();
}

fn commit(repo: &Path, msg: &str) -> String {
    git(repo, &["add", "-A"]);
    git(repo, &["commit", "--quiet", "-m", msg]);
    git(repo, &["rev-parse", "HEAD"])
}

fn lines(n: usize) -> String {
    (1..=n).map(|i| format!("line {i}\n")).collect()
}

fn set_line(repo: &Path, file: &str, n: usize, text: &str) {
    let body = std::fs::read_to_string(repo.join(file)).unwrap();
    let mut ls: Vec<String> = body.lines().map(str::to_string).collect();
    ls[n - 1] = text.to_string();
    write(repo, file, &(ls.join("\n") + "\n"));
}

/// A repo whose `main` holds `f.txt` (20 lines).
fn repo() -> tempfile::TempDir {
    let tmp = tempfile::tempdir().unwrap();
    let r = tmp.path();
    git(r, &["init", "--quiet", "-b", "main"]);
    git(r, &["config", "user.email", "train@example.com"]);
    git(r, &["config", "user.name", "Train Test"]);
    git(r, &["config", "commit.gpgsign", "false"]);
    write(r, "f.txt", &lines(20));
    commit(r, "base");
    tmp
}

/// Branch `name` off main, apply `edit`, commit; back on main. Returns head.
fn pr_branch(r: &Path, name: &str, edit: impl FnOnce(&Path)) -> String {
    git(r, &["checkout", "--quiet", "-b", name, "main"]);
    edit(r);
    let head = commit(r, &format!("work on {name}"));
    git(r, &["checkout", "--quiet", "main"]);
    head
}

fn member(pr: u64, head: &str, subject: &str) -> Member {
    Member {
        coverage_baseline: None,
        gate_audit: None,
        cover: None,
        pr,
        head: head.to_string(),
        subject: subject.to_string(),
        body: format!("* {subject}"),
        release: None,
    }
}

/// BUG-2214: the cover a fake gate hands a held member.
fn fake_cover() -> crate::gate::mandate_ship::MandateCover {
    crate::gate::mandate_ship::MandateCover {
        gate_match: None,
        issued_supervised: false,
        supervised_by_mode: false,
        checked_hold: None,
        checked_head: None,
        id: "6f1c1d6e-0000-4000-8000-00000000fake".into(),
        principal: "joe".into(),
    }
}

#[test]
fn build_stacks_one_car_per_member_with_the_ship_subject_and_a_patch_id_proof() {
    let tmp = repo();
    let r = tmp.path();
    let a = pr_branch(r, "a", |r| write(r, "a.txt", "a\n"));
    let b = pr_branch(r, "b", |r| set_line(r, "f.txt", 3, "b was here"));
    let built = build(
        r,
        "main",
        &[
            member(11, &a, "feat: a (TASK-1)"),
            member(12, &b, "fix: b (BUG-2)"),
        ],
    )
    .unwrap();
    assert!(built.dropped.is_empty(), "{:?}", built.dropped);
    assert_eq!(built.cars.len(), 2);
    assert_eq!(built.base, git(r, &["rev-parse", "main"]));
    assert_eq!(built.tip, built.cars[1].commit);
    // One commit per member, oldest first, each subject ending in (#N).
    let log = git(
        r,
        &[
            "log",
            "--format=%s",
            &format!("{}..{}", built.base, built.tip),
        ],
    );
    assert_eq!(log, "fix: b (BUG-2) (#12)\nfeat: a (TASK-1) (#11)");
    let msg = git(r, &["log", "-1", "--format=%B", &built.cars[0].commit]);
    assert!(
        msg.contains(&format!("Aida-Train-Member: #11 at {a}")),
        "{msg}"
    );
    // The tip carries both changes.
    assert_eq!(git(r, &["show", &format!("{}:a.txt", built.tip)]), "a");
    assert!(git(r, &["show", &format!("{}:f.txt", built.tip)]).contains("b was here"));
    // Each car's patch-id is the member's own approved diff.
    for (car, head) in built.cars.iter().zip([&a, &b]) {
        let fork = git(r, &["merge-base", "main", head]);
        let want = crate::gate::review_carryover::patch_id(r, &fork, head).unwrap();
        assert_eq!(car.patch_id, want);
    }
    // Main itself never moved.
    assert_eq!(git(r, &["rev-parse", "main"]), built.base);
}

#[test]
fn build_drops_a_member_that_conflicts_with_an_earlier_one_and_keeps_the_rest() {
    let tmp = repo();
    let r = tmp.path();
    let a = pr_branch(r, "a", |r| set_line(r, "f.txt", 5, "a's line 5"));
    let b = pr_branch(r, "b", |r| set_line(r, "f.txt", 5, "b's line 5"));
    let c = pr_branch(r, "c", |r| write(r, "c.txt", "c\n"));
    let built = build(
        r,
        "main",
        &[member(1, &a, "a"), member(2, &b, "b"), member(3, &c, "c")],
    )
    .unwrap();
    assert_eq!(
        built.cars.iter().map(|c| c.member.pr).collect::<Vec<_>>(),
        vec![1, 3]
    );
    assert_eq!(built.dropped.len(), 1);
    assert_eq!(built.dropped[0].pr, 2);
    assert!(
        built.dropped[0].reason.contains("conflicts"),
        "{:?}",
        built.dropped
    );
}

#[test]
fn build_drops_a_member_whose_diff_changes_when_stacked_even_without_a_conflict() {
    // a edits line 5, b edits line 7: git merges them cleanly, but b's
    // context now differs, so the reviewed diff is not what would land.
    let tmp = repo();
    let r = tmp.path();
    let a = pr_branch(r, "a", |r| set_line(r, "f.txt", 5, "a's line 5"));
    let b = pr_branch(r, "b", |r| set_line(r, "f.txt", 7, "b's line 7"));
    let built = build(r, "main", &[member(1, &a, "a"), member(2, &b, "b")]).unwrap();
    assert_eq!(built.cars.len(), 1);
    assert_eq!(built.dropped[0].pr, 2);
    assert!(
        built.dropped[0].reason.contains("patch-id"),
        "{:?}",
        built.dropped
    );
    // The routing keys on this prefix. trace:BUG-2777 | ai:claude
    assert!(built.dropped[0].reason.starts_with(STACKED_DRIFT));
}

/// A scripted [`DriftRouter`]: authority holds for the first `grants` checks.
// trace:BUG-2777 | ai:claude
#[derive(Default)]
struct FakeRouter {
    grants: usize,
    checks: usize,
    updates: Vec<(u64, String)>,
    requeued: Vec<u64>,
    induced: Option<String>,
}

impl DriftRouter for FakeRouter {
    fn member_induced(&mut self, _: &str) -> Option<String> {
        self.induced.clone()
    }
    fn authority(&mut self) -> std::result::Result<(), String> {
        self.checks += 1;
        if self.checks > self.grants {
            return Err("the dispatch lease expired".into());
        }
        Ok(())
    }
    fn update_branch(&mut self, pr: u64, head: &str) -> Result<()> {
        self.updates.push((pr, head.to_string()));
        Ok(())
    }
    fn requeue_review(&mut self, pr: u64) -> String {
        self.requeued.push(pr);
        "review story filed".into()
    }
    fn escalate(&mut self, _: u64, _: &str, _: &str, _: &str) -> Result<()> {
        panic!("a clean update never escalates")
    }
}

/// BUG-2777 AC1(a): the train's drift ejection, as `build` reports it, is
/// routed under authority and recorded as a typed row at the ejected head;
/// each PR once across sub-trains; without authority the forge is never
/// touched but the hold is still written.
// trace:BUG-2777 | ai:claude
#[test]
fn bug2777_train_routes_and_records_a_drift_ejection_only_under_authority() {
    let tmp = repo();
    let r = tmp.path();
    let a = pr_branch(r, "a", |r| set_line(r, "f.txt", 5, "a's line 5"));
    let b = pr_branch(r, "b", |r| set_line(r, "f.txt", 7, "b's line 7"));
    let members = [member(1, &a, "a"), member(2, &b, "b")];
    let built = build(r, "main", &members).unwrap();
    let heads: Vec<(u64, String)> = members.iter().map(|m| (m.pr, m.head.clone())).collect();
    // Two sub-trains both ejected #2, and one ejection is not drift.
    let mut ejected = built.dropped.clone();
    ejected.extend(built.dropped.clone());
    ejected.push(Ejected {
        pr: 1,
        reason: "CI is red with this PR alone on top of main (x)".into(),
    });
    let state = tempfile::tempdir().unwrap();
    let mut router = FakeRouter {
        grants: 1,
        ..FakeRouter::default()
    };
    let mut warnings = Vec::new();
    route_drift_ejections(state.path(), &ejected, &heads, &mut router, &mut warnings);
    assert_eq!(
        router.updates,
        vec![(2, b.clone())],
        "routed once, at the ejected head"
    );
    assert_eq!(router.requeued, vec![2]);
    assert_eq!(router.checks, 1, "deduped before the authority check");
    assert!(warnings.is_empty(), "{warnings:?}");
    let why = culprit::drift_hold(state.path(), 2, &b).expect("typed drift row at the head");
    assert!(why.contains("routed: branch update"), "{why}");
    assert_eq!(
        culprit::drift(state.path(), 1, &a),
        None,
        "a red is not routed"
    );

    // Authority lost: the branch update is refused, the hold still written.
    let state = tempfile::tempdir().unwrap();
    let mut router = FakeRouter::default();
    let mut warnings = Vec::new();
    route_drift_ejections(state.path(), &ejected, &heads, &mut router, &mut warnings);
    assert!(
        router.updates.is_empty(),
        "no forge mutation without authority"
    );
    assert!(router.requeued.is_empty());
    assert_eq!(warnings, ["#2 not routed: the dispatch lease expired"]);
    let why = culprit::drift_hold(state.path(), 2, &b).expect("held without authority");
    assert!(
        why.contains("routed: not routed: the dispatch lease expired"),
        "{why}"
    );
}

/// BUG-2777 (advisor ruling 2): drift from an earlier train member, the branch
/// already containing main, is re-queued for the next train: no branch update,
/// no re-review, no escalation, no hold. A branch behind main is not.
// trace:BUG-2777 | ai:claude
#[test]
fn bug2777_member_induced_drift_requeues_without_update_review_or_hold() {
    let tmp = repo();
    let r = tmp.path();
    let main = git(r, &["rev-parse", "main"]);
    let a = pr_branch(r, "a", |r| set_line(r, "f.txt", 5, "a's line 5"));
    let b = pr_branch(r, "b", |r| set_line(r, "f.txt", 7, "b's line 7"));
    let members = [member(1, &a, "a"), member(2, &b, "b")];
    let built = build(r, "main", &members).unwrap();
    assert!(built.dropped[0].reason.starts_with(STACKED_DRIFT));
    let own = crate::gate::review_carryover::patch_id(r, &main, &b).unwrap();
    assert_eq!(member_induced_drift(r, &main, &b), Some(own.clone()));
    write(r, "g.txt", "main moved\n");
    let moved = commit(r, "main moves");
    assert_eq!(member_induced_drift(r, &moved, &b), None, "behind main");

    let heads: Vec<(u64, String)> = members.iter().map(|m| (m.pr, m.head.clone())).collect();
    let state = tempfile::tempdir().unwrap();
    let mut router = FakeRouter {
        grants: 1,
        induced: Some(own),
        ..FakeRouter::default()
    };
    let mut warnings = Vec::new();
    route_drift_ejections(
        state.path(),
        &built.dropped,
        &heads,
        &mut router,
        &mut warnings,
    );
    assert!(router.updates.is_empty(), "update-branch is a no-op here");
    assert!(
        router.requeued.is_empty(),
        "own diff unchanged: no re-review"
    );
    assert_eq!(
        router.checks, 0,
        "no forge mutation, so no authority needed"
    );
    assert!(warnings.is_empty(), "{warnings:?}");
    assert_eq!(
        culprit::drift_hold(state.path(), 2, &b),
        None,
        "re-queued for the next train"
    );
}

/// BUG-2777 r2: the live router refuses once the train lost its dispatch
/// authority: the hold names the reason and the forge is never called, for
/// every PR in the loop (the abort is cached). trace:BUG-2777 | ai:claude
#[test]
fn bug2777_live_router_holds_without_dispatch_authority() {
    let tmp = repo();
    let r = tmp.path();
    let b = pr_branch(r, "b", |r| set_line(r, "f.txt", 7, "b's line 7"));
    let c = pr_branch(r, "c", |r| set_line(r, "f.txt", 9, "c's line 9"));
    write(r, "g.txt", "main moved\n");
    let main = commit(r, "main moves");
    let bin = tempfile::tempdir().unwrap();
    let gh = bin.path().join("gh");
    crate::test_exec::write_executable(&gh, "#!/bin/sh\ntouch \"$0.called\"\nexit 1\n");
    let _env = crate::test_env::EnvVarsGuard::set(&[("AIDA_TEST_GH_BINARY", gh.to_str().unwrap())]);
    let forge = crate::forge::forge_for_kind(r, crate::forge::ForgeKind::GitHub);
    let mut ports = LiveTrainForge {
        project_root: r.into(),
        main_worktree: r.into(),
        base: "main".into(),
        forge: forge.as_ref(),
        named: true,
        dispatch_ctx: None,
        dispatch_abort: None,
    };
    let mut abort = Some("lease expired".to_string());
    let mut router = LiveDriftRouter {
        ports: &mut ports,
        abort: &mut abort,
        main: &main,
    };
    let drift = |pr| Ejected {
        pr,
        reason: format!("{STACKED_DRIFT} on main"),
    };
    let heads = [(2, b.clone()), (3, c.clone())];
    let state = tempfile::tempdir().unwrap();
    let mut warnings = Vec::new();
    route_drift_ejections(
        state.path(),
        &[drift(2), drift(3)],
        &heads,
        &mut router,
        &mut warnings,
    );
    assert!(!bin.path().join("gh.called").exists(), "no branch update");
    assert_eq!(
        warnings,
        [
            "#2 not routed: lease expired",
            "#3 not routed: lease expired"
        ]
    );
    for (pr, head) in &heads {
        let why = culprit::drift_hold(state.path(), *pr, head).expect("held");
        assert!(why.contains("routed: not routed: lease expired"), "{why}");
    }
    assert_eq!(abort.as_deref(), Some("lease expired"));
}

/// BUG-2777 AC2: a drifted head is refused even when named, with the route;
/// a new head rides.
// trace:BUG-2777 | ai:claude
#[test]
fn bug2777_a_drifted_head_is_refused_even_when_named() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    culprit::record_drift(root, 4464, "aaaa1111", None, "conflict repair").unwrap();
    for (prs, all_ready) in [(&[4464u64][..], false), (&[][..], true)] {
        let opts = TrainOptions {
            prs,
            all_ready,
            dry_run: false,
            local_ci: None,
            max: 10,
            no_pull: true,
        };
        let why = culprit_admission(root, &opts, &member(4464, "aaaa1111", "s"))
            .unwrap()
            .expect("the drifted head is refused");
        assert!(
            why.contains("stacked-diff drift") && why.ends_with("routed: conflict repair"),
            "{why}"
        );
        let moved = culprit_admission(root, &opts, &member(4464, "bbbb2222", "s")).unwrap();
        assert_eq!(moved, None, "a new head is admitted");
    }
    assert!(
        culprit::drift_hold(root, 4464, "aaaa1111").is_some(),
        "naming cleared nothing"
    );
}

/// BUG-2777 AC1: a mergeable drifted PR is updated and re-queued for review;
/// a conflicting one is routed to conflict repair through the advisor.
// trace:BUG-2777 | ai:claude
#[test]
fn bug2777_drift_routes_to_update_and_review_or_conflict_repair() {
    let mut queued = false;
    let route = route_drift(
        4464,
        "aaaa1111bbbb",
        || Ok(()),
        || {
            queued = true;
            "review story filed".into()
        },
        |_, _| panic!("a clean update never escalates"),
    );
    assert!(queued, "re-review queued in the same pass");
    assert!(
        route.contains("review story filed")
            && route.contains("patch-id-identical approval carries"),
        "{route}"
    );
    let mut asked = None;
    let route = route_drift(
        4464,
        "aaaa1111bbbb",
        || anyhow::bail!("merge conflict"),
        || panic!("a refused update queues no review"),
        |subject, body| {
            asked = Some((subject.to_string(), body.to_string()));
            Ok(())
        },
    );
    assert!(
        route.contains("conflict repair") && route.ends_with("the advisor was asked"),
        "{route}"
    );
    let (subject, body) = asked.expect("conflict repair is escalated");
    assert!(
        subject.contains("#4464") && body.contains("will not retry this head"),
        "{body}"
    );
    let failed = route_drift(
        4464,
        "aaaa1111bbbb",
        || anyhow::bail!("x"),
        String::new,
        |_, _| anyhow::bail!("mailbox down"),
    );
    assert!(
        failed.contains("asking the advisor failed (mailbox down)"),
        "{failed}"
    );
}

#[test]
fn build_drops_an_empty_member_and_an_unknown_head() {
    let tmp = repo();
    let r = tmp.path();
    let main = git(r, &["rev-parse", "main"]);
    let built = build(
        r,
        "main",
        &[
            member(1, &main, "nothing"),
            member(2, "0123456789abcdef0123456789abcdef01234567", "gone"),
        ],
    )
    .unwrap();
    assert!(built.cars.is_empty());
    assert_eq!(built.tip, built.base);
    assert_eq!(built.dropped.len(), 2);
    assert!(built.dropped[1].reason.contains("not available"));
}

#[test]
fn build_keeps_a_member_behind_main_when_its_own_diff_is_unchanged() {
    let tmp = repo();
    let r = tmp.path();
    let a = pr_branch(r, "a", |r| set_line(r, "f.txt", 2, "a"));
    // main moves on, far from a's hunk.
    set_line(r, "f.txt", 18, "main moved");
    commit(r, "main moves");
    let built = build(r, "main", &[member(1, &a, "a")]).unwrap();
    assert_eq!(built.cars.len(), 1, "{:?}", built.dropped);
    let f = git(r, &["show", &format!("{}:f.txt", built.tip)]);
    assert!(f.contains("main moved") && f.contains("\na\n"), "{f}");
}

#[test]
fn members_line_round_trips_and_malformed_lines_fail_closed() {
    let cars = vec![
        Car {
            member: member(2599, "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa", "x"),
            commit: String::new(),
            patch_id: String::new(),
            row_merged: Vec::new(),
        },
        Car {
            member: member(2597, "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb", "y"),
            commit: String::new(),
            patch_id: String::new(),
            row_merged: Vec::new(),
        },
    ];
    let line = members_line(&cars);
    let body = format!("Train of two.\n\n{line}\n");
    assert_eq!(
        parse_members_line(&body).unwrap(),
        vec![(2599, "a".repeat(40)), (2597, "b".repeat(40)),]
    );
    assert_eq!(parse_members_line("no members here"), None);
    assert_eq!(parse_members_line(&format!("{MEMBERS_LINE} ")), None);
    assert_eq!(parse_members_line(&format!("{MEMBERS_LINE} 12@zz")), None);
    assert_eq!(
        parse_members_line(&format!("{MEMBERS_LINE} 12@abcdef0,x@abcdef0")),
        None
    );
}

#[test]
fn car_message_appends_the_pr_number_once() {
    let m = member(7, "abc", "feat: x (TASK-1)");
    assert!(car_message(&m).starts_with("feat: x (TASK-1) (#7)\n\n* feat: x"));
    let m = member(7, "abc", "feat: x (TASK-1) (#7)");
    assert!(car_message(&m).starts_with("feat: x (TASK-1) (#7)\n"));
}

// ───────────────────────────── drive engine ─────────────────────────────

/// Scripted rails: a set of "bad" PRs makes any train containing one red;
/// `flaky_first` makes the very first test red regardless; landing appends
/// to a simulated main. No git.
#[derive(Default)]
struct Script {
    bad: Vec<u64>,
    flaky_first: bool,
    /// The next N tested trains end with no test result.
    infra_runs: usize,
    infra_reason: Option<String>,
    stale_once: bool,
    refuse_at_land: Vec<u64>,
    main: u64,
    tested: Vec<Vec<u64>>,
    landed: Vec<Vec<u64>>,
    told: Vec<u64>,
    /// A drain is active once this many trains have been tested.
    drain_after: Option<usize>,
    /// (PR, new head): the PR's live head once any train has been tested.
    // trace:TASK-3913 | ai:claude
    moved: Vec<(u64, String)>,
    /// Every built train, as `test` saw it (train bodies render from it).
    built: Vec<Built>,
}

fn prs(ms: &[Member]) -> Vec<u64> {
    ms.iter().map(|m| m.pr).collect()
}

impl Rails for Script {
    fn main_tip(&mut self) -> Result<String> {
        Ok(format!("main{}", self.main))
    }
    fn build(&mut self, base: &str, members: &[Member]) -> Result<Built> {
        Ok(Built {
            base: base.to_string(),
            tip: format!("{base}+{:?}", prs(members)),
            cars: members
                .iter()
                .map(|m| Car {
                    member: m.clone(),
                    commit: format!("c{}", m.pr),
                    patch_id: String::new(),
                    row_merged: Vec::new(),
                })
                .collect(),
            dropped: Vec::new(),
            regen: None,
            regen_refused: None,
        })
    }
    fn test(&mut self, trains: &[Built]) -> Result<Vec<CiVerdict>> {
        Ok(trains
            .iter()
            .map(|t| {
                let ids = prs(&t.members());
                self.tested.push(ids.clone());
                self.built.push(t.clone());
                if self.infra_runs > 0 {
                    self.infra_runs -= 1;
                    return CiVerdict::InfraRed(
                        self.infra_reason
                            .clone()
                            .unwrap_or_else(|| "cancelled".into()),
                    );
                }
                if std::mem::take(&mut self.flaky_first) || ids.iter().any(|p| self.bad.contains(p))
                {
                    CiVerdict::Red("run".into())
                } else {
                    CiVerdict::Green
                }
            })
            .collect())
    }
    fn land(&mut self, train: &Built) -> Result<Landing> {
        if std::mem::take(&mut self.stale_once) {
            self.main += 1;
            return Ok(Landing::Stale);
        }
        let refused: Vec<Ejected> = train
            .members()
            .iter()
            .filter(|m| self.refuse_at_land.contains(&m.pr))
            .map(|m| Ejected {
                pr: m.pr,
                reason: "a hold appeared".into(),
            })
            .collect();
        if !refused.is_empty() {
            self.refuse_at_land.clear();
            return Ok(Landing::Refused(refused));
        }
        if train.base != format!("main{}", self.main) {
            return Ok(Landing::Stale);
        }
        self.main += 1;
        self.landed.push(prs(&train.members()));
        Ok(Landing::Landed(format!("main{}", self.main)))
    }
    fn ejected(&mut self, e: &Ejected) {
        self.told.push(e.pr);
    }
    fn drained(&mut self) -> Option<String> {
        let drained = self.drain_after.is_some_and(|n| self.tested.len() >= n);
        drained.then(|| "advisor loops drained by joe".into())
    }
    fn train_id(&self, train: &Built) -> Option<u64> {
        Some(9000 + train.cars.len() as u64)
    }
    fn member_head(&mut self, pr: u64) -> Option<String> {
        let moved = self.moved.iter().find(|(p, _)| *p == pr);
        let now = moved
            .filter(|_| !self.tested.is_empty())
            .map(|(_, h)| h.clone());
        now.or_else(|| Some(ms(&[pr])[0].head.clone()))
    }
}

/// TASK-3913 AC1-AC3: a member whose head moved after the parent train was
/// built is dropped from the bisect half as superseded, named in the half's
/// train body, and never tested; the remaining members are still tested.
// trace:TASK-3913 | ai:claude
#[test]
fn task3913_a_bisect_half_drops_a_member_whose_head_moved() {
    let new_head = "cd340a59".repeat(5);
    let mut rails = Script {
        bad: vec![2],
        moved: vec![(2, new_head.clone())],
        ..Script::default()
    };
    let out = drive(&mut rails, ms(&[1, 2, 3, 4])).unwrap();
    assert_eq!(rails.tested[0], vec![1, 2, 3, 4]);
    assert!(
        rails.tested[1..].iter().all(|t| !t.contains(&2)),
        "the superseded head is never re-tested: {:?}",
        rails.tested
    );
    // [1] lands first, so [3, 4] goes stale once and is rebuilt.
    assert_eq!(rails.tested[1..3], [vec![1], vec![3, 4]]);
    assert_eq!(rails.landed, vec![vec![1], vec![3, 4]]);
    assert!(out.culprits.is_empty(), "not a culprit: {:?}", out.culprits);
    assert_eq!(prs_of(&out.ejected), vec![2]);
    let old = short(&ms(&[2])[0].head).to_string();
    let reason = &out.ejected[0].reason;
    let named = format!("superseded: head moved {old} → {}", short(&new_head));
    assert!(reason.starts_with(&named), "{reason}");
    assert!(reason.contains("normal admission"), "{reason}");
    assert_eq!(rails.told, vec![2]);
    let half = rails
        .built
        .iter()
        .find(|b| prs(&b.members()) == [1])
        .unwrap();
    let body = train_pr_body(half);
    assert!(body.contains(&format!("#2 {named}")), "{body}");
    // The members line stays last, naming only the tested member.
    assert!(body.ends_with(&format!("\n{}\n", members_line(&half.cars))));
}

/// BUG-2767 AC2: a drain that starts after a red train's CI finished
/// starts neither bisect half; its members wait for a later train.
// trace:BUG-2767 | ai:claude
#[test]
fn bug2767_a_drain_blocks_the_bisect_follow_up_trains() {
    let mut rails = Script {
        bad: vec![2],
        drain_after: Some(1),
        ..Script::default()
    };
    let out = drive(&mut rails, ms(&[1, 2, 3, 4])).unwrap();
    assert_eq!(
        rails.tested,
        vec![vec![1, 2, 3, 4]],
        "no bisect train started"
    );
    assert!(out.landed.is_empty() && out.culprits.is_empty() && out.error.is_none());
    assert_eq!(prs_of(&out.ejected), vec![1, 2, 3, 4]);
    assert!(out.ejected[0]
        .reason
        .contains("no new train starts while advisor loops drained"));
    // With no drain the same red bisects to its culprit, recorded at its head.
    let mut rails = Script {
        bad: vec![2],
        ..Script::default()
    };
    let out = drive(&mut rails, ms(&[1, 2, 3, 4])).unwrap();
    assert!(rails.tested.len() > 1, "bisected");
    assert_eq!(out.culprits.len(), 1, "{:?}", out.culprits);
    let (pr, head, train) = &out.culprits[0];
    assert_eq!((*pr, *train), (2, Some(9001)));
    assert_eq!(head, &ms(&[2])[0].head);
}

/// BUG-2767 AC1: a swept-in culprit is refused at the red head and admitted
/// at a new one; naming it is the operator's recorded clearance.
// trace:BUG-2767 | ai:claude
#[test]
fn bug2767_a_culprit_is_not_readmitted_at_the_same_head() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    culprit::record(root, 4482, "aaaa1111", Some(4609)).unwrap();
    let opts = |prs: &'static [u64], all_ready| TrainOptions {
        prs,
        all_ready,
        dry_run: false,
        local_ci: None,
        max: 10,
        no_pull: true,
    };
    let swept = opts(&[], true);
    let why = culprit_admission(root, &swept, &member(4482, "aaaa1111", "s"))
        .unwrap()
        .expect("same head is refused");
    assert!(
        why.starts_with("held: culprit of train #4609 at aaaa111"),
        "{why}"
    );
    let moved = culprit_admission(root, &swept, &member(4482, "bbbb2222", "s")).unwrap();
    assert_eq!(moved, None, "a new head is re-admitted");
    let named = opts(&[4482], false);
    let cleared = culprit_admission(root, &named, &member(4482, "aaaa1111", "s")).unwrap();
    assert_eq!(cleared, None, "naming the PR clears the hold");
    assert_eq!(
        culprit::hold(root, 4482, "aaaa1111"),
        None,
        "clearance recorded"
    );
}

fn prs_of(ejected: &[Ejected]) -> Vec<u64> {
    let mut prs: Vec<u64> = ejected.iter().map(|e| e.pr).collect();
    prs.sort_unstable();
    prs
}

fn ms(ids: &[u64]) -> Vec<Member> {
    ids.iter().map(|&p| member(p, "h", "s")).collect()
}

#[test]
fn drive_lands_an_all_green_train_in_one_ci_run() {
    let mut s = Script::default();
    let out = drive(&mut s, ms(&[1, 2, 3, 4])).unwrap();
    assert_eq!(out.ci_runs, 1);
    assert_eq!(s.landed, vec![vec![1, 2, 3, 4]]);
    assert!(out.ejected.is_empty());
}

// trace:BUG-2577 | ai:claude
#[test]
fn drive_bisects_a_first_red_without_rerunning_the_same_composition() {
    // Even a red that would have passed on a second attempt is not rerun:
    // the train goes straight to halves.
    let mut s = Script {
        flaky_first: true,
        ..Default::default()
    };
    let out = drive(&mut s, ms(&[1, 2, 3])).unwrap();
    // [1,2,3] red → [1] and [2,3] together; [1] lands, which makes [2,3]
    // stale, so it is rebuilt on the new main and tested again.
    assert_eq!(
        s.tested,
        vec![vec![1, 2, 3], vec![1], vec![2, 3], vec![2, 3]]
    );
    assert_eq!(s.landed, vec![vec![1], vec![2, 3]]);
    assert!(out.ejected.is_empty());
    assert_eq!(out.ci_runs, 4);
}

// trace:BUG-2577 | ai:claude
#[test]
fn drive_splits_a_red_two_member_train_into_exactly_two_sub_trains() {
    let mut s = Script {
        bad: vec![2],
        ..Default::default()
    };
    let out = drive(&mut s, ms(&[1, 2])).unwrap();
    // One red run of [1,2], then exactly the two halves: no second [1,2].
    assert_eq!(s.tested, vec![vec![1, 2], vec![1], vec![2]]);
    assert_eq!(s.landed, vec![vec![1]]);
    assert_eq!(out.ejected.len(), 1);
    assert_eq!(out.ejected[0].pr, 2);
    assert_eq!(out.ci_runs, 3);
}

// trace:BUG-2577 | ai:claude
#[test]
fn drive_reruns_an_infra_red_once_then_lands_the_same_composition() {
    let mut s = Script {
        infra_runs: 1,
        ..Default::default()
    };
    let out = drive(&mut s, ms(&[1, 2])).unwrap();
    assert_eq!(s.tested, vec![vec![1, 2], vec![1, 2]]);
    assert_eq!(s.landed, vec![vec![1, 2]]);
    assert!(out.ejected.is_empty());
    assert_eq!(out.ci_runs, 2);
}

// trace:BUG-2577 | ai:claude
#[test]
fn drive_bisects_after_one_infra_rerun_whatever_the_second_red_is() {
    // Infra red, then a test red: one rerun, then the halves.
    let mut s = Script {
        infra_runs: 1,
        bad: vec![2],
        ..Default::default()
    };
    let out = drive(&mut s, ms(&[1, 2])).unwrap();
    assert_eq!(s.tested, vec![vec![1, 2], vec![1, 2], vec![1], vec![2]]);
    assert_eq!(s.landed, vec![vec![1]]);
    assert_eq!(out.ejected.len(), 1);
    assert_eq!(out.ejected[0].pr, 2);

    // Two infra reds in a row: still exactly one rerun before the halves.
    let mut s = Script {
        infra_runs: 2,
        ..Default::default()
    };
    let out = drive(&mut s, ms(&[1, 2])).unwrap();
    assert_eq!(s.tested[..4], [vec![1, 2], vec![1, 2], vec![1], vec![2]]);
    assert!(out.ejected.is_empty());
    assert_eq!(s.landed.concat(), vec![1, 2]);
}

// trace:BUG-2577 | ai:claude
#[test]
fn drive_ejects_a_lone_member_after_one_infra_rerun() {
    let mut s = Script {
        infra_runs: 2,
        ..Default::default()
    };
    let out = drive(&mut s, ms(&[7])).unwrap();
    assert_eq!(s.tested, vec![vec![7], vec![7]]);
    assert!(s.landed.is_empty());
    assert_eq!(out.ejected.len(), 1);
    assert_eq!(out.ejected[0].pr, 7);
    assert!(
        out.ejected[0]
            .reason
            .contains("no test result after one rerun"),
        "{}",
        out.ejected[0].reason
    );
    assert_eq!(out.ci_runs, 2);
}

// trace:BUG-2577 | ai:claude
#[test]
fn drive_ejects_a_lone_test_red_member_after_one_ci_run() {
    let mut s = Script {
        bad: vec![7],
        ..Default::default()
    };
    let out = drive(&mut s, ms(&[7])).unwrap();
    assert_eq!(s.tested, vec![vec![7]]);
    assert_eq!(out.ejected.len(), 1);
    assert_eq!(out.ci_runs, 1);
}

#[test]
fn drive_bisects_a_red_train_and_ejects_only_the_bad_member() {
    let mut s = Script {
        bad: vec![3],
        ..Default::default()
    };
    let out = drive(&mut s, ms(&[1, 2, 3, 4])).unwrap();
    // full, then halves [1,2] and [3,4] in parallel (no rerun of the full
    // train); [1,2] lands, [3,4] is red and splits; [3] is ejected, [4] lands.
    assert_eq!(s.tested[0], vec![1, 2, 3, 4]);
    assert_eq!(s.tested[1..3], [vec![1, 2], vec![3, 4]]);
    assert_eq!(s.tested[3..], [vec![3], vec![4]]);
    assert_eq!(s.landed, vec![vec![1, 2], vec![4]]);
    assert_eq!(out.ejected.len(), 1);
    assert_eq!(out.ejected[0].pr, 3);
    assert!(out.ejected[0].reason.contains("CI is red"));
    assert_eq!(s.told, vec![3]);
}

/// Rails whose CI is red exactly when PRs 1 and 4 ride together (a
/// semantic conflict between them).
struct Pair(Script);

impl Rails for Pair {
    fn main_tip(&mut self) -> Result<String> {
        self.0.main_tip()
    }
    fn build(&mut self, b: &str, m: &[Member]) -> Result<Built> {
        self.0.build(b, m)
    }
    fn test(&mut self, trains: &[Built]) -> Result<Vec<CiVerdict>> {
        Ok(trains
            .iter()
            .map(|t| {
                let ids = prs(&t.members());
                self.0.tested.push(ids.clone());
                if ids.contains(&1) && ids.contains(&4) {
                    CiVerdict::Red("pair".into())
                } else {
                    CiVerdict::Green
                }
            })
            .collect())
    }
    fn land(&mut self, t: &Built) -> Result<Landing> {
        self.0.land(t)
    }
}

#[test]
fn drive_retests_a_green_sibling_after_the_other_half_lands() {
    // Both halves are green in the same wave. The first lands, which makes
    // the second's base stale: it is rebuilt on the new main and tested
    // again, so main only ever receives a combination CI has seen.
    let mut p = Pair(Script::default());
    let out = drive(&mut p, ms(&[1, 2, 3, 4])).unwrap();
    let s = p.0;
    assert_eq!(
        s.tested,
        vec![vec![1, 2, 3, 4], vec![1, 2], vec![3, 4], vec![3, 4],]
    );
    assert_eq!(s.landed, vec![vec![1, 2], vec![3, 4]]);
    assert!(out.ejected.is_empty());
    assert_eq!(out.ci_runs, 4);
}

#[test]
fn drive_rebuilds_a_stale_train_and_drops_members_refused_at_land() {
    let mut s = Script {
        stale_once: true,
        refuse_at_land: vec![2],
        ..Default::default()
    };
    let out = drive(&mut s, ms(&[1, 2, 3])).unwrap();
    // stale → rebuilt and retested; then 2 refused → [1,3] rebuilt, landed.
    assert_eq!(s.tested, vec![vec![1, 2, 3], vec![1, 2, 3], vec![1, 3]]);
    assert_eq!(s.landed, vec![vec![1, 3]]);
    assert_eq!(out.ejected.len(), 1);
    assert_eq!(out.ejected[0].pr, 2);
}

#[test]
fn drive_ejects_a_red_one_member_train_after_one_ci_run() {
    // trace:BUG-2577 | ai:claude
    let mut s = Script {
        bad: vec![9],
        ..Default::default()
    };
    let out = drive(&mut s, ms(&[9])).unwrap();
    assert_eq!(s.tested, vec![vec![9]]);
    assert_eq!(out.ci_runs, 1);
    assert!(s.landed.is_empty());
    assert_eq!(out.ejected.len(), 1);
    assert_eq!(out.ejected[0].pr, 9);
}

// ───────────────────────────── member gate ──────────────────────────────

fn meta() -> crate::forge::ChangeMetadata {
    crate::forge::ChangeMetadata {
        state: crate::forge::ChangeState::Open,
        title: "t".into(),
        author: None,
        merged_at: None,
        base_ref: "main".into(),
        head_ref: "feature".into(),
        head_sha: "a".repeat(40),
        is_draft: false,
        is_cross_repository: false,
        head_repo: None,
    }
}

#[test]
fn member_gate_refuses_a_draft_with_a_reason_instead_of_waiting() {
    // TASK-1378: a draft never runs Build.
    let m = crate::forge::ChangeMetadata {
        is_draft: true,
        ..meta()
    };
    let why = member_metadata_refusal(&m, "main").unwrap();
    assert!(
        why.contains("draft") && why.contains("gh pr ready"),
        "{why}"
    );
}

#[test]
fn member_gate_refuses_closed_merged_forked_off_base_and_train_prs() {
    use crate::forge::ChangeState;
    assert_eq!(member_metadata_refusal(&meta(), "main"), None);
    for (m, needle) in [
        (
            crate::forge::ChangeMetadata {
                state: ChangeState::Closed,
                ..meta()
            },
            "closed",
        ),
        (
            crate::forge::ChangeMetadata {
                state: ChangeState::Merged,
                ..meta()
            },
            "merged",
        ),
        (
            crate::forge::ChangeMetadata {
                is_cross_repository: true,
                ..meta()
            },
            "fork",
        ),
        (
            crate::forge::ChangeMetadata {
                base_ref: "release".into(),
                ..meta()
            },
            "release",
        ),
        (
            crate::forge::ChangeMetadata {
                head_ref: "train/20261022-1".into(),
                ..meta()
            },
            "train PR",
        ),
    ] {
        let why = member_metadata_refusal(&m, "main").unwrap();
        assert!(why.contains(needle), "{why}");
    }
}

#[test]
fn member_gate_applies_the_merge_hold_gate_label_rules() {
    let c = |hold, recorded, cleared| crate::merge_hold::PinnedChange {
        merged: false,
        state: crate::merge_hold::ChangeState::Open,
        head_sha: None,
        hold_label: hold,
        recorded_label: recorded,
        cleared_label: cleared,
    };
    assert_eq!(member_label_refusal(&c(false, false, false), false), None);
    assert_eq!(member_label_refusal(&c(false, true, true), false), None);
    assert!(member_label_refusal(&c(true, true, false), false).is_some());
    assert!(member_label_refusal(&c(true, true, true), false).is_some());
    assert!(member_label_refusal(&c(false, true, false), false).is_some());
    assert!(member_label_refusal(&c(false, false, true), false).is_some());
    // BUG-2214: with a typed marker under an active mandate the hold label
    // defers to the cover; `recorded` without `cleared` is a live hold's
    // normal state, while `cleared` beside a live hold is inconsistent, and
    // the pair rules still bind once the hold label is gone.
    assert_eq!(member_label_refusal(&c(true, true, false), true), None);
    assert_eq!(member_label_refusal(&c(true, false, false), true), None);
    assert!(member_label_refusal(&c(true, true, true), true).is_some());
    assert!(member_label_refusal(&c(false, true, false), true).is_some());
    assert!(member_label_refusal(&c(false, false, true), true).is_some());
}

// ─────────────────────────── regression demo ────────────────────────────

/// The #2599/#2597 shape: main runs every script under `guards/` as CI. PR A
/// adds a whole-repo guard (no file may contain `FORBIDDEN`); PR B adds a
/// file containing it. Each is green alone. Shipped one after the other on
/// their own greens, main goes red; the train lands A, ejects B, and every
/// main it produces is green.
fn guard_ci(dir: &Path) -> std::result::Result<(), String> {
    let guards = dir.join("guards");
    let Ok(entries) = std::fs::read_dir(&guards) else {
        return Ok(());
    };
    for e in entries {
        let guard = std::fs::read_to_string(e.unwrap().path()).unwrap();
        if let Some(word) = guard.trim().strip_prefix("forbid ") {
            for f in std::fs::read_dir(dir.join("src")).unwrap() {
                let p = f.unwrap().path();
                if std::fs::read_to_string(&p).unwrap().contains(word) {
                    return Err(format!("{} contains {word}", p.display()));
                }
            }
        }
    }
    Ok(())
}

// trace:STORY-1690.ac22c696 | ai:claude
#[test]
fn regression_demo_two_green_prs_that_conflict_semantically_never_turn_main_red() {
    let tmp = repo();
    let r = tmp.path();
    write(r, "src/lib.txt", "fine\n");
    commit(r, "src");
    let a = pr_branch(r, "guard", |r| {
        write(r, "guards/no_forbidden", "forbid FORBIDDEN\n")
    });
    let b = pr_branch(r, "offender", |r| write(r, "src/new.txt", "FORBIDDEN\n"));
    let main = git(r, &["rev-parse", "main"]);
    let mut rails = LocalRails {
        repo: r.to_path_buf(),
        main: main.clone(),
        ledger: Default::default(),
        initial_plan: None,
        check: Box::new(guard_ci),
        history: Vec::new(),
    };
    // Each PR is green on its own (its CI ran against a main without the other).
    assert_eq!(rails.check_rev(&a).unwrap(), CiVerdict::Green);
    assert_eq!(rails.check_rev(&b).unwrap(), CiVerdict::Green);
    // Today's failure: both merge on their own greens and main goes red.
    let both = build(
        r,
        &main,
        &[member(2597, &a, "guard"), member(2599, &b, "offender")],
    )
    .unwrap();
    assert_eq!(both.cars.len(), 2);
    assert!(matches!(
        rails.check_rev(&both.tip).unwrap(),
        CiVerdict::Red(_)
    ));
    // The train: red, bisect — A lands, B is ejected before main moves
    // to a red state.
    let out = drive(
        &mut rails,
        vec![member(2597, &a, "guard"), member(2599, &b, "offender")],
    )
    .unwrap();
    assert_eq!(
        out.landed.iter().map(|(p, _)| *p).collect::<Vec<_>>(),
        vec![2597]
    );
    assert_eq!(out.ejected.len(), 1);
    assert_eq!(out.ejected[0].pr, 2599);
    assert!(out.ejected[0].reason.contains("CI is red"));
    assert!(!rails.history.is_empty());
    let history = rails.history.clone();
    for state in &history {
        assert_eq!(
            rails.check_rev(state).unwrap(),
            CiVerdict::Green,
            "main went red at {state}"
        );
    }
}

// ───────────────────── ship refuses a stale green ───────────────────────

/// `pr` branched off main, then main moved on; `origin/main` mirrors main.
fn behind_repo() -> tempfile::TempDir {
    let tmp = repo();
    let r = tmp.path();
    pr_branch(r, "pr", |r| write(r, "pr.txt", "pr\n"));
    write(r, "tests/guard.txt", "a new whole-repo guard\n");
    commit(r, "main moves on");
    git(r, &["update-ref", "refs/remotes/origin/main", "main"]);
    tmp
}

// trace:STORY-1690.acb4ffd6 | ai:claude
#[test]
fn ship_refuses_a_head_behind_its_base_and_points_at_the_train() {
    let tmp = behind_repo();
    let r = tmp.path();
    let warning = crate::pr_stale_check_warning(r, "pr", "origin/main");
    let w = warning.as_ref().expect("the head is behind origin/main");
    // Only a test file moved on main: before STORY-1690 this only warned.
    assert!(w.definition_files.is_empty(), "{w:?}");
    let why =
        crate::gate::ci_freshness::stale_gate_decision(7, "main", warning.as_ref(), false, true)
            .expect_err("a head behind its base must not ship");
    assert!(why.contains("aida pr train 7"), "{why}");
    assert!(why.contains("1 commit(s) behind main"), "{why}");
    // No override: the flag that once shipped a stale definition does not
    // ship a behind head.
    let why =
        crate::gate::ci_freshness::stale_gate_decision(7, "main", warning.as_ref(), true, true)
            .expect_err("--override-stale-check must not ship a behind head");
    assert!(why.contains("aida pr train 7"), "{why}");
}

// trace:STORY-1690.acb4ffd6 | ai:claude
#[test]
fn ship_still_ships_a_head_that_contains_its_base() {
    let tmp = behind_repo();
    let r = tmp.path();
    git(r, &["checkout", "--quiet", "pr"]);
    git(r, &["merge", "--quiet", "--no-edit", "main"]);
    git(r, &["checkout", "--quiet", "main"]);
    let warning = crate::pr_stale_check_warning(r, "pr", "origin/main");
    assert!(warning.is_none(), "{warning:?}");
    assert_eq!(
        crate::gate::ci_freshness::stale_gate_decision(7, "main", warning.as_ref(), false, true),
        Ok(())
    );
}

/// A clone of a bare origin that has a `pr` branch. Returns (seed repo,
/// the dir holding origin and clone, origin path, clone path).
fn origin_and_clone() -> (
    tempfile::TempDir,
    tempfile::TempDir,
    std::path::PathBuf,
    std::path::PathBuf,
) {
    let tmp = repo();
    let seed = tmp.path().to_path_buf();
    pr_branch(&seed, "pr", |r| write(r, "pr.txt", "pr\n"));
    let dir = tempfile::tempdir().unwrap();
    let origin = dir.path().join("origin.git");
    git(
        &seed,
        &["clone", "--quiet", "--bare", ".", &origin.to_string_lossy()],
    );
    let clone = origin.with_file_name("clone");
    git(
        &seed,
        &[
            "clone",
            "--quiet",
            &origin.to_string_lossy(),
            &clone.to_string_lossy(),
        ],
    );
    (tmp, dir, origin, clone)
}

// trace:STORY-1690.acb4ffd6 | ai:claude
#[test]
fn the_behind_base_gate_fetches_so_a_main_moved_elsewhere_still_refuses() {
    let (tmp, _dir, origin, clone) = origin_and_clone();
    // The clone's origin/main is current: the gate passes.
    assert_eq!(
        crate::gate::ci_freshness::behind_base_gate_on(&clone, "pr", 7, "main", false, true),
        Ok(())
    );
    // Another machine moves main on origin; the clone's ref is now stale.
    let seed = tmp.path();
    write(seed, "tests/guard.txt", "a new whole-repo guard\n");
    commit(seed, "main moves on elsewhere");
    git(
        seed,
        &["push", "--quiet", &origin.to_string_lossy(), "main"],
    );
    let (kind, why) =
        crate::gate::ci_freshness::behind_base_gate_on(&clone, "pr", 7, "main", false, true)
            .expect_err("the gate must fetch and see main moved");
    assert_eq!(kind, crate::gate::ship::ShipRefusal::BehindBase);
    assert!(why.contains("1 commit(s) behind main"), "{why}");
    assert!(why.contains("aida pr train 7"), "{why}");
}

// trace:STORY-1690.acb4ffd6 | ai:claude
#[test]
fn the_behind_base_gate_fails_closed_when_staleness_cannot_be_computed() {
    // No origin at all: nothing can be fetched or compared.
    let tmp = behind_repo();
    let r = tmp.path();
    git(
        r,
        &[
            "remote",
            "add",
            "origin",
            &r.join("missing.git").to_string_lossy(),
        ],
    );
    let (kind, why) =
        crate::gate::ci_freshness::behind_base_gate_on(r, "pr", 7, "main", false, true)
            .expect_err("an unknown staleness must refuse");
    assert_eq!(kind, crate::gate::ship::ShipRefusal::BehindBase);
    assert!(why.contains("could not be computed"), "{why}");
    // A missing ref (the head branch never existed) refuses too.
    assert!(crate::pr_stale_check(r, "no-such-branch", "origin/main").is_err());
    assert!(crate::gate::ci_freshness::behind_base_refusal(
        7,
        "main",
        Err("boom".into()),
        true,
        true
    )
    .is_err());
}

// trace:STORY-1690 | ai:claude
#[test]
fn a_behind_head_with_no_definition_change_refuses_as_behind_base() {
    let warning = |definition: Vec<String>| {
        Ok(Some(crate::StaleCheckWarning {
            behind_commits: 2,
            head_digest: "head".into(),
            base_digest: if definition.is_empty() {
                "head"
            } else {
                "base"
            }
            .into(),
            definition_files: definition,
            test_files: Vec::new(),
        }))
    };
    let (kind, _) =
        crate::gate::ci_freshness::behind_base_refusal(7, "main", warning(vec![]), false, true)
            .unwrap_err();
    assert_eq!(kind, crate::gate::ship::ShipRefusal::BehindBase);
    let (kind, why) = crate::gate::ci_freshness::behind_base_refusal(
        7,
        "main",
        warning(vec![".github/workflows/ci.yml".into()]),
        false,
        true,
    )
    .unwrap_err();
    assert_eq!(kind, crate::gate::ship::ShipRefusal::StaleDefinition);
    assert!(why.contains("OLDER definition"), "{why}");
    assert_eq!(
        crate::gate::ci_freshness::behind_base_refusal(7, "main", Ok(None), false, true),
        Ok(())
    );
}

// trace:STORY-1690 | ai:claude
#[test]
fn the_train_refuses_gitlab_and_pure_git_with_a_reason() {
    use crate::forge::ForgeKind;
    assert_eq!(forge_refusal(ForgeKind::GitHub), None);
    let why = forge_refusal(ForgeKind::GitLab).unwrap();
    assert!(
        why.contains("GitHub only") && why.contains("aida pr ship N"),
        "{why}"
    );
    assert!(forge_refusal(ForgeKind::None).is_some());
}

// trace:STORY-1690 | ai:claude
#[test]
fn naming_more_prs_than_max_is_refused_up_front() {
    let why = explicit_over_max_refusal(3, 2, false).unwrap();
    assert!(why.contains("3 PRs named but --max is 2"), "{why}");
    assert_eq!(explicit_over_max_refusal(2, 2, false), None);
    // --all-ready leaves the rest for the next train instead.
    assert_eq!(explicit_over_max_refusal(30, 2, true), None);
}

// trace:STORY-1690.ac453d5b | ai:claude
#[test]
fn the_template_masters_document_the_train_and_the_ship_refusal() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../aida-core/templates");
    for doc in [
        ".aida/discipline/two-seat-protocol.md",
        ".aida/discipline/git-sync-and-review.md",
    ] {
        let body = std::fs::read_to_string(root.join(doc)).unwrap();
        // Prose is re-wrapped freely; compare it as one line.
        let body = body.split_whitespace().collect::<Vec<_>>().join(" ");
        assert!(body.contains("aida pr train"), "{doc} names no train");
        assert!(
            body.contains("refuses a PR whose") && body.contains("behind main"),
            "{doc} does not say ship refuses a behind head"
        );
    }
    let protocol = std::fs::read_to_string(root.join(".aida/discipline/two-seat-protocol.md"))
        .unwrap()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    assert!(
        protocol.contains("Drain-to-train handoff") && protocol.contains("`behind-base`"),
        "two-seat-protocol does not document the drain-to-train handoff"
    );
    assert!(
        protocol.contains("That line is advisory"),
        "two-seat-protocol does not say the members line is advisory"
    );
}

// ───────────────────────── member gate, faked ───────────────────────────

/// Scripted [`MemberChecks`]: every probe passes unless told otherwise, and
/// each records that it ran.
struct FakeChecks {
    meta: crate::forge::ChangeMetadata,
    hold: Option<String>,
    labels: std::result::Result<Option<crate::merge_hold::PinnedChange>, String>,
    pin: Option<String>,
    root: tempfile::TempDir,
    calls: Vec<&'static str>,
    drive: Option<String>,
    records: Vec<crate::pr_cmd::ShipGateSpecRecord>,
    tty: bool,
    mandate: std::result::Result<crate::gate::mandate_ship::MandateCover, Option<MemberGateError>>,
    /// BUG-2214: whether the gate defers a held member to the mandate cover.
    mandate_active: bool,
    /// The IDs the spec-policy gates were asked about.
    asked: Vec<String>,
    /// STORY-2824: the gate runs as a read-only report.
    read_only: bool,
    /// STORY-2884: the files the member changes (`None`: unreadable).
    paths: Option<Vec<String>>,
    /// STORY-2809: full-tier CI at the head; `None` is an untiered repository.
    full_tier: Option<crate::full_tier::FullTier>,
    /// STORY-2809: the PRs a full-tier run was requested for.
    full_requests: Vec<u64>,
    workflow_error: Option<String>,
    /// STORY-2809: false for a dry run or a re-check, which write nothing.
    admitting: bool,
}

impl FakeChecks {
    fn new() -> Self {
        FakeChecks {
            meta: meta(),
            hold: None,
            labels: Ok(None),
            pin: Some("a".repeat(40)),
            root: tempfile::tempdir().unwrap(),
            calls: Vec::new(),
            drive: None,
            records: Vec::new(),
            tty: false,
            mandate: Err(None),
            mandate_active: false,
            asked: Vec::new(),
            read_only: false,
            paths: Some(Vec::new()),
            full_tier: None,
            full_requests: Vec::new(),
            workflow_error: None,
            admitting: true,
        }
    }

    /// A member shipping `id`, with `tags` and execution `mode`.
    fn shipping(id: &str, tags: &[&str], mode: Option<aida_core::ExecutionMode>) -> Self {
        let mut c = FakeChecks::new();
        c.records = vec![(
            id.to_string(),
            tags.iter().map(|t| t.to_string()).collect(),
            mode.into(),
        )];
        c
    }
}

impl MemberChecks for FakeChecks {
    fn metadata(&mut self, _pr: u64) -> std::result::Result<crate::forge::ChangeMetadata, String> {
        self.calls.push("metadata");
        Ok(self.meta.clone())
    }
    fn covered_ids(&mut self, _pr: u64, _head_ref: &str, ids: Vec<String>) -> Vec<String> {
        ids
    }
    fn hold_marker(&mut self, _pr: u64) -> Option<String> {
        self.calls.push("hold");
        self.hold.clone()
    }
    fn labels(
        &mut self,
        _pr: u64,
    ) -> std::result::Result<Option<crate::merge_hold::PinnedChange>, String> {
        self.calls.push("labels");
        self.labels.clone()
    }
    fn fetch_head(&mut self, _head_ref: &str) -> std::result::Result<(), String> {
        self.calls.push("fetch");
        Ok(())
    }
    fn approval_pin(
        &mut self,
        _pr: u64,
        _head_ref: &str,
        _head: &str,
    ) -> std::result::Result<Option<String>, String> {
        self.calls.push("approval");
        Ok(self.pin.clone())
    }
    fn marker_root(&self) -> &Path {
        self.root.path()
    }
    fn corpus(
        &mut self,
        _pr: u64,
        _hints: &[String],
        _head: &str,
    ) -> std::result::Result<(), String> {
        self.calls.push("corpus");
        Ok(())
    }
    fn message(
        &mut self,
        pr: u64,
        _meta: &crate::forge::ChangeMetadata,
        _head: &str,
    ) -> std::result::Result<(String, String), String> {
        self.calls.push("message");
        Ok((
            format!("feat: x (TASK-9) (#{pr})"),
            "feat: y (TASK-8)\n".into(),
        ))
    }
    fn drive_block(&mut self, _pr: u64) -> Option<String> {
        self.calls.push("drive");
        self.drive.clone()
    }
    fn spec_records(&mut self, ids: &[String]) -> Vec<crate::pr_cmd::ShipGateSpecRecord> {
        self.calls.push("specs");
        self.asked = ids.to_vec();
        self.records.clone()
    }
    fn withdraw_unset_defaults(
        &mut self,
        records: &mut [crate::pr_cmd::ShipGateSpecRecord],
        _head: &str,
    ) {
        let paths = self.paths.clone();
        crate::pr_cmd::withdraw_unset_defaults(records, || paths);
    }
    fn interactive_tty(&self) -> bool {
        self.tty
    }
    fn mandate_cover(
        &mut self,
        _pr: u64,
        _ids: &[String],
        _head_ref: &str,
        _head: &str,
    ) -> std::result::Result<crate::gate::mandate_ship::MandateCover, Option<MemberGateError>> {
        self.calls.push("mandate");
        self.mandate.clone()
    }
    fn mandate_active(&self) -> bool {
        self.mandate_active
    }
    fn read_only(&self) -> bool {
        self.read_only
    }
    fn full_tier(
        &mut self,
        _head: &str,
    ) -> std::result::Result<crate::full_tier::FullTier, String> {
        if let Some(error) = &self.workflow_error {
            return Err(error.clone());
        }
        Ok(self
            .full_tier
            .clone()
            .unwrap_or(crate::full_tier::FullTier::Untiered))
    }
    fn admitting(&self) -> bool {
        self.admitting
    }
    fn request_full_tier(&mut self, pr: u64) -> Option<std::result::Result<bool, String>> {
        self.full_requests.push(pr);
        Some(Ok(true))
    }
}

fn claim_for_review(root: &Path, pr: u64, head: &str) {
    let m =
        crate::gate::review_marker::Marker::for_this_process(pr, Some(head), None, "reviewer seat");
    crate::gate::review_marker::write(root, &m).unwrap();
}

#[test]
fn live_gate_passes_a_clean_member_with_ships_message() {
    let mut c = FakeChecks::new();
    let m = gate_member_with(&mut c, "main", 41).unwrap();
    assert_eq!(m.head, "a".repeat(40));
    assert_eq!(m.subject, "feat: x (TASK-9) (#41)");
    assert_eq!(
        c.calls,
        vec![
            "metadata", "drive", "hold", "labels", "fetch", "approval", "message", "corpus",
            "specs"
        ]
    );
}

// ─────────────── ship's spec-policy and drive gates, per member ───────────────

#[test]
fn live_gate_reads_specs_from_the_branch_title_subject_and_commit_subjects() {
    let mut c = FakeChecks::new();
    c.meta.head_ref = "claude/story-77".into();
    c.meta.title = "feat: train (BUG-5)".into();
    gate_member_with(&mut c, "main", 41).unwrap();
    for id in ["STORY-77", "BUG-5", "TASK-9", "TASK-8"] {
        assert!(
            c.asked.iter().any(|a| a.eq_ignore_ascii_case(id)),
            "{id} not in {:?}",
            c.asked
        );
    }
}

#[test]
fn live_gate_refuses_a_pr_a_live_drive_owns() {
    let mut c = FakeChecks::new();
    c.drive = Some("live drive PID 7 (wave w1); TASK-9 phase review".into());
    let why = gate_member_with(&mut c, "main", 41).unwrap_err();
    assert!(why.contains("live drive owns it"), "{why}");
    assert!(why.contains("PID 7"), "{why}");
    assert_eq!(c.calls, vec!["metadata", "drive"]);
}

#[test]
fn live_gate_refuses_a_review_draft_only_spec_even_for_a_human() {
    let mut c = FakeChecks::shipping(
        "TASK-9",
        &[crate::gate::ship::DRAFT_ONLY_TAG],
        Some(aida_core::ExecutionMode::Drain),
    );
    c.tty = true;
    c.mandate = Ok(fake_cover());
    let why = gate_member_with(&mut c, "main", 41).unwrap_err();
    assert!(why.contains("TASK-9"), "{why}");
    assert!(why.contains(crate::gate::ship::DRAFT_ONLY_TAG), "{why}");
}

#[test]
fn live_gate_refuses_a_supervised_spec_without_a_human_or_a_mandate() {
    for mode in [
        Some(aida_core::ExecutionMode::Guided),
        Some(aida_core::ExecutionMode::Drive),
        None,
    ] {
        let mut c = FakeChecks::shipping("TASK-9", &[], mode);
        let why = gate_member_with(&mut c, "main", 41).unwrap_err();
        assert!(why.contains("TASK-9 is marked"), "{mode:?}: {why}");
        assert!(why.contains("never auto-merges a supervised spec"), "{why}");
        assert!(c.calls.contains(&"mandate"), "{:?}", c.calls);
    }
}

// A headless supervised protected-path member whose hold a human cleared is
// admitted by the mandate's policy cover alone (no hold left to release).
// The final train refresh must still find that live cover — from the fresh
// gate, and after journal recovery dropped every live cover — and bind the
// audit to it, instead of refusing for want of a release cover.
// trace:STORY-2733 | ai:claude
#[test]
fn live_gate_keeps_policy_cover_for_human_cleared_protected_path_member() {
    use crate::gate::mandate_gates::{GateMatch, PathSource};
    let mut c = FakeChecks::shipping("TASK-9", &[], Some(aida_core::ExecutionMode::Guided));
    c.hold = None; // a human cleared it: no marker remains
    c.mandate_active = true;
    let mut cover = fake_cover();
    cover.gate_match = Some(GateMatch {
        path: "aida-cli-lib/src/gate/mandate.rs".into(),
        entry: "aida-cli-lib/src/gate/".into(),
        source: PathSource::BuiltIn,
    });
    c.mandate = Ok(cover.clone());
    let built = gate_member_with(&mut c, "main", 41).unwrap();
    assert!(built.release.is_none(), "no hold left to release");
    assert_eq!(built.cover.as_ref(), Some(&cover));
    assert!(built.gate_audit.is_some());
    assert_eq!(cover.gate_audit(), built.gate_audit);
    // Journal recovery: live covers are never serialized.
    let restored: Member = serde_json::from_value(serde_json::to_value(&built).unwrap()).unwrap();
    assert!(restored.cover.is_none() && restored.release.is_none());
    assert_eq!(restored.gate_audit, built.gate_audit);
    // The final refresh re-gates the member; its fresh policy cover binds.
    let mut again = FakeChecks::shipping("TASK-9", &[], Some(aida_core::ExecutionMode::Guided));
    again.mandate_active = true;
    again.mandate = Ok(cover.clone());
    let fresh = gate_member_with(&mut again, "main", 41).unwrap();
    for car in [&built, &restored] {
        let live = crate::pr_train::final_live_cover(&fresh, car).expect("live cover");
        assert_eq!(live.gate_audit(), car.gate_audit);
    }
    // Without the fresh gate, the build-time cover still counts in-process.
    assert_eq!(
        crate::pr_train::final_live_cover(&restored, &built),
        Some(&cover)
    );
    // No live cover anywhere fails closed.
    assert!(crate::pr_train::final_live_cover(&restored, &restored).is_none());
}

#[test]
fn live_gate_lands_a_drain_spec_unattended() {
    let mut c = FakeChecks::shipping("TASK-9", &[], Some(aida_core::ExecutionMode::Drain));
    assert!(gate_member_with(&mut c, "main", 41).is_ok());
    assert!(
        !c.calls.contains(&"mandate"),
        "no mandate read for a drain spec"
    );
}

/// STORY-2884: a member whose only spec takes the project's unset-mode drain
/// default lands unattended, as a drain spec does — unless its diff touches
/// a protected gate path or cannot be read; then it is supervised and the
/// refusal names the effective mode and why.
// trace:STORY-2884 | ai:claude
#[test]
fn live_gate_lands_a_project_default_drain_spec_only_off_protected_paths() {
    use crate::gate::unset_mode::{EffectiveMode, ModeSource};
    let defaulted = || EffectiveMode {
        mode: Some(aida_core::ExecutionMode::Drain),
        source: ModeSource::ProjectDefault {
            safe_paths: None,
            req_type: "bug".into(),
            protected: crate::gate::mandate_gates::ProtectedPaths::floor(),
        },
    };
    let member = |paths: Option<Vec<String>>| {
        let mut c = FakeChecks::shipping("BUG-9", &[], None);
        c.records[0].2 = defaulted();
        c.paths = paths;
        c
    };
    let mut c = member(Some(vec!["aida-cli-lib/src/list.rs".into()]));
    assert!(gate_member_with(&mut c, "main", 41).is_ok());
    assert!(!c.calls.contains(&"mandate"), "{:?}", c.calls);
    for (paths, needle) in [
        (
            Some(vec!["aida-cli-lib/src/gate/ship.rs".to_string()]),
            "aida-cli-lib/src/gate/ship.rs",
        ),
        (None, "could not be read"),
    ] {
        let mut c = member(paths);
        let why = gate_member_with(&mut c, "main", 41).unwrap_err();
        assert!(why.contains("BUG-9 is marked unset (supervised: "), "{why}");
        assert!(why.contains(needle), "{why}");
    }
    // The label of a default that stands names its source.
    assert_eq!(defaulted().label(), "drain (project default for unset bug)");
}

#[test]
fn live_gate_lets_a_human_at_a_terminal_land_a_supervised_spec() {
    let mut c = FakeChecks::shipping("TASK-9", &[], Some(aida_core::ExecutionMode::Guided));
    c.tty = true;
    assert!(gate_member_with(&mut c, "main", 41).is_ok());
    assert!(!c.calls.contains(&"mandate"), "a human needs no mandate");
}

#[test]
fn live_gate_honours_the_mandate_cover_for_a_supervised_spec() {
    let mut c = FakeChecks::shipping("TASK-9", &[], Some(aida_core::ExecutionMode::Guided));
    c.mandate = Ok(fake_cover());
    assert!(gate_member_with(&mut c, "main", 41).is_ok());

    let mut c = FakeChecks::shipping("TASK-9", &[], Some(aida_core::ExecutionMode::Guided));
    c.mandate = Err(Some("the mandate excludes TASK-9".into()));
    let why = gate_member_with(&mut c, "main", 41).unwrap_err();
    assert!(
        why.contains("The mandate does not cover it: the mandate excludes TASK-9"),
        "{why}"
    );
}

#[test]
fn live_gate_refuses_a_member_a_reviewer_has_claimed_at_its_head() {
    let mut c = FakeChecks::new();
    claim_for_review(c.root.path(), 41, &"a".repeat(40));
    let why = gate_member_with(&mut c, "main", 41).unwrap_err();
    assert!(why.contains("under review"), "{why}");
    assert!(!c.calls.contains(&"approval"), "{:?}", c.calls);
}

#[test]
fn live_gate_ignores_a_review_claim_on_another_head() {
    let mut c = FakeChecks::new();
    claim_for_review(c.root.path(), 41, &"b".repeat(40));
    assert!(gate_member_with(&mut c, "main", 41).is_ok());
}

#[test]
fn live_gate_fails_closed_on_an_unknown_head() {
    let mut c = FakeChecks::new();
    c.meta.head_sha = String::new();
    // Even a claim with no recorded head must not be skipped.
    claim_for_review(c.root.path(), 41, "");
    let why = gate_member_with(&mut c, "main", 41).unwrap_err();
    assert!(why.contains("failing closed"), "{why}");
    assert_eq!(c.calls, vec!["metadata"]);
}

#[test]
fn live_gate_refuses_a_hold_marker_unreadable_labels_and_a_stale_pin() {
    let mut c = FakeChecks::new();
    c.hold = Some("waiting on the operator".into());
    let why = gate_member_with(&mut c, "main", 41).unwrap_err();
    assert!(why.contains("merge hold"), "{why}");

    let mut c = FakeChecks::new();
    c.labels = Err("gh: 502".into());
    let why = gate_member_with(&mut c, "main", 41).unwrap_err();
    assert!(why.contains("failing closed"), "{why}");

    let mut c = FakeChecks::new();
    c.pin = Some("c".repeat(40));
    let why = gate_member_with(&mut c, "main", 41).unwrap_err();
    assert!(why.contains("pinned to"), "{why}");

    let mut c = FakeChecks::new();
    c.pin = None;
    let why = gate_member_with(&mut c, "main", 41).unwrap_err();
    assert!(why.contains("no approval"), "{why}");
}

// ───────────────────────── land, on a fake forge ────────────────────────

/// Scripted [`TrainForge`]. `mains` answers successive main reads (the last
/// repeats); `gates` overrides a member's re-gate at land.
#[derive(Default)]
struct FakeForge {
    // trace:STORY-2401 | ai:codex
    crash_marker: Option<(String, std::path::PathBuf)>,
    mains: VecDeque<String>,
    gates: std::collections::BTreeMap<u64, std::result::Result<Member, String>>,
    lease_busy: usize,
    /// What main received, as (commit, parent), oldest first.
    on_main: Vec<(String, String)>,
    opened: u64,
    merged_rider: Option<u64>,
    retired: Vec<(u64, String)>,
    members_merged: Vec<bool>,
    merged: Vec<(u64, String)>,
    landed_members: Vec<u64>,
    comments: Vec<u64>,
    /// Fail the open with this number (1-based), or every merge.
    open_fails_at: Option<u64>,
    merge_fails: bool,
    /// BUG-2433: what the re-reads after a failed merge call prove, how often
    /// they ran, and a refusal raised before any forge merge call.
    after_merge_error: MergeErrorVerdict,
    rechecks: usize,
    merge_refused: bool,
    ci_unreadable: bool,
    // trace:STORY-3607 | ai:codex
    ci_skipped: bool,
    final_gate_unavailable: Option<String>,
    // trace:STORY-2401 | ai:codex
    confirmation: Option<crate::forge_observed::Confirmed>,
    // trace:BUG-2423 | ai:codex
    ci_states: Option<VecDeque<TrainCiReadiness>>,
    /// A non-transient CI-wait error (e.g. head/state changed), once.
    // trace:BUG-2423 | ai:claude
    ci_error: Option<String>,
    // BUG-2214: the land step's hold releases.
    released: Vec<u64>,
    rearmed: Vec<u64>,
    release_fails_for: Option<u64>,
    /// What `hold_gate_green_after_release` answers (fail closed by default).
    gate_green: bool,
    gate_checked_covers: Vec<String>,
    /// A root whose TASK-9 every gate pass reads through the real lookup.
    store_root: Option<std::path::PathBuf>,
    // trace:STORY-3607 | ai:claude
    wait_calls: usize,
}

impl FakeForge {
    // trace:BUG-2936 | ai:claude
    fn spec_gate(&self) -> std::result::Result<(), String> {
        let Some(root) = &self.store_root else {
            return Ok(());
        };
        assert!(aida_core::object_store::ParseScope::active());
        let store = crate::load_store_for_lookup(root).unwrap();
        match &store.get_requirement_by_spec_id("TASK-9").unwrap().status {
            aida_core::RequirementStatus::InProgress => Ok(()),
            other => Err(format!("TASK-9 is {other}")),
        }
    }
    fn mains(list: &[&str]) -> Self {
        FakeForge {
            mains: list.iter().map(|m| m.to_string()).collect(),
            ..FakeForge::default()
        }
    }
}

impl TrainForge for FakeForge {
    fn member_state(&self, pr: u64) -> Result<ChangeState> {
        Ok(if self.merged_rider == Some(pr) {
            ChangeState::Merged
        } else {
            ChangeState::Open
        })
    }
    fn recover_change(
        &mut self,
        entry: &journal::Entry,
        members_merged: bool,
    ) -> Result<(crate::forge::ChangeRef, crate::forge::ChangeState)> {
        self.members_merged.push(members_merged);
        Ok((
            crate::forge::ChangeRef {
                id: entry.change_id.unwrap_or(901),
                url: String::new(),
                branch: entry.branch.clone(),
                base: "main".into(),
                title: None,
            },
            if self.confirmation == Some(crate::forge_observed::Confirmed::Positive) {
                crate::forge::ChangeState::Merged
            } else {
                crate::forge::ChangeState::Open
            },
        ))
    }
    fn fetch_main(&mut self) -> Result<String> {
        Ok(if self.mains.len() > 1 {
            self.mains.pop_front().unwrap()
        } else {
            self.mains.front().cloned().unwrap_or_default()
        })
    }
    fn lease(&mut self, _train_pr: u64) -> std::result::Result<Box<dyn std::any::Any>, String> {
        if self.lease_busy > 0 {
            self.lease_busy -= 1;
            return Err("held by aida pr ship for PR #77".into());
        }
        Ok(Box::new(()))
    }
    fn build(&mut self, base: &str, members: &[Member]) -> Result<Built> {
        Ok(train_of(base, members))
    }
    fn gate(&mut self, pr: u64) -> std::result::Result<Member, String> {
        self.spec_gate()?;
        self.gates
            .get(&pr)
            .cloned()
            .unwrap_or_else(|| Ok(member(pr, &format!("head{pr}"), "s")))
    }
    fn open(&mut self, train: &Built, branch: &str) -> Result<crate::forge::ChangeRef> {
        let dropped = self.closed_riders(train)?;
        anyhow::ensure!(dropped.is_empty(), ObsoleteTrain(dropped));
        if self.open_fails_at == Some(self.opened + 1) {
            anyhow::bail!("git push: connection reset");
        }
        self.opened += 1;
        Ok(crate::forge::ChangeRef {
            id: 900 + self.opened,
            url: String::new(),
            branch: branch.to_string(),
            base: "main".into(),
            title: None,
        })
    }
    fn wait_ci(&mut self, _change: &crate::forge::ChangeRef, _train: &Built) -> Result<CiVerdict> {
        self.wait_calls += 1;
        if self.ci_unreadable {
            return Err(TrainCiReadError(anyhow::anyhow!("no CI registered within 600s")).into());
        }
        // trace:BUG-2423 | ai:claude
        if let Some(error) = self.ci_error.take() {
            anyhow::bail!(error);
        }
        if let Some(states) = self.ci_states.as_mut() {
            let clock = std::cell::Cell::new(0);
            return wait_train_ci(
                _change.id,
                0,
                || Ok(states.pop_front().unwrap_or(TrainCiReadiness::Unregistered)),
                || clock.get(),
                |secs| clock.set(clock.get() + secs),
            );
        }
        if self.ci_skipped {
            return Ok(CiVerdict::Skipped);
        }
        Ok(CiVerdict::Green)
    }
    fn trial_api(&self) -> check::TrialApi {
        Box::new(|_, _| {
            std::thread::sleep(std::time::Duration::from_secs(30));
            anyhow::bail!("blocked")
        })
    }
    // trace:BUG-2214 | ai:claude
    fn release_hold(
        &mut self,
        member: &Member,
    ) -> std::result::Result<crate::gate::merge_hold_core::MergeHoldRecord, String> {
        if self.release_fails_for == Some(member.pr) {
            return Err("the mandate is no longer active".into());
        }
        self.released.push(member.pr);
        Ok(crate::gate::merge_hold_core::typed_hold(
            member.pr,
            crate::gate::merge_hold_core::HoldReasonKind::Supervision,
            "supervised spec",
            None,
        ))
    }
    fn rearm_hold(&mut self, record: &crate::gate::merge_hold_core::MergeHoldRecord) -> String {
        self.rearmed.push(record.pr);
        format!(" PR-{}'s merge-hold is re-armed.", record.pr)
    }
    fn hold_gate_green_after_release(
        &mut self,
        _change: &crate::forge::ChangeRef,
        covers: &[String],
    ) -> Result<bool> {
        self.gate_checked_covers = covers.to_vec();
        Ok(self.gate_green)
    }
    fn confirm_ci_refusal(&mut self, _change: &crate::forge::ChangeRef, _train: &Built) -> bool {
        true
    }
    fn confirm_not_landed(
        &mut self,
        _change: &crate::forge::ChangeRef,
        _train: &Built,
    ) -> crate::forge_observed::Confirmed {
        if let Some((stage, marker)) = &self.crash_marker {
            if stage == "retire"
                && journal::entries(marker.parent().unwrap())
                    .unwrap()
                    .iter()
                    .any(|e| matches!(e.step, journal::Step::Retire { .. }))
            {
                crash_ready(marker, "eject_decided");
            }
        }
        self.confirmation
            .unwrap_or(crate::forge_observed::Confirmed::Negative)
    }
    fn confirm_member_head(&mut self, _pr: u64, _head: &str) -> bool {
        true
    }
    fn retire(&mut self, change: &crate::forge::ChangeRef, why: &str) {
        self.retired.push((change.id, why.to_string()));
    }
    fn retire_checked(
        &mut self,
        change: &crate::forge::ChangeRef,
        _train: &Built,
        why: &str,
        members_merged: bool,
    ) -> Result<()> {
        self.members_merged.push(members_merged);
        self.retire(change, why);
        Ok(())
    }
    fn merge(&mut self, change: &crate::forge::ChangeRef, tip: &str) -> Result<()> {
        if let Some(why) = self.final_gate_unavailable.take() {
            return Err(TrainCiUnavailable(why).into());
        }
        // trace:BUG-2433 | ai:claude
        if self.merge_refused {
            anyhow::bail!("train is under review");
        }
        // A second pass, after a status change that keeps the file's length.
        // trace:BUG-2936 | ai:claude
        if let Some(root) = &self.store_root {
            let file = root.join(".aida-store/objects/TASK/000/TASK-9.yaml");
            let text = std::fs::read_to_string(&file)?;
            let changed = text.replace("status: InProgress", "status: Superseded");
            assert!(changed != text && changed.len() == text.len());
            std::fs::write(&file, changed)?;
            self.spec_gate().map_err(anyhow::Error::msg)?;
        }
        if self.merge_fails {
            return Err(anyhow::anyhow!("gh pr merge: HTTP 502").context(ForgeMergeCallFailed));
        }
        if let Some((stage, marker)) = &self.crash_marker {
            if stage == "merge" {
                crash_ready(marker, "merged");
            }
        }
        self.merged.push((change.id, tip.to_string()));
        Ok(())
    }
    // trace:BUG-2433 | ai:claude
    fn merged_despite_error(
        &mut self,
        change: &crate::forge::ChangeRef,
        train: &Built,
    ) -> MergeErrorVerdict {
        self.rechecks += 1;
        if self.after_merge_error == MergeErrorVerdict::Landed {
            self.merged.push((change.id, train.tip.clone()));
        }
        self.after_merge_error
    }
    fn landed(&mut self, _base: &str, _main: &str, cars: &[Car]) -> Vec<Option<String>> {
        cars.iter()
            .map(|c| {
                self.on_main
                    .iter()
                    .find(|(sha, _)| sha.ends_with(&c.commit))
                    .map(|(sha, _)| sha.clone())
            })
            .collect()
    }
    fn parent(&mut self, commit: &str) -> Option<String> {
        self.on_main
            .iter()
            .find(|(sha, _)| sha == commit)
            .map(|(_, p)| p.clone())
    }
    fn member_landed(
        &mut self,
        _change: &crate::forge::ChangeRef,
        _train: &Built,
        car: &Car,
        _sha: Option<&str>,
    ) {
        self.landed_members.push(car.member.pr);
    }
    fn comment(&mut self, pr: u64, _note: &str) {
        self.comments.push(pr);
    }
}

fn train_of(base: &str, members: &[Member]) -> Built {
    let cars: Vec<Car> = members
        .iter()
        .map(|m| Car {
            member: m.clone(),
            commit: format!("car{}", m.pr),
            patch_id: format!("pid{}", m.pr),
            row_merged: Vec::new(),
        })
        .collect();
    Built {
        base: base.to_string(),
        tip: cars.last().map(|c| c.commit.clone()).unwrap_or_default(),
        cars,
        dropped: Vec::new(),
        regen: None,
        regen_refused: None,
    }
}

fn fms(ids: &[u64]) -> Vec<Member> {
    ids.iter()
        .map(|&p| member(p, &format!("head{p}"), "s"))
        .collect()
}

/// Open `train`'s PR through the rails, as `drive` does before landing.
fn opened(rails: &mut ForgeRails<'_>, train: &Built) {
    assert_eq!(
        rails.test(std::slice::from_ref(train)).unwrap(),
        vec![CiVerdict::Green]
    );
}

#[test]
fn land_merges_a_clean_train_pinned_and_closes_each_member() {
    let mut f = FakeForge::mains(&["m0"]);
    f.on_main = vec![
        ("Lcar1".into(), "m0".into()),
        ("Lcar2".into(), "Lcar1".into()),
    ];
    let train = train_of("m0", &fms(&[1, 2]));
    let dir = tempfile::tempdir().unwrap();
    let mut rails = ForgeRails::new(&mut f, "t".into()).with_journal(dir.path());
    opened(&mut rails, &train);
    assert_eq!(rails.land(&train).unwrap(), Landing::Landed("m0".into()));
    let phases = timing::Report::latest(dir.path()).unwrap().summary();
    assert!(phases.contains("Train #901") && phases.contains("final gate re-check"));
    assert!(rails.warnings.is_empty(), "{:?}", rails.warnings);
    assert_eq!(
        rails.landed_on_main,
        vec![(1, "Lcar1".to_string()), (2, "Lcar2".to_string())]
    );
    assert_eq!(f.merged, vec![(901, "car2".to_string())]);
    assert_eq!(f.landed_members, vec![1, 2]);
    assert!(f.retired.is_empty());
}

// trace:BUG-2936 | ai:claude
#[test]
fn bug_2936_a_status_change_between_two_gate_passes_of_a_landing_is_refused() {
    let root = repo_with_specs(&["TASK-9"]);
    let config = "store_path = \".aida-store\"\n";
    write(root.path(), ".aida/config.toml", config);
    let mut f = FakeForge::mains(&["m0"]);
    f.store_root = Some(root.path().to_owned());
    let train = train_of("m0", &fms(&[1, 2]));
    let mut rails = ForgeRails::new(&mut f, "t".into());
    opened(&mut rails, &train);
    let err = format!("{:#}", rails.land(&train).unwrap_err());
    assert!(err.contains("TASK-9 is Superseded"), "{err}");
    assert!(f.merged.is_empty());
    assert!(!aida_core::object_store::ParseScope::active());
}

#[test]
fn land_refuses_a_member_whose_head_moved_and_retires_the_train() {
    let mut f = FakeForge::mains(&["m0"]);
    f.gates.insert(2, Ok(member(2, "pushed-after-build", "s")));
    let train = train_of("m0", &fms(&[1, 2]));
    let mut rails = ForgeRails::new(&mut f, "t".into());
    opened(&mut rails, &train);
    let Landing::Refused(refused) = rails.land(&train).unwrap() else {
        panic!("a moved head must refuse the land");
    };
    assert_eq!(refused.len(), 1);
    assert_eq!(refused[0].pr, 2);
    assert!(refused[0].reason.contains("head moved"), "{refused:?}");
    assert!(f.merged.is_empty());
    assert_eq!(f.retired.len(), 1);
    assert!(f.retired[0].1.contains("pre-land recheck"));
}

#[test]
fn land_refuses_a_member_whose_hold_appeared_after_the_build() {
    let mut f = FakeForge::mains(&["m0"]);
    f.gates.insert(
        1,
        Err("it is under a merge hold (operator); the train never releases a hold".into()),
    );
    let train = train_of("m0", &fms(&[1, 2]));
    let mut rails = ForgeRails::new(&mut f, "t".into());
    opened(&mut rails, &train);
    let Landing::Refused(refused) = rails.land(&train).unwrap() else {
        panic!("a new hold must refuse the land");
    };
    assert_eq!(refused[0].pr, 1);
    assert!(refused[0].reason.contains("merge hold"));
    assert!(f.merged.is_empty());
    assert_eq!(f.retired.len(), 1);
}

#[test]
fn land_retires_a_stale_train_when_main_moved_since_the_build() {
    let mut f = FakeForge::mains(&["m1"]);
    let train = train_of("m0", &fms(&[1]));
    let mut rails = ForgeRails::new(&mut f, "t".into());
    opened(&mut rails, &train);
    assert_eq!(rails.land(&train).unwrap(), Landing::Stale);
    assert!(f.merged.is_empty());
    assert_eq!(f.retired.len(), 1);
    assert!(f.retired[0].1.contains("Main moved"));
}

#[test]
fn land_rechecks_main_right_before_the_merge() {
    // Main is the base at the lease, then moves during the re-gate.
    let mut f = FakeForge::mains(&["m0", "m1"]);
    let train = train_of("m0", &fms(&[1, 2]));
    let mut rails = ForgeRails::new(&mut f, "t".into());
    opened(&mut rails, &train);
    assert_eq!(rails.land(&train).unwrap(), Landing::Stale);
    assert!(
        f.merged.is_empty(),
        "a train must not merge onto an untested main"
    );
    assert!(f.retired[0].1.contains("re-checked"));
}

#[test]
fn land_warns_when_the_landed_train_does_not_sit_on_its_tested_base() {
    let mut f = FakeForge::mains(&["m0"]);
    // An interloper landed underneath between the last check and the merge.
    f.on_main = vec![
        ("Lcar1".into(), "interloper".into()),
        ("Lcar2".into(), "Lcar1".into()),
    ];
    let train = train_of("m0", &fms(&[1, 2]));
    let mut rails = ForgeRails::new(&mut f, "t".into());
    opened(&mut rails, &train);
    assert!(matches!(rails.land(&train).unwrap(), Landing::Landed(_)));
    assert_eq!(rails.warnings.len(), 1, "{:?}", rails.warnings);
    assert!(
        rails.warnings[0].contains("interloper"),
        "{:?}",
        rails.warnings
    );
}

#[test]
fn lease_contention_rebuilds_the_train_instead_of_aborting_the_run() {
    let mut f = FakeForge::mains(&["m0"]);
    f.lease_busy = 1;
    f.on_main = vec![("Lcar1".into(), "m0".into())];
    let mut rails = ForgeRails::new(&mut f, "t".into());
    let out = drive(&mut rails, fms(&[1])).unwrap();
    assert_eq!(out.landed, vec![(1, "car1".to_string())]);
    assert!(out.ejected.is_empty(), "{:?}", out.ejected);
    // The contended train PR was retired; a fresh one landed.
    assert_eq!(f.retired.len(), 1);
    assert!(f.retired[0].1.contains("merge lease"));
    assert_eq!(f.merged, vec![(902, "car1".to_string())]);
}

#[test]
fn a_merge_error_retires_the_open_train_and_tells_every_member() {
    let mut f = FakeForge::mains(&["m0"]);
    f.merge_fails = true;
    let mut rails = ForgeRails::new(&mut f, "t".into());
    let out = drive(&mut rails, fms(&[1, 2])).unwrap();
    let error = out.error.clone().expect("the error is in the outcome");
    assert!(error.contains("HTTP 502"), "{error}");
    assert!(out.landed.is_empty());
    assert_eq!(
        out.ejected.iter().map(|e| e.pr).collect::<Vec<_>>(),
        vec![1, 2]
    );
    assert!(
        out.ejected[0].reason.contains("stopped"),
        "{:?}",
        out.ejected
    );
    assert_eq!(f.retired.len(), 1, "{:?}", f.retired);
    assert_eq!(f.retired[0].0, 901);
    assert!(f.retired[0].1.contains("HTTP 502"), "{:?}", f.retired);
    assert_eq!(f.comments, vec![1, 2]);
}

#[test]
fn story_2401_open_error_retains_members_for_ambiguous_publication() {
    let mut f = FakeForge::mains(&["m0"]);
    f.open_fails_at = Some(1);
    let mut rails = ForgeRails::new(&mut f, "t".into());
    let out = drive(&mut rails, fms(&[1])).unwrap();
    assert!(out.error.as_deref().unwrap().contains("connection reset"));
    assert!(out.ejected.is_empty());
    assert!(f.retired.is_empty(), "nothing was open");
    assert!(f.comments.is_empty(), "no member ejection notice");
}

#[test]
fn an_unreadable_ci_stops_the_run_instead_of_bisecting_it_as_red() {
    let mut f = FakeForge::mains(&["m0"]);
    f.ci_unreadable = true;
    let mut rails = ForgeRails::new(&mut f, "t".into());
    let out = drive(&mut rails, fms(&[1, 2, 3])).unwrap();
    assert!(out.landed.is_empty());
    let error = out.error.clone().expect("the CI error is in the outcome");
    assert!(error.contains("no CI registered"), "{error}");
    assert_eq!(f.opened, 1, "no rerun or bisect on an infrastructure error");
    assert!(
        out.ejected.is_empty(),
        "unreadable CI does not incriminate members"
    );
    assert!(f.retired.is_empty(), "the train stays open for inspection");
    assert_eq!(f.comments, [901], "only the train receives the pause note");
}

// ─────────────────────────── round-4 review fixes ───────────────────────────

/// The bash gate in merge-hold-gate.yml is the binding members-line parser;
/// `parse_members_line` must accept and refuse exactly the cases it does.
/// tests/test_merge_hold_gate.sh runs the same fixture through the gate.
#[test]
fn parse_members_line_agrees_with_the_bash_gate_on_the_shared_fixture() {
    let fixture =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../tests/fixtures/train-members-lines.txt");
    let text = std::fs::read_to_string(fixture).unwrap();
    let mut cases = 0;
    for line in text
        .lines()
        .filter(|l| !l.is_empty() && !l.starts_with('#'))
    {
        let (want, value) = line.split_once('\t').expect("<want>\\t<value>");
        let value = value.replace("<CR>", "\r");
        let body = format!("Train.\n\n{MEMBERS_LINE} {value}");
        let accepted = parse_members_line(&body).is_some();
        assert_eq!(accepted, want == "0", "members line {value:?}");
        cases += 1;
    }
    assert!(cases >= 10, "the fixture read only {cases} cases");
}

/// The reviewer's case: title `feat: X` with no ID, branch `claude/story-1`,
/// head commit `feat: X (STORY-1)`. Ship's derivation equals the commit
/// subject and returns `None`; the car must keep `(STORY-1)`.
#[test]
fn a_car_keeps_the_head_commits_spec_id_when_ship_derives_no_subject() {
    let commit = "feat: X (STORY-1)\n\nthe work";
    let tmp = repo_with_specs(&["STORY-1"]);
    // Ship's own derivation (TASK-2272: driven, not re-implemented): equal to
    // the commit's subject, so it returns None and leaves it to the merge.
    let (returned, _) = crate::pr_cmd::derive_pr_ship_squash_subject_from_message(
        tmp.path(),
        &ship_meta("feat: X"),
        "claude/story-1",
        commit,
        false,
    )
    .unwrap();
    assert_eq!(returned, None, "the scenario must reach the fallback");
    let subject = member_squash_subject(returned, commit, "feat: X");
    assert_eq!(subject, "feat: X (STORY-1)");
    let car = car_message(&Member {
        coverage_baseline: None,
        gate_audit: None,
        cover: None,
        pr: 9,
        head: "a".repeat(40),
        subject,
        body: String::new(),
        release: None,
    });
    let first = car.lines().next().unwrap();
    assert!(
        first.contains("(STORY-1)") && first.ends_with("(#9)"),
        "{first}"
    );
    // A derived subject still wins, and an unreadable head falls to the title.
    assert_eq!(
        member_squash_subject(Some("s (TASK-1)".into()), commit, "t"),
        "s (TASK-1)"
    );
    assert_eq!(member_squash_subject(None, "", "feat: X"), "feat: X");
}

/// `main` plus an `.aida-store` holding `ids`, so ship's derivation can
/// recognise them.
fn repo_with_specs(ids: &[&str]) -> tempfile::TempDir {
    let tmp = repo();
    let requirements = ids
        .iter()
        .map(|id| {
            let mut req = aida_core::Requirement::new(id.to_string(), String::new());
            req.spec_id = Some(id.to_string());
            req.req_type = aida_core::RequirementType::Story;
            req.status = aida_core::RequirementStatus::InProgress;
            req
        })
        .collect();
    let backend = crate::test_env::home_fixture_backend(&tmp.path().join(".aida-store")).unwrap();
    aida_core::DatabaseBackend::save(
        &backend,
        &aida_core::RequirementsStore {
            requirements,
            ..Default::default()
        },
    )
    .unwrap();
    tmp
}

fn ship_meta(title: &str) -> crate::pr_cmd::PrShipMetadata {
    crate::pr_cmd::PrShipMetadata {
        title: title.to_string(),
        body: String::new(),
        number: None,
    }
}

/// TASK-2272 (TASK-2271): the merge seat's checkout holds a stale local
/// branch of the same name. With no usable title (the GitLab metadata path)
/// the subject comes from the commit, and that commit is the gated head sha,
/// so the car carries its `(STORY-1)`, never the stale `(STORY-2)`.
// trace:TASK-2272 | ai:claude
#[test]
fn a_car_reads_its_subject_at_the_approved_head_not_a_stale_local_branch() {
    let tmp = repo_with_specs(&["STORY-1", "STORY-2"]);
    let r = tmp.path();
    git(r, &["checkout", "--quiet", "-b", "feature-x", "main"]);
    write(r, "f.txt", "old\n");
    let stale = commit(r, "feat: old (STORY-2)");
    write(r, "f.txt", "new\n");
    let head = commit(r, "feat: X (STORY-1)");
    git(r, &["checkout", "--quiet", "main"]);
    git(r, &["branch", "--quiet", "-f", "feature-x", &stale]);

    let subject = member_subject_at_head(r, r, &ship_meta(""), "feature-x", &head).unwrap();
    assert!(subject.contains("(STORY-1)"), "{subject}");
    assert!(!subject.contains("STORY-2"), "{subject}");
    // The branch-based read this replaces lands on the stale commit.
    let (derived, _) =
        crate::pr_cmd::derive_pr_ship_squash_subject_from(r, &ship_meta(""), "feature-x", false)
            .unwrap();
    let branch_msg = crate::pr_cmd::branch_head_commit_message(r, "feature-x").unwrap();
    let old = member_squash_subject(derived, &branch_msg, "");
    assert!(
        old.contains("STORY-2"),
        "the fixture must reproduce the bug: {old}"
    );

    // An unreadable head fails closed instead of falling back to the branch.
    let err = member_subject_at_head(r, r, &ship_meta("feat: X"), "feature-x", &"0".repeat(40))
        .unwrap_err();
    assert!(err.contains("could not be read"), "{err}");
}

/// TASK-2272 (TASK-1-468): the PRs named on the command line are the ones a
/// terminal's consent covers; `--all-ready` names none.
// trace:TASK-2272 | ai:claude
#[test]
fn only_prs_named_on_the_command_line_get_terminal_consent() {
    let opts = |all_ready| TrainOptions {
        prs: &[1],
        all_ready,
        dry_run: true,
        local_ci: None,
        max: 10,
        no_pull: true,
    };
    assert!(prs_named_on_command_line(&opts(false)));
    assert!(!prs_named_on_command_line(&opts(true)));
    assert!(tty_consents(true, prs_named_on_command_line(&opts(false))));
    assert!(!tty_consents(true, prs_named_on_command_line(&opts(true))));
}

#[test]
fn the_train_refuses_inside_a_standalone_implementer() {
    crate::standalone_implementer::TEST_MARKER
        .with(|m| *m.borrow_mut() = Some("01lease".to_string()));
    let err = pr_train_handler(&TrainOptions {
        prs: &[1],
        all_ready: false,
        dry_run: true,
        local_ci: None,
        max: 10,
        no_pull: true,
    })
    .unwrap_err();
    crate::standalone_implementer::TEST_MARKER.with(|m| *m.borrow_mut() = None);
    let text = format!("{err:#}");
    assert!(text.contains("`aida pr train` is refused"), "{text}");
    assert!(
        text.contains(crate::standalone_implementer::MARKER_ENV),
        "{text}"
    );
}

/// A human at a terminal consents only to the PRs they named; one swept in
/// by `--all-ready` needs a mandate for a supervised spec.
#[test]
fn the_terminal_bypass_covers_named_prs_only() {
    assert!(tty_consents(true, true));
    assert!(
        !tty_consents(true, false),
        "--all-ready gets no TTY consent"
    );
    assert!(!tty_consents(false, true));
    // What the gate sees for a swept-in supervised member with a human at
    // the terminal and no mandate: refused.
    let mut c = FakeChecks::shipping("TASK-9", &[], Some(aida_core::ExecutionMode::Guided));
    c.tty = tty_consents(true, false);
    let why = gate_member_with(&mut c, "main", 41).unwrap_err();
    assert!(why.contains("TASK-9 is marked"), "{why}");
    // The same member, swept in under a covering mandate, lands.
    let mut c = FakeChecks::shipping("TASK-9", &[], Some(aida_core::ExecutionMode::Guided));
    c.tty = tty_consents(true, false);
    c.mandate = Ok(fake_cover());
    assert!(gate_member_with(&mut c, "main", 41).is_ok());
}

// ── BUG-2214: the train releases a member's hold under the mandate ──────────

/// A member admitted with a hold to release at land time.
fn covered_member(pr: u64) -> Member {
    let mut m = member(pr, &format!("head{pr}"), "s");
    m.release = Some(fake_cover());
    m
}

// trace:BUG-2214.ac2ec1b2 | ai:claude
#[test]
fn bug_2214_gate_defers_a_held_member_to_the_mandate_cover() {
    // No active mandate: the refusal is byte-identical to before.
    let mut c = FakeChecks::new();
    c.hold = Some("supervised spec needs a human".into());
    let why = gate_member_with(&mut c, "main", 41).unwrap_err();
    assert_eq!(
        why,
        "it is under a merge hold (supervised spec needs a human); the train never releases a hold"
    );
    assert!(
        !c.calls.contains(&"mandate"),
        "no cover read without a mandate"
    );

    // Active covering mandate: admitted, carrying the cover for the land step.
    let mut c = FakeChecks::new();
    c.hold = Some("supervised spec needs a human".into());
    c.mandate_active = true;
    c.mandate = Ok(fake_cover());
    let m = gate_member_with(&mut c, "main", 41).unwrap();
    assert_eq!(m.release, Some(fake_cover()));

    // Active mandate whose cover refuses: the hold stays, the reason names both.
    let mut c = FakeChecks::new();
    c.hold = Some("supervised spec needs a human".into());
    c.mandate_active = true;
    c.mandate = Err(Some("TASK-9 is in an excluded class".into()));
    let why = gate_member_with(&mut c, "main", 41).unwrap_err();
    assert!(why.contains("it is under a merge hold"), "{why}");
    assert!(why.contains("TASK-9 is in an excluded class"), "{why}");

    c.mandate = Err(Some(MemberGateError::Unavailable(
        "unreadable exclusion history".into(),
    )));
    let row = check::check_one(&mut c, "main", 41, Ok(None));
    let json = check::render_json(Some("main"), &[row]);
    assert_eq!(json["prs"][0]["evidence"], "unavailable");
    assert!(json["prs"][0]["reason"]
        .as_str()
        .unwrap()
        .contains("unreadable exclusion history"));
}

// trace:BUG-2214.ac2ec1b2 | ai:claude
#[test]
fn bug_2214_one_cover_read_serves_the_supervised_gate_and_the_hold() {
    let mut c = FakeChecks::shipping("TASK-9", &[], Some(aida_core::ExecutionMode::Guided));
    c.hold = Some("supervised spec".into());
    c.mandate_active = true;
    c.mandate = Ok(fake_cover());
    let m = gate_member_with(&mut c, "main", 41).unwrap();
    assert_eq!(m.release, Some(fake_cover()));
    assert_eq!(c.calls.iter().filter(|s| **s == "mandate").count(), 1);
}

// trace:BUG-2214.acd6c45c | ai:claude
#[test]
fn bug_2214_a_label_only_hold_stays_human_even_under_a_mandate() {
    let mut c = FakeChecks::new();
    c.mandate_active = true;
    c.mandate = Ok(fake_cover());
    c.labels = Ok(Some(crate::merge_hold::PinnedChange {
        merged: false,
        state: crate::merge_hold::ChangeState::Open,
        head_sha: None,
        hold_label: true,
        recorded_label: false,
        cleared_label: false,
    }));
    let why = gate_member_with(&mut c, "main", 41).unwrap_err();
    assert!(why.contains("the train never releases a hold"), "{why}");
}

// trace:BUG-2214.acd6c45c | ai:claude
#[test]
fn bug_2214_train_ci_tolerates_only_a_covered_hold_gate_red() {
    use crate::ci_gate::CheckRow;
    let row = |name: &str, bucket: &str| CheckRow {
        name: name.into(),
        workflow: "w".into(),
        bucket: bucket.into(),
        run_id: None,
        job_id: None,
    };
    let pinned = |hold: bool, recorded: bool, cleared: bool| crate::merge_hold::PinnedChange {
        merged: false,
        state: crate::merge_hold::ChangeState::Open,
        head_sha: None,
        hold_label: hold,
        recorded_label: recorded,
        cleared_label: cleared,
    };
    let car = |m: &Member| Car {
        member: m.clone(),
        commit: "c".into(),
        patch_id: "p".into(),
        row_merged: Vec::new(),
    };
    let covered = vec![car(&covered_member(7))];
    let plain = vec![car(&member(7, "head7", "s"))];
    let red = vec![
        row("build", "pass"),
        row(crate::ci_gate::HOLD_GATE_CHECK, "fail"),
    ];
    // The one tolerated shape: only the hold gate is red, the member is
    // admitted for release, and its live labels show exactly a live hold.
    assert!(hold_gate_tolerance(&red, &covered, |_| Ok(Some(pinned(
        true, true, false
    )))));
    // A held member the mandate does not cover stays red.
    assert!(!hold_gate_tolerance(&red, &plain, |_| Ok(Some(pinned(
        true, true, false
    )))));
    // Any other red check stays red.
    let two_red = vec![
        row("build", "fail"),
        row(crate::ci_gate::HOLD_GATE_CHECK, "fail"),
    ];
    assert!(!hold_gate_tolerance(&two_red, &covered, |_| Ok(Some(
        pinned(true, true, false)
    ))));
    // A BUG-1693 pair-rule failure stays red.
    assert!(!hold_gate_tolerance(&red, &covered, |_| Ok(Some(pinned(
        false, true, false
    )))));
    // Unreadable or missing labels fail closed.
    assert!(!hold_gate_tolerance(&red, &covered, |_| Err(
        "api down".into()
    )));
    assert!(!hold_gate_tolerance(&red, &covered, |_| Ok(None)));
    // A green hold gate is not this tolerance's business.
    let green = vec![row(crate::ci_gate::HOLD_GATE_CHECK, "pass")];
    assert!(!hold_gate_tolerance(&green, &covered, |_| Ok(Some(
        pinned(false, false, false)
    ))));
}

// trace:BUG-2214.ac2ec1b2 | ai:claude
#[test]
fn bug_2214_land_releases_covered_holds_then_merges() {
    let covered = covered_member(7);
    let mut f = FakeForge::mains(&["base"]);
    f.gates.insert(7, Ok(covered.clone()));
    f.gate_green = true;
    let mut rails = ForgeRails::new(&mut f, "s".into());
    let out = drive(&mut rails, vec![covered]).unwrap();
    assert_eq!(
        out.landed.iter().map(|(pr, _)| *pr).collect::<Vec<_>>(),
        [7]
    );
    assert_eq!(f.released, [7]);
    assert_eq!(f.gate_checked_covers, [fake_cover().id]);
    assert!(f.rearmed.is_empty(), "{:?}", f.rearmed);
}

// trace:STORY-2733 | ai:codex
#[test]
fn mandate_train_rebuilds_changed_audit_before_releasing_holds() {
    use crate::gate::mandate_gates::{GateMatch, PathSource};
    let mut old = covered_member(7);
    old.release.as_mut().unwrap().gate_match = Some(GateMatch {
        path: "aida-cli-lib/src/gate/mandate.rs".into(),
        entry: "aida-cli-lib/src/gate/".into(),
        source: PathSource::BuiltIn,
    });
    old.gate_audit = old.release.as_ref().unwrap().gate_audit();
    for change in ["mandate", "entry", "source", "removed"] {
        let mut fresh = old.clone();
        let cover = fresh.release.as_mut().unwrap();
        match change {
            "mandate" => cover.id = "replacement-mandate".into(),
            "entry" => cover.gate_match.as_mut().unwrap().entry = "aida-cli-lib/".into(),
            "source" => cover.gate_match.as_mut().unwrap().source = PathSource::Operator,
            "removed" => cover.gate_match = None,
            _ => unreachable!(),
        }
        fresh.gate_audit = cover.gate_audit();
        let mut f = FakeForge::mains(&["base"]);
        f.gates.insert(7, Ok(fresh.clone()));
        f.gate_green = true;
        let mut rails = ForgeRails::new(&mut f, "mandate-audit".into());
        let built = rails.build("base", &[old.clone()]).unwrap();
        assert_eq!(rails.test(&[built.clone()]).unwrap(), [CiVerdict::Green]);
        assert!(
            matches!(rails.land(&built).unwrap(), Landing::Refused(ref ejected)
                if ejected.len() == 1 && ejected[0].reason.contains("mandate audit changed")),
            "{change}"
        );
        drop(rails);
        assert!(f.released.is_empty(), "{change}");
        assert!(f.merged.is_empty(), "{change}");
        let mut rails = ForgeRails::new(&mut f, "mandate-audit-rebuilt".into());
        let rebuilt = rails.build("base", &[fresh]).unwrap();
        rails.test(&[rebuilt.clone()]).unwrap();
        assert!(
            matches!(rails.land(&rebuilt).unwrap(), Landing::Landed(_)),
            "{change}"
        );
        drop(rails);
        assert_eq!(f.released, [7], "{change}");
    }
}

// trace:BUG-2214.ac2ec1b2 | ai:claude
#[test]
fn bug_2214_a_failed_release_rearms_the_already_released_and_ejects() {
    let (seven, eight) = (covered_member(7), covered_member(8));
    let mut f = FakeForge::mains(&["base"]);
    f.gates.insert(7, Ok(seven.clone()));
    f.gates.insert(8, Ok(eight.clone()));
    f.release_fails_for = Some(8);
    f.gate_green = true;
    let mut rails = ForgeRails::new(&mut f, "s".into());
    let out = drive(&mut rails, vec![seven, eight]).unwrap();
    let ejected: Vec<_> = out.ejected.iter().filter(|e| e.pr == 8).collect();
    assert_eq!(ejected.len(), 1, "{:?}", out.ejected);
    assert!(
        ejected[0]
            .reason
            .contains("its merge-hold was not released"),
        "{}",
        ejected[0].reason
    );
    assert!(
        ejected[0].reason.contains("re-armed"),
        "{}",
        ejected[0].reason
    );
    // PR-7's hold was released before PR-8 failed, re-armed, then released
    // again when PR-7 landed alone.
    assert_eq!(
        out.landed.iter().map(|(pr, _)| *pr).collect::<Vec<_>>(),
        [7]
    );
    assert!(f.rearmed.contains(&7), "{:?}", f.rearmed);
}

// trace:BUG-2214.ac2ec1b2 | ai:claude
#[test]
fn bug_2214_a_red_hold_gate_after_release_rearms_and_rebuilds() {
    let covered = covered_member(7);
    let mut f = FakeForge::mains(&["base"]);
    f.gates.insert(7, Ok(covered.clone()));
    // gate_green stays false: the gate never re-runs green after the release.
    let mut rails = ForgeRails::new(&mut f, "s".into());
    let out = drive(&mut rails, vec![covered]).unwrap();
    assert!(out.landed.is_empty(), "{:?}", out.landed);
    assert!(!f.released.is_empty());
    assert_eq!(f.rearmed, f.released, "every release was re-armed");
    assert!(f.merged.is_empty(), "{:?}", f.merged);
}

// trace:BUG-2214.ac2ec1b2 | ai:claude
#[test]
fn bug_2214_main_moving_after_the_release_rearms_then_lands_on_rebuild() {
    let covered = covered_member(7);
    let mut f = FakeForge::mains(&["base", "base", "moved"]);
    f.gates.insert(7, Ok(covered.clone()));
    f.gate_green = true;
    let mut rails = ForgeRails::new(&mut f, "s".into());
    let out = drive(&mut rails, vec![covered]).unwrap();
    assert_eq!(
        out.landed.iter().map(|(pr, _)| *pr).collect::<Vec<_>>(),
        [7]
    );
    assert_eq!(f.released, [7, 7], "released, re-armed, released again");
    assert_eq!(f.rearmed, [7]);
}

// trace:BUG-2433 | ai:claude
#[test]
fn bug_2433_a_merge_error_after_the_forge_merged_lands_every_member() {
    let mut f = FakeForge::mains(&["m0"]);
    f.merge_fails = true;
    f.after_merge_error = MergeErrorVerdict::Landed;
    f.on_main = vec![
        ("Lcar1".into(), "m0".into()),
        ("Lcar2".into(), "Lcar1".into()),
    ];
    let mut rails = ForgeRails::new(&mut f, "t".into());
    let out = drive(&mut rails, fms(&[1, 2])).unwrap();
    assert!(out.error.is_none(), "{:?}", out.error);
    assert!(out.ejected.is_empty(), "{:?}", out.ejected);
    // drive() records each car's built commit; the rails record what main got.
    assert_eq!(
        out.landed,
        vec![(1, "car1".to_string()), (2, "car2".to_string())]
    );
    assert_eq!(
        rails.landed_on_main,
        vec![(1, "Lcar1".to_string()), (2, "Lcar2".to_string())]
    );
    assert!(
        rails
            .warnings
            .iter()
            .any(|w| w.contains("HTTP 502") && w.contains("landed")),
        "{:?}",
        rails.warnings
    );
    drop(rails);
    assert_eq!(f.landed_members, vec![1, 2], "members close with pointers");
    assert!(f.retired.is_empty(), "{:?}", f.retired);
}

// trace:BUG-2433 | ai:claude
#[test]
fn bug_2433_a_merged_hold_release_is_not_rearmed() {
    let covered = covered_member(7);
    let mut f = FakeForge::mains(&["base"]);
    f.gates.insert(7, Ok(covered.clone()));
    f.gate_green = true;
    f.merge_fails = true;
    f.after_merge_error = MergeErrorVerdict::Landed;
    f.on_main = vec![("Lcar7".into(), "base".into())];
    let mut rails = ForgeRails::new(&mut f, "s".into());
    let out = drive(&mut rails, vec![covered]).unwrap();
    assert!(out.error.is_none(), "{:?}", out.error);
    assert_eq!(
        out.landed.iter().map(|(pr, _)| *pr).collect::<Vec<_>>(),
        [7]
    );
    assert!(
        f.rearmed.is_empty(),
        "a landed member's hold stays released"
    );
}

// trace:BUG-2433 | ai:claude
#[test]
fn bug_2433_merged_at_tip_reads_the_post_error_state() {
    use crate::forge::ChangeState::*;
    assert_eq!(merged_at_tip(Some((&Merged, "tip")), "tip"), Some(true));
    assert_eq!(merged_at_tip(Some((&Merged, "other")), "tip"), Some(false));
    assert_eq!(merged_at_tip(Some((&Closed, "tip")), "tip"), Some(false));
    assert_eq!(merged_at_tip(Some((&Open, "tip")), "tip"), None);
    assert_eq!(merged_at_tip(None, "tip"), None);
}

// trace:BUG-2433 | ai:claude
#[test]
fn bug_2433_main_carries_tip_needs_a_moved_main_with_the_tip_tree() {
    // The forge-silent proof: main moved off the base and holds the tip tree.
    assert!(main_carries_tip("m1", "m0", Some("T"), Some("T")));
    // Main never moved: nothing landed, whatever the trees say.
    assert!(!main_carries_tip("m0", "m0", Some("T"), Some("T")));
    // Main moved, but to a different tree.
    assert!(!main_carries_tip("m1", "m0", Some("T"), Some("U")));
    // An unreadable tree proves nothing, even on both sides.
    assert!(!main_carries_tip("m1", "m0", None, None));
    assert!(!main_carries_tip("m1", "m0", None, Some("T")));
}

/// BUG-2433: run `judge_merge_error` over scripted reads; report the verdict,
/// how many reads it took, and whether main was consulted.
fn judge(
    script: Vec<Option<(crate::forge::ChangeState, &str)>>,
    on_main: bool,
) -> (MergeErrorVerdict, u32, bool) {
    let mut reads = 0;
    let mut consulted = false;
    let verdict = judge_merge_error(
        3,
        "tip",
        |attempt| {
            reads += 1;
            script[attempt as usize].map(|(s, h)| (s, h.to_string()))
        },
        || {
            consulted = true;
            on_main
        },
    );
    (verdict, reads, consulted)
}

// trace:BUG-2433 | ai:claude
#[test]
fn bug_2433_judge_merge_error_trusts_the_forge_and_fails_closed() {
    use crate::forge::ChangeState::*;
    use MergeErrorVerdict::*;
    // A definite forge answer stops the reads; main is never consulted.
    assert_eq!(
        judge(vec![None, Some((Merged, "tip")), None], false),
        (Landed, 2, false)
    );
    assert_eq!(
        judge(vec![Some((Merged, "other")), None, None], true),
        (NotLanded, 1, false)
    );
    assert_eq!(
        judge(vec![Some((Closed, "tip")), None, None], true),
        (NotLanded, 1, false)
    );
    // Forge silent on every read: main's tree is the evidence.
    assert_eq!(judge(vec![None, None, None], true), (Landed, 3, true));
    assert_eq!(judge(vec![None, None, None], false), (NotLanded, 3, true));
    // The forge answered open: main never overrides it. A matching tree is
    // a contradiction for the advisor, not a landing.
    assert_eq!(
        judge(vec![Some((Open, "tip")); 3], true),
        (OpenButOnMain, 3, true)
    );
    assert_eq!(
        judge(vec![None, Some((Open, "tip")), None], true),
        (OpenButOnMain, 3, true)
    );
    assert_eq!(
        judge(vec![Some((Open, "tip")); 3], false),
        (NotLanded, 3, true)
    );
}

// trace:BUG-2433 | ai:claude
#[test]
fn bug_2433_open_but_on_main_is_reported_and_not_landed() {
    let mut f = FakeForge::mains(&["m0"]);
    f.merge_fails = true;
    f.after_merge_error = MergeErrorVerdict::OpenButOnMain;
    let mut rails = ForgeRails::new(&mut f, "t".into());
    let out = drive(&mut rails, fms(&[1, 2])).unwrap();
    let error = out.error.clone().expect("the contradiction stops the run");
    assert!(
        error.contains("still reports train PR") && error.contains("advisor"),
        "{error}"
    );
    assert!(out.landed.is_empty(), "{:?}", out.landed);
    drop(rails);
    assert!(f.landed_members.is_empty(), "members stay open");
}

// trace:BUG-2433 | ai:claude
#[test]
fn bug_2433_a_pre_merge_refusal_surfaces_without_rereads() {
    let mut f = FakeForge::mains(&["m0"]);
    f.merge_refused = true;
    f.after_merge_error = MergeErrorVerdict::Landed;
    let mut rails = ForgeRails::new(&mut f, "t".into());
    let out = drive(&mut rails, fms(&[1])).unwrap();
    let error = out.error.clone().expect("the refusal stops the run");
    assert!(error.contains("under review"), "{error}");
    assert!(out.landed.is_empty(), "{:?}", out.landed);
    drop(rails);
    assert_eq!(
        f.rechecks, 0,
        "a refusal before the merge call is not re-read"
    );
}

// trace:BUG-2433 | ai:claude
#[test]
fn bug_2433_the_forge_merge_call_marker_survives_context() {
    let tagged = anyhow::anyhow!("HTTP 502")
        .context(ForgeMergeCallFailed)
        .context("train PR #9 was not merged");
    assert!(is_forge_merge_call_error(&tagged));
    assert!(!is_forge_merge_call_error(&anyhow::anyhow!("lease lost")));
}

// trace:BUG-2214.ac2ec1b2 | ai:claude
#[test]
fn bug_2214_a_merge_failure_after_the_release_rearms() {
    let covered = covered_member(7);
    let mut f = FakeForge::mains(&["base"]);
    f.gates.insert(7, Ok(covered.clone()));
    f.gate_green = true;
    f.merge_fails = true;
    let mut rails = ForgeRails::new(&mut f, "s".into());
    let out = drive(&mut rails, vec![covered]).unwrap();
    assert!(out.error.is_some(), "the merge failure stops the run");
    assert!(out.landed.is_empty());
    assert_eq!(f.rearmed, f.released, "every release was re-armed");
}

// ── BUG-2220: a PR rides one train at a time ───────────────────────────────

// trace:BUG-2220 | ai:claude
#[test]
fn bug_2220_a_pr_riding_an_open_train_is_refused_naming_it() {
    let open = vec![(
        2890,
        Some(vec![(2864, "aaaa".to_string()), (2869, "bbbb".to_string())]),
    )];
    let why = train_rider_refusal(2869, &open, &[]).unwrap();
    assert!(why.contains("#2890"), "{why}");
    assert!(
        train_rider_refusal(2899, &open, &[]).is_none(),
        "a PR on no train is free to board"
    );
}

// trace:BUG-2220 | ai:claude
#[test]
fn bug_2220_a_pr_on_a_leased_train_is_refused_naming_the_lease() {
    let leased = vec![(2891, Some(vec![(2864, "aaaa".to_string())]))];
    let why = train_rider_refusal(2864, &[], &leased).unwrap();
    assert!(why.contains("#2891") && why.contains("lease"), "{why}");
}

/// A real members line round-trips into the refusal; a malformed line names
/// nobody (blocking every candidate on one bad body would stop all trains).
// trace:BUG-2220 | ai:claude
#[test]
fn bug_2220_members_lines_parse_into_the_gate_and_malformed_names_nobody() {
    let body = format!("CI body\n{MEMBERS_LINE} #12@abc1234, #13@def5678\n");
    let open = vec![(77, parse_members_line(&body))];
    assert!(train_rider_refusal(12, &open, &[]).is_some());
    assert!(train_rider_refusal(13, &open, &[]).is_some());
    assert!(train_rider_refusal(14, &open, &[]).is_none());
    let malformed = vec![(78, parse_members_line("aida-train-members: nonsense"))];
    assert!(train_rider_refusal(12, &malformed, &[]).is_none());
}

/// TASK-1865 fixture: a private live train lease on PR #2891 that is not an
/// open `train/*` PR, and a fake `gh` whose `pr list` returns no open train
/// and whose `pr view 2891` runs `view_script`. Returns what the real
/// `live_trains` lookup made of it.
// trace:TASK-1865 | ai:claude
#[cfg(unix)]
#[allow(clippy::type_complexity)]
fn task_1865_leased_lookup(
    view_script: &str,
) -> (
    Vec<(u64, Option<Vec<(u64, String)>>)>,
    Vec<(u64, Option<Vec<(u64, String)>>)>,
) {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("main");
    write_retry_config(&root);
    let bin = tmp.path().join("bin");
    std::fs::create_dir_all(&bin).unwrap();
    crate::test_exec::write_executable(
        &bin.join("gh"),
        format!(
            "#!/bin/sh\n\
             if [ \"$1\" = pr ] && [ \"$2\" = list ]; then echo '[]'; exit 0; fi\n\
             if [ \"$1\" = pr ] && [ \"$2\" = view ] && [ \"$3\" = 2891 ]; then\n{view_script}\nfi\n\
             echo unexpected gh args: \"$@\" >&2\n\
             exit 1\n"
        ),
    );
    let path = format!(
        "{}:{}",
        bin.display(),
        std::env::var("PATH").unwrap_or_default()
    );
    let _env = crate::test_env::EnvVarsGuard::apply(&[("PATH", Some(path.as_str()))]);
    let _lease = crate::merge_lock::acquire(
        &root,
        "main",
        Some(2891),
        TRAIN_LEASE_NOTE,
        std::time::Duration::ZERO,
    )
    .unwrap();
    let (open, leased, _abandoned) = live_trains(&root).unwrap();
    (open, leased)
}

/// An unreadable leased train body still names nobody (the rider gate fails
/// open, as before), but the failed probe is said on stderr naming the train.
// trace:TASK-1865 | ai:claude
#[cfg(unix)]
#[test]
fn task_1865_an_unreadable_leased_train_warns_and_still_fails_open() {
    if let Some(out) = crate::test_env::run_path_isolated_test_output() {
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            stderr.contains("warning: could not read leased train PR #2891's members"),
            "{stderr}"
        );
        assert!(
            stderr.contains("gh pr view 2891") && stderr.contains("could not resolve PR 2891"),
            "the warning must name the failed probe: {stderr}"
        );
        return;
    }
    let (open, leased) =
        task_1865_leased_lookup("  echo 'GraphQL: could not resolve PR 2891' >&2; exit 1");
    assert!(open.is_empty(), "{open:?}");
    assert_eq!(leased, vec![(2891, None)]);
    assert!(train_rider_refusal(2864, &open, &leased).is_none());
}

/// A readable leased train body keeps refusing its known member, with no
/// failure warning.
// trace:TASK-1865 | ai:claude
#[cfg(unix)]
#[test]
fn task_1865_a_readable_leased_train_refuses_its_member_without_warning() {
    if let Some(out) = crate::test_env::run_path_isolated_test_output() {
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(!stderr.contains("could not read leased train"), "{stderr}");
        return;
    }
    let (open, leased) =
        task_1865_leased_lookup(&format!("  echo '{MEMBERS_LINE} #2864@abc1234'; exit 0"));
    assert!(open.is_empty(), "{open:?}");
    assert_eq!(
        leased,
        vec![(2891, Some(vec![(2864, "abc1234".to_string())]))]
    );
    let why = train_rider_refusal(2864, &open, &leased).unwrap();
    assert!(why.contains("#2891") && why.contains("lease"), "{why}");
    assert!(train_rider_refusal(2899, &open, &leased).is_none());
}

// ── BUG-2219: train network steps retry transient failures ────────────────

/// Fast retry config for the temp repo: 3 attempts, ~1ms backoff.
// trace:BUG-2219 | ai:claude
#[cfg(unix)]
fn write_retry_config(root: &Path) {
    std::fs::create_dir_all(root.join(".aida")).unwrap();
    std::fs::write(
        root.join(".aida/config.toml"),
        "[orchestrator]\nretry_max_attempts = 3\nretry_base_delay_ms = 1\n",
    )
    .unwrap();
}

/// A command that fails `fail_n` times with `msg` on stderr, then succeeds,
/// counting attempts in `counter`.
// trace:BUG-2219 | ai:claude
#[cfg(unix)]
fn flaky_cmd(counter: &Path, fail_n: u32, msg: &str) -> std::process::Command {
    let mut cmd = std::process::Command::new("sh");
    cmd.arg("-c").arg(format!(
        "n=$(cat {c} 2>/dev/null || echo 0); n=$((n+1)); printf %s $n > {c}; \
         if [ $n -le {fail_n} ]; then echo '{msg}' >&2; exit 1; fi; echo ok",
        c = counter.display()
    ));
    cmd
}

#[cfg(unix)]
fn attempts(counter: &Path) -> String {
    std::fs::read_to_string(counter).unwrap_or_default()
}

/// An injected transient failure (the BUG-2219 symptom text) retries and the
/// step then succeeds.
// trace:BUG-2219 | ai:claude
#[cfg(unix)]
#[test]
fn bug_2219_a_transient_network_failure_retries_then_succeeds() {
    let dir = tempfile::tempdir().unwrap();
    write_retry_config(dir.path());
    let counter = dir.path().join("count");
    let out = net_output(dir.path(), "git fetch origin", || {
        flaky_cmd(&counter, 2, "Could not resolve host: github.com")
    })
    .unwrap();
    assert!(out.status.success(), "the retried step must succeed");
    assert_eq!(attempts(&counter), "3", "two failures, then the success");
}

/// A non-transient failure (auth) is returned at once — exactly one attempt.
// trace:BUG-2219 | ai:claude
#[cfg(unix)]
#[test]
fn bug_2219_a_non_transient_failure_never_retries() {
    let dir = tempfile::tempdir().unwrap();
    write_retry_config(dir.path());
    let counter = dir.path().join("count");
    let out = net_output(dir.path(), "gh pr view 1", || {
        flaky_cmd(&counter, 99, "authentication failed")
    })
    .unwrap();
    assert!(!out.status.success());
    assert_eq!(attempts(&counter), "1", "no retry on a permanent failure");
}

/// Retries are bounded; when they run out the failing output comes back so
/// the caller's `ensure!` names the step that failed.
// trace:BUG-2219 | ai:claude
#[cfg(unix)]
#[test]
fn bug_2219_exhausted_retries_return_the_final_failure() {
    let dir = tempfile::tempdir().unwrap();
    write_retry_config(dir.path());
    let counter = dir.path().join("count");
    let out = net_output(dir.path(), "git push origin", || {
        flaky_cmd(&counter, 99, "Connection reset by peer")
    })
    .unwrap();
    assert!(!out.status.success());
    assert_eq!(
        attempts(&counter),
        "3",
        "bounded at the configured attempts"
    );
    assert!(String::from_utf8_lossy(&out.stderr).contains("Connection reset by peer"));
}

/// The train's two network helpers route every fetch/push/gh call through
/// the retry runner.
// trace:BUG-2219 | ai:claude
#[test]
fn bug_2219_train_network_helpers_route_through_the_retry_runner() {
    let train = include_str!("../pr_train.rs");
    let forge = include_str!("../forge.rs");
    // trace:STORY-2401 | ai:codex — inspect the actual delegated body,
    // rather than accidentally matching a neighbouring helper in 700 bytes.
    for (src, name, callee) in [
        (train, "fn gh_stdout(", "crate::forge::train_gh_stdout("),
        (
            train,
            "fn train_policy_read(",
            "crate::forge::train_gh_api_read(",
        ),
        (train, "fn origin_git(", "net_output("),
        (forge, "fn train_gh_stdout(", "crate::pr_train::net_output("),
        (
            forge,
            "fn train_gh_api_read(",
            "crate::pr_train::net_output(",
        ),
    ] {
        let start = src.find(name).expect(name);
        let body = src[start..].split("\n}").next().unwrap();
        assert!(body.contains(callee), "{name} must route through {callee}");
    }
}

// trace:BUG-2401 | ai:codex
fn required_train_rows() -> Vec<crate::ci_gate::CheckRow> {
    (0..7)
        .map(|i| crate::ci_gate::CheckRow {
            name: format!("Build lane {i}"),
            bucket: "pass".into(),
            workflow: "CI".into(),
            run_id: None,
            job_id: None,
        })
        .chain(std::iter::once(crate::ci_gate::CheckRow {
            name: crate::ci_gate::HOLD_GATE_CHECK.into(),
            bucket: "pass".into(),
            workflow: "hold".into(),
            run_id: None,
            job_id: None,
        }))
        .collect()
}

#[test]
// trace:BUG-2401 | ai:codex
fn train_required_aggregate_registration_and_precedence() {
    use crate::ci_gate::{CheckRow, CiGateConfig};
    let required = vec![
        "Build (ubuntu-latest)".into(),
        crate::ci_gate::HOLD_GATE_CHECK.into(),
    ];
    let cfg = CiGateConfig {
        informational_checks: vec!["Build*".into()],
        informational_workflows: vec![],
    };
    let mut rows = required_train_rows();
    // Exact #3202 shape: seven passing lanes plus hold, no protected aggregate.
    assert!(matches!(
        train_ci_readiness(&rows, &required, &cfg, false),
        TrainCiReadiness::Missing(_)
    ));
    // Preserve genuine red-train bisection even before registration.
    rows[0].bucket = "fail".into();
    assert!(matches!(
        train_ci_readiness(&rows, &required, &CiGateConfig::default(), false),
        TrainCiReadiness::Red(_)
    ));
    rows[0].bucket = "pass".into();
    // A held member must never make an absent aggregate green either.
    rows.last_mut().unwrap().bucket = "fail".into();
    assert!(matches!(
        train_ci_readiness(&rows, &required, &cfg, true),
        TrainCiReadiness::Missing(_)
    ));
    rows.push(CheckRow {
        name: required[0].clone(),
        bucket: "pending".into(),
        workflow: "CI".into(),
        run_id: None,
        job_id: None,
    });
    for bucket in ["pending", "unknown"] {
        rows.last_mut().unwrap().bucket = bucket.into();
        assert!(matches!(
            train_ci_readiness(&rows, &required, &cfg, true),
            TrainCiReadiness::Pending(_)
        ));
    }
    // A skipped required check is a terminal refusal naming it, never a wait
    // until the CI ceiling. trace:BUG-2401 | ai:claude
    rows.last_mut().unwrap().bucket = "skipping".into();
    match train_ci_readiness(&rows, &required, &cfg, true) {
        TrainCiReadiness::Refused(why) => {
            assert!(why.contains("skipped: Build (ubuntu-latest)"), "{why}")
        }
        other => panic!("a skipped required check must refuse, got {other:?}"),
    }
    rows.last_mut().unwrap().bucket = "fail".into();
    assert!(matches!(
        train_ci_readiness(&rows, &required, &cfg, true),
        TrainCiReadiness::Red(_)
    ));
    rows.last_mut().unwrap().bucket = "pass".into();
    assert_eq!(
        train_ci_readiness(&rows, &required, &cfg, true),
        TrainCiReadiness::Green
    );
    assert!(matches!(
        train_ci_readiness(&rows, &required, &cfg, false),
        TrainCiReadiness::Red(_)
    ));
    rows[7].bucket = "pass".into();
    rows.push(CheckRow {
        name: "Build informational".into(),
        bucket: "pending".into(),
        workflow: "other".into(),
        run_id: None,
        job_id: None,
    });
    assert_eq!(
        train_ci_readiness(&rows, &required, &cfg, false),
        TrainCiReadiness::Green
    );
    assert!(matches!(
        train_ci_readiness(&[], &[], &cfg, false),
        TrainCiReadiness::Missing(_)
    ));
}

#[test]
// trace:BUG-2401 | ai:codex
fn train_required_ci_live_ports_refuse_stale_and_final_missing() {
    if crate::test_env::run_path_isolated_test() {
        return;
    }
    let root = tempfile::tempdir().unwrap();
    let dir = root.path();
    // Fast transient retries for the policy-read case (BUG-2219 runner).
    write(
        dir,
        ".aida/config.toml",
        "[orchestrator]\nretry_max_attempts = 3\nretry_base_delay_ms = 1\n",
    );
    let gh = dir.join("gh");
    crate::test_exec::write_executable(
        &gh,
        r#"#!/bin/sh
case "$*" in
  'pr view '*)
    if [ -f moving ] && [ -f viewed ]; then cat moved.json; else cat head.json; fi
    touch viewed ;;
  'api repos/{owner}/{repo}/branches/release%2Fnext/protection')
    echo x >> policy-reads
    if [ -f outage ]; then echo 'HTTP 503: 503 Service Unavailable' >&2; exit 1; fi
    if [ -f flaky ]; then rm flaky; echo 'error connecting to api.github.com' >&2; exit 1; fi
    if [ -f unprotected ]; then echo '{"message":"Branch not protected"}'; echo 'gh: Branch not protected (HTTP 404)' >&2; exit 1; fi
    if [ -f unavailable ]; then echo 'HTTP 403' >&2; exit 1; fi; cat protection.json ;;
  'api repos/{owner}/{repo}/rules/branches/release%2Fnext?per_page=100&page='*)
    p=${2##*page=}
    if [ -f "rules-$p.json" ]; then cat "rules-$p.json"; elif [ "$p" = 1 ]; then cat rules.json; else echo '[]'; fi ;;
  'api repos/{owner}/{repo}/actions/runs?head_sha='*) if [ -f runs.json ]; then cat runs.json; else echo '{"total_count":0,"workflow_runs":[]}'; fi ;;
  'pr checks '*) cat rows.json ;;
  'api repos/{owner}/{repo}/actions/jobs/17')
    if [ -f job-denied ]; then echo 'HTTP 403' >&2; exit 1; fi
    cat job.json ;;
  *) echo "unexpected forge call: $*" >&2; exit 1 ;;
esac
"#,
    );
    let path = format!("{}:{}", dir.display(), std::env::var("PATH").unwrap());
    let _env = crate::test_env::EnvVarsGuard::set(&[
        ("PATH", path.as_str()),
        ("AIDA_TEST_GH_BINARY", gh.to_str().unwrap()),
    ]);
    let tip = "a".repeat(40);
    let change = crate::forge::ChangeRef {
        id: 3202,
        url: "fixture".into(),
        branch: "train".into(),
        base: "release/next".into(),
        title: None,
    };
    write(
        dir,
        "head.json",
        &serde_json::json!({"headRefOid":tip,"baseRefName":change.base,"state":"OPEN"}).to_string(),
    );
    write(
        dir,
        "moved.json",
        &serde_json::json!({"headRefOid":"b".repeat(40),"baseRefName":change.base,"state":"OPEN"})
            .to_string(),
    );
    write(
        dir,
        "protection.json",
        r#"{"required_status_checks":{"contexts":["Build (ubuntu-latest)","merge-hold-gate"]}}"#,
    );
    write(dir, "rules.json", "[]");
    let rows_json = |aggregate: Option<&str>| {
        let mut rows: Vec<_> = required_train_rows()
            .into_iter()
            .map(|r| serde_json::json!({"name":r.name,"bucket":r.bucket,"workflow":r.workflow}))
            .collect();
        if let Some(bucket) = aggregate {
            rows.push(
                serde_json::json!({"name":"Build (ubuntu-latest)","bucket":bucket,"workflow":"CI"}),
            );
        }
        serde_json::to_string(&rows).unwrap()
    };
    let forge = crate::forge::forge_for_kind(dir, crate::forge::ForgeKind::GitHub);
    let mut host = LiveTrainForge {
        project_root: dir.into(),
        main_worktree: dir.into(),
        base: change.base.clone(),
        forge: forge.as_ref(),
        named: true,
        dispatch_ctx: None,
        dispatch_abort: None,
    };
    // Delayed registration and settlement at the exact protected train head.
    for (bucket, expected) in [
        (None, "missing"),
        (Some("pending"), "pending"),
        (Some("pass"), "green"),
        (Some("fail"), "red"),
    ] {
        write(dir, "rows.json", &rows_json(bucket));
        let state = host.train_ci_snapshot(&change, &tip, &[]).unwrap();
        assert!(match expected {
            "missing" => matches!(state, TrainCiReadiness::Missing(_)),
            "pending" => matches!(state, TrainCiReadiness::Pending(_)),
            "green" => state == TrainCiReadiness::Green,
            _ => matches!(state, TrainCiReadiness::Red(_)),
        });
    }
    // Unreadable pinned evidence cannot turn a stale failed Build into a bisection.
    write(dir, "runs.json", "invalid JSON");
    let error = host.train_ci_snapshot(&change, &tip, &[]).unwrap_err();
    assert!(error.is::<TrainCiReadError>() && error.to_string().contains("invalid JSON"));
    std::fs::remove_file(dir.join("runs.json")).unwrap();
    // trace:BUG-2671 | ai:codex
    let mut rows: Vec<serde_json::Value> = serde_json::from_str(&rows_json(None)).unwrap();
    rows.extend([
        serde_json::json!({"name":"CI (rest)","bucket":"fail","workflow":"CI",
            "link":"https://github.com/owner/repo/actions/runs/42/job/17"}),
        serde_json::json!({"name":"Build (ubuntu-latest)","bucket":"fail","workflow":"CI",
            "link":"https://github.com/owner/repo/actions/runs/42/job/18"}),
    ]);
    write(dir, "rows.json", &serde_json::to_string(&rows).unwrap());
    write(
        dir,
        "job.json",
        &serde_json::json!({
            "id": 17, "run_id": 42, "name": "CI (rest)", "workflow_name": "CI",
            "head_sha": tip, "status": "completed", "conclusion": "failure",
            "steps": [
                {"name":"Install Linux dependencies","status":"completed","conclusion":"failure"},
                {"name":"Run tests","status":"completed","conclusion":"skipped"},
                {"name":"Test time budget","status":"completed","conclusion":"success"}
            ]
        })
        .to_string(),
    );
    assert!(matches!(
        host.train_ci_snapshot(&change, &tip, &[]).unwrap(),
        TrainCiReadiness::InfraRed(why) if why.contains("Install Linux dependencies")
    ));
    write(dir, "job-denied", "");
    assert!(host
        .train_ci_snapshot(&change, &tip, &[])
        .unwrap_err()
        .is::<TrainCiReadError>());
    std::fs::remove_file(dir.join("job-denied")).unwrap();
    // Initial success does not authorize landing after a later row disappears.
    write(dir, "rows.json", &rows_json(Some("pass")));
    let train = Built {
        base: "base".into(),
        tip: tip.clone(),
        cars: vec![],
        dropped: vec![],
        regen: None,
        regen_refused: None,
    };
    assert!(matches!(
        host.wait_ci(&change, &train).unwrap(),
        CiVerdict::Green
    ));
    write(dir, "rows.json", &rows_json(None));
    assert!(host
        .merge(&change, &tip)
        .unwrap_err()
        .to_string()
        .contains("final CI recheck"));
    write(dir, "unavailable", "");
    assert!(host.train_ci_snapshot(&change, &tip, &[]).is_err());
    std::fs::remove_file(dir.join("unavailable")).unwrap();
    write(
        dir,
        "rules.json",
        r#"[{"type":"required_status_checks","parameters":{"required_status_checks":[{"context":"ruleset-only"}]}}]"#,
    );
    write(dir, "rows.json", &rows_json(Some("pass")));
    assert!(matches!(
        host.train_ci_snapshot(&change, &tip, &[]).unwrap(),
        TrainCiReadiness::Missing(_)
    ));
    write(dir, "rules.json", "{}");
    assert!(host.train_ci_snapshot(&change, &tip, &[]).is_err());
    write(dir, "rules.json", r#"[{"type":"workflows"}]"#);
    assert!(host.train_ci_snapshot(&change, &tip, &[]).is_err());
    write(dir, "rules.json", "[]");
    // A full first page is followed: a required context or an unsupported
    // workflow rule on a later page is never dropped (GitHub pages rules).
    // trace:BUG-2401 | ai:claude
    let full_page = serde_json::to_string(&vec![
        serde_json::json!({"type":"deletion"});
        crate::status_prs::TRAIN_RULE_PAGE_SIZE
    ])
    .unwrap();
    write(dir, "rules-1.json", &full_page);
    write(
        dir,
        "rules-2.json",
        r#"[{"type":"required_status_checks","parameters":{"required_status_checks":[{"context":"page-two-only"}]}}]"#,
    );
    match host.train_ci_snapshot(&change, &tip, &[]).unwrap() {
        TrainCiReadiness::Missing(names) => assert_eq!(names, vec!["page-two-only".to_string()]),
        other => panic!("later-page required check must be missing, got {other:?}"),
    }
    write(dir, "rules-2.json", r#"[{"type":"workflows"}]"#);
    assert!(host.train_ci_snapshot(&change, &tip, &[]).is_err());
    write(dir, "rules-2.json", r#"{"message":"Server Error"}"#);
    assert!(host.train_ci_snapshot(&change, &tip, &[]).is_err());
    // More full pages than the bound: incomplete policy refuses.
    for page in 1..=crate::status_prs::TRAIN_RULE_PAGE_LIMIT {
        write(dir, &format!("rules-{page}.json"), &full_page);
    }
    assert!(host
        .train_ci_snapshot(&change, &tip, &[])
        .unwrap_err()
        .to_string()
        .contains("policy incomplete"));
    for page in 1..=crate::status_prs::TRAIN_RULE_PAGE_LIMIT {
        std::fs::remove_file(dir.join(format!("rules-{page}.json"))).unwrap();
    }
    write(
        dir,
        "protection.json",
        r#"{"required_status_checks":{"contexts":[42]}}"#,
    );
    assert!(host.train_ci_snapshot(&change, &tip, &[]).is_err());
    write(dir, "protection.json", r#"{"required_status_checks":null}"#);
    write(dir, "rows.json", "[]");
    assert!(matches!(
        host.train_ci_snapshot(&change, &tip, &[]).unwrap(),
        TrainCiReadiness::Unregistered
    ));
    write(dir, "rows.json", &rows_json(Some("pass")));
    assert_eq!(
        host.train_ci_snapshot(&change, &tip, &[]).unwrap(),
        TrainCiReadiness::Green
    );
    // GitHub omits `required_status_checks` on a protected branch with no
    // status-check requirement: absent reads as nothing required, like null;
    // a present but malformed section still refuses. trace:BUG-2401 | ai:claude
    write(
        dir,
        "protection.json",
        r#"{"url":"fixture","enforce_admins":{"enabled":true}}"#,
    );
    assert_eq!(
        host.train_ci_snapshot(&change, &tip, &[]).unwrap(),
        TrainCiReadiness::Green
    );
    write(
        dir,
        "protection.json",
        r#"{"required_status_checks":{"contexts":"Build"}}"#,
    );
    assert!(host.train_ci_snapshot(&change, &tip, &[]).is_err());
    // The 'Branch not protected' 404 is a positive "nothing required" (rules
    // still apply); every other protection failure stays unknown above.
    write(dir, "unprotected", "");
    assert_eq!(
        host.train_ci_snapshot(&change, &tip, &[]).unwrap(),
        TrainCiReadiness::Green
    );
    std::fs::remove_file(dir.join("unprotected")).unwrap();
    // One transient policy-read failure is retried (BUG-2219) and the CI
    // wait carries on to green instead of stopping the run.
    write(dir, "protection.json", r#"{"required_status_checks":null}"#);
    write(dir, "flaky", "");
    assert!(matches!(
        host.wait_ci(&change, &train).unwrap(),
        CiVerdict::Green
    ));
    assert!(!dir.join("flaky").exists(), "the transient failure was hit");
    // A policy outage beyond the runner's own 3 attempts keeps the wait alive;
    // the policy is then read once for the rest of the wait. A refusal ends it.
    // trace:BUG-2939 | ai:claude
    let sleeps = std::cell::Cell::new(0);
    write(dir, "outage", "");
    write(dir, "policy-reads", "");
    write(dir, "rows.json", &rows_json(Some("pending")));
    let verdict = host.wait_github_ci(
        &change,
        &train,
        || 0,
        |_| {
            sleeps.set(sleeps.get() + 1);
            match sleeps.get() {
                1 => std::fs::remove_file(dir.join("outage")).unwrap(),
                _ => write(dir, "rows.json", &rows_json(Some("pass"))),
            }
        },
    );
    assert_eq!((verdict.unwrap(), sleeps.get()), (CiVerdict::Green, 2));
    let reads = std::fs::read_to_string(dir.join("policy-reads")).unwrap();
    assert_eq!(reads.lines().count(), 4, "3 failed attempts, 1 good read");
    write(dir, "unavailable", "");
    let refused = host.wait_github_ci(&change, &train, || 0, |_| panic!("a refusal must not wait"));
    assert!(!refused.unwrap_err().is::<TrainCiReadError>());
    std::fs::remove_file(dir.join("unavailable")).unwrap();
    std::fs::remove_file(dir.join("viewed")).unwrap();
    write(dir, "moving", "");
    assert!(host
        .train_ci_snapshot(&change, &tip, &[])
        .unwrap_err()
        .to_string()
        .contains("changed"));
    assert!(host.merge(&change, &tip).is_err());
}

fn train_ci_readiness(
    rows: &[crate::ci_gate::CheckRow],
    required: &[String],
    cfg: &crate::ci_gate::CiGateConfig,
    tolerate_hold: bool,
) -> TrainCiReadiness {
    super::train_ci_readiness(rows, required, cfg, tolerate_hold, |_| Ok(None)).unwrap()
}

// trace:BUG-2401 | ai:claude
fn bug2401_row(name: &str, bucket: &str) -> crate::ci_gate::CheckRow {
    crate::ci_gate::CheckRow {
        name: name.into(),
        bucket: bucket.into(),
        workflow: "CI".into(),
        run_id: None,
        job_id: None,
    }
}

// trace:BUG-2671 | ai:codex
#[test]
fn bug2671_only_pinned_pre_test_infrastructure_failure_retries() {
    let mut rows = crate::ci_gate::parse_check_rows(
        r#"[
            {"name":"CI (lib-0)","bucket":"fail","workflow":"CI",
             "link":"https://github.com/owner/repo/actions/runs/42/job/17"},
            {"name":"Build (ubuntu-latest)","bucket":"fail","workflow":"CI",
             "link":"https://github.com/owner/repo/actions/runs/42/job/18"}
        ]"#,
    )
    .unwrap();
    let mut job = serde_json::json!({
        "id": 17, "run_id": 42, "name": "CI (lib-0)", "workflow_name": "CI",
        "head_sha": "expected", "status": "completed", "conclusion": "failure",
        "steps": [
            {"name":"Install Linux dependencies","status":"completed","conclusion":"cancelled"},
            {"name":"Run tests","status":"completed","conclusion":"skipped"}
        ]
    });
    let readiness = |rows: &[crate::ci_gate::CheckRow], job: &serde_json::Value| {
        super::train_ci_readiness(rows, &[], &Default::default(), false, |row| {
            Ok(train_infrastructure_failure(row, "expected", job))
        })
        .unwrap()
    };
    assert!(matches!(
        readiness(&rows, &job),
        TrainCiReadiness::InfraRed(why) if why.contains("Install Linux dependencies")
    ));
    // The dell1 setup steps fail before any test runs. trace:STORY-2695 | ai:claude
    for step in [
        "Adopt host-prepared exact source",
        "Verify self-hosted cargo-nextest location",
    ] {
        job["steps"][0] = serde_json::json!({
            "name": step, "status": "completed", "conclusion": "failure"
        });
        assert!(
            matches!(readiness(&rows, &job), TrainCiReadiness::InfraRed(why) if why.contains(step)),
            "{step}"
        );
    }
    job["steps"][0] = serde_json::json!({
        "name": "Run actions/checkout@v5", "status": "completed", "conclusion": "failure"
    });
    let TrainCiReadiness::InfraRed(reason) = readiness(&rows, &job) else {
        panic!("a pinned checkout failure with skipped tests should be infrastructure red");
    };
    assert!(reason.contains("Run actions/checkout@v5"));

    let mut script = Script {
        infra_runs: 2,
        infra_reason: Some(reason),
        ..Default::default()
    };
    let outcome = drive(&mut script, ms(&[7])).unwrap();
    assert_eq!(script.tested, vec![vec![7], vec![7]]);
    assert_eq!(outcome.ci_runs, 2);
    assert!(script.landed.is_empty());
    assert_eq!(outcome.ejected.len(), 1);
    assert!(outcome.ejected[0]
        .reason
        .contains("Run actions/checkout@v5"));

    rows.push(bug2401_row("CI (rest)", "pending"));
    assert!(matches!(
        readiness(&rows, &job),
        TrainCiReadiness::Pending(_)
    ));
    rows.last_mut().unwrap().bucket = "fail".into();
    assert!(matches!(readiness(&rows, &job), TrainCiReadiness::Red(_)));
    rows.pop();
    rows[1].run_id = Some("43".into());
    assert!(matches!(readiness(&rows, &job), TrainCiReadiness::Red(_)));
    rows[1].run_id = Some("42".into());
    job["head_sha"] = "different".into();
    assert!(matches!(readiness(&rows, &job), TrainCiReadiness::Red(_)));
    job["head_sha"] = "expected".into();
    job["id"] = 19.into();
    assert!(matches!(readiness(&rows, &job), TrainCiReadiness::Red(_)));
    job["id"] = 17.into();
    job["steps"][1]["conclusion"] = "failure".into();
    assert!(matches!(readiness(&rows, &job), TrainCiReadiness::Red(_)));
    job["steps"][1]["conclusion"] = "skipped".into();
    job["steps"][0]["name"] = "Build all packages".into();
    assert!(matches!(readiness(&rows, &job), TrainCiReadiness::Red(_)));
}

/// A cancelled check is a red with no test result; a failed check is a test
/// red, whatever else was cancelled beside it.
#[test]
// trace:BUG-2577 | ai:claude
fn bug2577_cancel_bucket_is_infra_and_fail_bucket_is_a_test_failure() {
    let cfg = crate::ci_gate::CiGateConfig::default();
    let required = vec!["Build (ubuntu-latest)".to_string()];
    let readiness =
        |rows: &[crate::ci_gate::CheckRow]| train_ci_readiness(rows, &required, &cfg, false);
    let mut rows = required_train_rows();
    rows[2].name = "CI (lib-0)".into();
    rows[2].run_id = Some("42".into());
    rows[2].bucket = "cancel".into();
    match readiness(&rows) {
        TrainCiReadiness::InfraRed(why) => assert!(why.contains("CI (lib-0)"), "{why}"),
        other => panic!("a cancelled lane is not a test failure: {other:?}"),
    }
    // The aggregate goes red whenever a lane is cancelled: still no test result.
    rows.push(bug2401_row("Build (ubuntu-latest)", "fail"));
    assert!(matches!(readiness(&rows), TrainCiReadiness::Red(_)));
    rows.last_mut().unwrap().run_id = Some("42".into());
    assert!(matches!(readiness(&rows), TrainCiReadiness::InfraRed(_)));
    // A lane still running may yet fail: no verdict until it settles.
    rows[4].bucket = "pending".into();
    assert!(matches!(readiness(&rows), TrainCiReadiness::Pending(_)));
    // A failed lane is a test failure, with or without a cancelled sibling.
    rows[4].bucket = "fail".into();
    match readiness(&rows) {
        TrainCiReadiness::Red(why) => assert!(why.contains("Build lane 4"), "{why}"),
        other => panic!("a failed lane is a test failure: {other:?}"),
    }
    rows[2].bucket = "pass".into();
    assert!(matches!(readiness(&rows), TrainCiReadiness::Red(_)));
    // The aggregate failing with no cancelled check is an ordinary red.
    rows[4].bucket = "pass".into();
    assert!(matches!(readiness(&rows), TrainCiReadiness::Red(_)));
}

/// An aggregate that registers only after its lanes finish is pending while
/// they run, never missing (and never green); names share one comparator.
#[test]
// trace:BUG-2401 | ai:claude
fn bug2401_absent_aggregate_behind_running_lanes_is_pending() {
    let cfg = crate::ci_gate::CiGateConfig::default();
    let required = vec!["Build (ubuntu-latest)".to_string()];
    let mut rows = required_train_rows();
    rows[3].bucket = "pending".into();
    match train_ci_readiness(&rows, &required, &cfg, false) {
        TrainCiReadiness::Pending(names) => {
            assert_eq!(names[0], "Build summary appears after all shards finish")
        }
        other => panic!("absent aggregate behind a running lane: {other:?}"),
    }
    rows[3].bucket = "pass".into();
    assert!(matches!(
        train_ci_readiness(&rows, &required, &cfg, false),
        TrainCiReadiness::Missing(_)
    ));
    // Case differences neither leave a present check "missing" nor skip it.
    rows.push(bug2401_row("build (UBUNTU-latest)", "pending"));
    assert!(matches!(
        train_ci_readiness(&rows, &required, &cfg, false),
        TrainCiReadiness::Pending(_)
    ));
    rows.last_mut().unwrap().bucket = "pass".into();
    assert_eq!(
        train_ci_readiness(&rows, &required, &cfg, false),
        TrainCiReadiness::Green
    );
}

/// The wait loop: a long-lane build (aggregate absent behind pending lanes
/// for well over 600s) still ends green; the 600s registration bound starts
/// only once every observed row has settled.
#[test]
// trace:BUG-2401 | ai:claude
fn bug2401_wait_loop_bounds_registration_only_after_lanes_settle() {
    let pending = || TrainCiReadiness::Pending(vec!["Build (ubuntu-latest)".into()]);
    let missing = || TrainCiReadiness::Missing(vec!["Build (ubuntu-latest)".into()]);
    let run = |script: Vec<TrainCiReadiness>, settle_limit: u64| {
        let mut script = script.into_iter();
        let clock = std::cell::Cell::new(0u64);
        wait_train_ci(
            3206,
            settle_limit,
            || Ok(script.next().expect("the loop must not outlive its script")),
            || clock.get(),
            |secs| clock.set(clock.get() + secs),
        )
    };
    // ~17 minutes of lanes with no aggregate row, then it registers green.
    let mut long = (0..100).map(|_| pending()).collect::<Vec<_>>();
    long.push(TrainCiReadiness::Green);
    assert_eq!(run(long, 3600).unwrap(), CiVerdict::Green);
    // Lanes ran 1000s; the aggregate then stays absent: refused 600s later,
    // not at once (the clock started when the lanes settled).
    let mut late = (0..100).map(|_| pending()).collect::<Vec<_>>();
    late.extend((0..70).map(|_| missing()));
    let err = run(late, 0).unwrap_err().to_string();
    assert!(err.contains("no CI registered within 600s"), "{err}");
    // A run of Missing interrupted by Pending restarts the bound.
    let mut reset = (0..50).map(|_| missing()).collect::<Vec<_>>();
    reset.push(pending());
    reset.extend((0..50).map(|_| missing()));
    reset.push(TrainCiReadiness::Green);
    assert_eq!(run(reset, 0).unwrap(), CiVerdict::Green);
    // Absence never turns green, and the ordinary ceiling still bounds a wait.
    let stuck = (0..100).map(|_| pending()).collect::<Vec<_>>();
    assert!(run(stuck, 500)
        .unwrap_err()
        .to_string()
        .contains("not ready"));
    assert!(matches!(
        run(vec![TrainCiReadiness::Red("x".into())], 0).unwrap(),
        CiVerdict::Red(_)
    ));
    // A refusal stops on the first poll with its reason, well inside the ceiling.
    // trace:BUG-2401 | ai:claude
    let err = run(
        vec![TrainCiReadiness::Refused(
            "required checks were skipped: X".into(),
        )],
        3600,
    )
    .unwrap_err()
    .to_string();
    assert!(
        err.contains("refused: required checks were skipped: X"),
        "{err}"
    );
}

/// Composed live snapshot + wait loop with a mandate-admitted held member:
/// the hold gate fails within seconds while lanes run and the aggregate is
/// unregistered; the train waits, then ends green once the lanes and the
/// aggregate pass (BUG-2214 tolerance). An unadmitted hold is red at once.
#[test]
// trace:BUG-2401 | ai:claude
fn bug2401_held_member_train_waits_through_pending_lanes_to_green() {
    if crate::test_env::run_path_isolated_test() {
        return;
    }
    let root = tempfile::tempdir().unwrap();
    let dir = root.path();
    let gh = dir.join("gh");
    crate::test_exec::write_executable(
        &gh,
        r#"#!/bin/sh
case "$*" in
  'pr view '*) cat head.json ;;
  'api repos/{owner}/{repo}/branches/main/protection') cat protection.json ;;
  'api repos/{owner}/{repo}/rules/branches/main?per_page=100&page='*) echo '[]' ;;
  'api repos/{owner}/{repo}/actions/runs?head_sha='*) echo '{"total_count":0,"workflow_runs":[]}' ;;
  'pr checks '*) n=$(cat poll); cat "rows-$n.json" ;;
  *) echo "unexpected forge call: $*" >&2; exit 1 ;;
esac
"#,
    );
    let path = format!("{}:{}", dir.display(), std::env::var("PATH").unwrap());
    let _env = crate::test_env::EnvVarsGuard::set(&[
        ("PATH", path.as_str()),
        ("AIDA_TEST_GH_BINARY", gh.to_str().unwrap()),
    ]);
    let tip = "c".repeat(40);
    let change = crate::forge::ChangeRef {
        id: 3206,
        url: "fixture".into(),
        branch: "train".into(),
        base: "main".into(),
        title: None,
    };
    write(
        dir,
        "head.json",
        &serde_json::json!({"headRefOid":tip,"baseRefName":"main","state":"OPEN"}).to_string(),
    );
    write(
        dir,
        "protection.json",
        r#"{"required_status_checks":{"contexts":["Build (ubuntu-latest)","merge-hold-gate"]}}"#,
    );
    let rows = |lanes: &str, aggregate: Option<&str>| {
        let mut rows: Vec<_> = (0..7)
            .map(|i| serde_json::json!({"name":format!("Build lane {i}"),"bucket":lanes,"workflow":"CI"}))
            .collect();
        rows.push(serde_json::json!({"name":"merge-hold-gate","bucket":"fail","workflow":"hold"}));
        if let Some(b) = aggregate {
            rows.push(
                serde_json::json!({"name":"Build (ubuntu-latest)","bucket":b,"workflow":"CI"}),
            );
        }
        serde_json::to_string(&rows).unwrap()
    };
    write(dir, "rows-0.json", &rows("pending", None));
    write(dir, "rows-1.json", &rows("pending", None));
    write(dir, "rows-2.json", &rows("pass", Some("pending")));
    write(dir, "rows-3.json", &rows("pass", Some("pass")));
    let forge = crate::forge::forge_for_kind(dir, crate::forge::ForgeKind::GitHub);
    let mut host = LiveTrainForge {
        project_root: dir.into(),
        main_worktree: dir.into(),
        base: "main".into(),
        forge: forge.as_ref(),
        named: true,
        dispatch_ctx: None,
        dispatch_abort: None,
    };
    let car = |m: Member| Car {
        member: m,
        commit: "c".into(),
        patch_id: "p".into(),
        row_merged: Vec::new(),
    };
    let held_labels =
        |_: u64| -> std::result::Result<Option<crate::merge_hold::PinnedChange>, String> {
            Ok(Some(crate::merge_hold::PinnedChange {
                merged: false,
                state: crate::merge_hold::ChangeState::Open,
                head_sha: None,
                hold_label: true,
                recorded_label: true,
                cleared_label: false,
            }))
        };
    let run = |host: &mut LiveTrainForge<'_>, cars: &[Car]| {
        write(dir, "poll", "0");
        let polls = std::cell::Cell::new(0u32);
        wait_train_ci(
            change.id,
            0,
            || host.train_ci_snapshot_with(&change, &tip, cars, None, None, held_labels),
            || u64::from(polls.get()) * 400,
            |_| {
                polls.set(polls.get() + 1);
                write(dir, "poll", &polls.get().to_string());
            },
        )
        .map(|v| (v, polls.get()))
    };
    // Admitted held member: waits through pending lanes (and 1200s of no
    // aggregate), then green once lanes + aggregate pass.
    let covered = vec![car(covered_member(7))];
    assert_eq!(run(&mut host, &covered).unwrap(), (CiVerdict::Green, 3));
    // A held member the mandate does not cover: the hold-gate red is real.
    let plain = vec![car(member(7, "head7", "s"))];
    let (verdict, polls) = run(&mut host, &plain).unwrap();
    assert!(matches!(verdict, CiVerdict::Red(_)), "{verdict:?}");
    assert_eq!(
        polls, 0,
        "an unexplained hold-gate red is red on the first poll"
    );
    // The final merge recheck carries no tolerance: a still-red hold gate
    // (not re-run green after release) refuses.
    assert!(matches!(
        host.train_ci_snapshot(&change, &tip, &[]).unwrap(),
        TrainCiReadiness::Red(_)
    ));
}

// ── BUG-2412: a train PR whose owner died does not block its riders ───────

/// An owner recorded in this process's PID namespace and boot.
// trace:BUG-2412 | ai:claude
fn bug_2412_local_owner(host: &str, pid: u32, start: &str) -> TrainOwner {
    TrainOwner {
        host: host.into(),
        pid,
        start: Some(start.into()),
        pid_ns: aida_core::local_pid_ns(),
        boot: aida_core::local_boot_id(),
    }
}

/// Whether this platform reports a PID namespace and boot id, without which
/// no owner is ever judged dead (so the abandon paths cannot be exercised).
// trace:BUG-2412 | ai:claude
fn bug_2412_identity_readable() -> bool {
    aida_core::local_pid_ns().is_some() && aida_core::local_boot_id().is_some()
}

/// The owner line round-trips, and a body without one (a pre-BUG-2412
/// train, or a hand edit) names no owner.
// trace:BUG-2412 | ai:claude
#[test]
fn bug_2412_owner_line_round_trips_and_a_missing_line_names_nobody() {
    let owner = TrainOwner {
        host: "box".into(),
        pid: 4242,
        start: Some("linux-starttime:77".into()),
        pid_ns: Some("4026531836".into()),
        boot: Some("boot-a".into()),
    };
    let body = format!(
        "Train.\n\n{MEMBERS_LINE} #1@abc1234\n{}\n",
        owner_line(&owner)
    );
    assert_eq!(parse_owner_line(&body), Some(owner.clone()));
    assert_eq!(
        parse_members_line(&body),
        Some(vec![(1, "abc1234".to_string())]),
        "the owner line leaves the members line the merge-hold gate reads intact"
    );
    let no_start = TrainOwner {
        start: None,
        pid_ns: None,
        boot: None,
        ..owner
    };
    assert_eq!(parse_owner_line(&owner_line(&no_start)), Some(no_start));
    assert_eq!(parse_owner_line("Train.\n"), None);
    assert_eq!(
        parse_owner_line(&format!("{OWNER_LINE} host=box pid=x")),
        None
    );
}

/// Only a dead owner in this host's boot and PID namespace makes a train
/// abandoned: this process's own train stays live, and another host's, an
/// ownerless, a foreign-namespace, an unrecorded-namespace or another boot's
/// train keeps blocking (its liveness cannot be read here).
// trace:BUG-2412 | ai:claude
#[test]
fn bug_2412_only_a_dead_same_host_owner_abandons_a_train() {
    let alive = aida_core::liveness::process_identity_is_alive;
    let ours = format!("x\n{}\n", owner_line_for_self());
    let host = crate::coordination::hostname();
    assert_eq!(train_abandoned(&ours, &host, alive), None, "a live owner");
    if !bug_2412_identity_readable() {
        return;
    }
    let dead = bug_2412_local_owner(&host, 999_999_999, "linux-starttime:1");
    let dead_body = format!("x\n{}\n", owner_line(&dead));
    assert_eq!(
        train_abandoned(&dead_body, &host, alive),
        Some(dead.clone())
    );
    assert_eq!(
        train_abandoned(&dead_body, "another-host", alive),
        None,
        "another host's train is never judged from here"
    );
    assert_eq!(train_abandoned("x\n", &host, alive), None, "no owner line");
    // The owner pid was recorded in another sandboxed call's PID namespace:
    // probing it here says nothing, so the train is never closed.
    let foreign_ns = TrainOwner {
        pid_ns: Some("1".into()),
        ..dead.clone()
    };
    assert_eq!(
        train_abandoned(&owner_line(&foreign_ns), &host, alive),
        None,
        "an owner in a foreign PID namespace is unreadable, not dead"
    );
    let unrecorded_ns = TrainOwner {
        pid_ns: None,
        ..dead.clone()
    };
    assert_eq!(
        train_abandoned(&owner_line(&unrecorded_ns), &host, alive),
        None,
        "an owner with no recorded PID namespace is unreadable"
    );
    let other_boot = TrainOwner {
        boot: Some("another-boot".into()),
        ..dead.clone()
    };
    assert_eq!(
        train_abandoned(&owner_line(&other_boot), &host, alive),
        None,
        "an owner from another boot is unreadable"
    );
    let unrecorded_boot = TrainOwner {
        boot: None,
        ..dead.clone()
    };
    assert_eq!(
        train_abandoned(&owner_line(&unrecorded_boot), &host, alive),
        None,
        "an owner with no recorded boot id is unreadable"
    );
    // A recycled pid (alive, but a different start identity) is dead.
    let recycled = bug_2412_local_owner(&host, std::process::id(), "linux-starttime:1");
    if aida_core::liveness::process_start_identity(std::process::id()).is_some() {
        assert!(train_abandoned(&format!("{}\n", owner_line(&recycled)), &host, alive).is_some());
    }
}

/// The observed failure: `aida pr train 3214 3240` was killed mid-run and
/// left train PR #3248 (members #3240) open with no owning process; the next
/// train refused #3240 as "already riding live train PR #3248". Now the
/// lookup reports #3248 abandoned. Unknown cleanup proof stops new admission
/// and leaves #3248 open. An ownerless legacy train, a train owned from another PID
/// namespace, and a dead-owner train still named by a live train lease all
/// keep blocking their riders and are never closed.
// trace:BUG-2412 | ai:claude
#[cfg(unix)]
#[test]
fn story_2401_abandoned_cleanup_unknown_blocks_new_train() {
    if crate::test_env::run_path_isolated_test() {
        return;
    }
    if !bug_2412_identity_readable() {
        return;
    }
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("main");
    write_retry_config(&root);
    crate::test_git::git_command()
        .arg("-C")
        .arg(&root)
        .args(["init", "-q"])
        .status()
        .unwrap();
    let ownership = crate::ownership::store::OwnershipStore::at(root.join(".aida/ownership"));
    let key = crate::ownership::WorkKey::Train {
        train: crate::ownership::dual::change(3248),
    };
    ownership
        .update(
            &key,
            "release",
            crate::ownership::store::Expect::Absent,
            |_| {
                Some((
                    crate::ownership::Ownership {
                        key: key.clone(),
                        generation: 0,
                        holder: None,
                        phase: crate::ownership::Phase::Closed {
                            why: "released".into(),
                        },
                    },
                    None,
                ))
            },
        )
        .unwrap();
    let ended = ownership.load(&key).unwrap().unwrap();
    let dead = bug_2412_local_owner("train-host", 999_999_999, "linux-starttime:1");
    let foreign = TrainOwner {
        pid_ns: Some("1".into()),
        ..dead.clone()
    };
    let rows = serde_json::json!([
        {
            "number": 3248,
            "headRefName": "train/killed-1",
            "body": format!("Train.\n\n{MEMBERS_LINE} #3240@abc1234\n{}\n", owner_line(&dead)),
        },
        {
            "number": 3249,
            "headRefName": "train/legacy-1",
            "body": format!("Train.\n\n{MEMBERS_LINE} #3214@def5678\n"),
        },
        {
            "number": 3250,
            "headRefName": "train/sandboxed-1",
            "body": format!("Train.\n\n{MEMBERS_LINE} #3260@0123abc\n{}\n", owner_line(&foreign)),
        },
        {"number": 3240, "headRefName": "bug-1-work", "body": "member"},
    ]);
    let list = tmp.path().join("list.json");
    std::fs::write(&list, rows.to_string()).unwrap();
    let log = tmp.path().join("gh.log");
    let bin = tmp.path().join("bin");
    std::fs::create_dir_all(&bin).unwrap();
    crate::test_exec::write_executable(
        &bin.join("gh"),
        format!(
            "#!/bin/sh\n\
             echo \"$@\" >> '{log}'\n\
             if [ \"$1\" = pr ] && [ \"$2\" = list ]; then cat '{list}'; exit 0; fi\n\
             if [ \"$1\" = pr ] && [ \"$2\" = close ]; then exit 0; fi\n\
             echo unexpected gh args: \"$@\" >&2\n\
             exit 1\n",
            log = log.display(),
            list = list.display()
        ),
    );
    let path = format!(
        "{}:{}",
        bin.display(),
        std::env::var("PATH").unwrap_or_default()
    );
    let _env = crate::test_env::EnvVarsGuard::apply(&[
        ("PATH", Some(path.as_str())),
        ("AIDA_HOST_OVERRIDE", Some("train-host")),
    ]);
    // A malformed train remains blocking without aborting observation of the others.
    // trace:STORY-2325 | ai:codex
    std::fs::write(
        ownership.path_for(&crate::ownership::WorkKey::Train {
            train: crate::ownership::dual::change(3249),
        }),
        "{broken",
    )
    .unwrap();
    let (open, leased, abandoned) = live_trains(&root).unwrap();
    assert_eq!(
        abandoned,
        vec![(3248, "train/killed-1".to_string(), ended.clone())]
    );
    assert_eq!(
        open,
        vec![
            (3249, Some(vec![(3214, "def5678".to_string())])),
            (3250, Some(vec![(3260, "0123abc".to_string())])),
        ]
    );
    assert!(
        train_rider_refusal(3260, &open, &leased).is_some(),
        "a train owned from a foreign PID namespace is live as far as we can tell"
    );
    assert!(
        train_rider_refusal(3240, &open, &leased).is_none(),
        "#3240 boards: its old train's owner is dead"
    );
    assert!(
        train_rider_refusal(3214, &open, &leased).is_some(),
        "an ownerless train is not judged dead and still blocks"
    );
    close_abandoned_train(&root, 3248, "train/killed-1", &ended, true).unwrap();
    let calls = std::fs::read_to_string(&log).unwrap();
    assert!(
        !calls.contains("pr close"),
        "a dry run closes nothing: {calls}"
    );
    assert!(close_abandoned_train(&root, 3248, "train/killed-1", &ended, false).is_err());
    let calls = std::fs::read_to_string(&log).unwrap();
    assert!(!calls.contains("pr close"), "{calls}");
    // A live train merge-lease still naming #3248 means a train is landing
    // it: it is not abandoned, it keeps blocking #3240, and nothing closes it.
    let _lease = crate::merge_lock::acquire(
        &root,
        "main",
        Some(3248),
        TRAIN_LEASE_NOTE,
        std::time::Duration::ZERO,
    )
    .unwrap();
    let (open, leased, abandoned) = live_trains(&root).unwrap();
    assert!(
        abandoned.is_empty(),
        "a leased train is never closed: {abandoned:?}"
    );
    assert!(
        open.iter().any(|(n, _)| *n == 3248),
        "the leased train stays live: {open:?}"
    );
    assert!(train_rider_refusal(3240, &open, &leased).is_some());
}

// ── BUG-2413: a bundled spec superseded into a drain carrier ──────────────

// trace:BUG-2413 | ai:claude
fn bug_2413_spec(mode: Option<aida_core::ExecutionMode>) -> aida_core::Requirement {
    let mut r = aida_core::Requirement::new("t".into(), "d".into());
    r.execution_mode = mode;
    r
}

// trace:BUG-2413 | ai:claude
fn bug_2413_supersede(bundled: &mut aida_core::Requirement, carrier: &aida_core::Requirement) {
    bundled.status = aida_core::RequirementStatus::Superseded;
    bundled.relationships.push(aida_core::Relationship {
        rel_type: aida_core::RelationshipType::SupersededBy,
        target_id: carrier.id,
        created_at: None,
        created_by: None,
    });
}

/// The observed failure: carrier TASK-2731 is drain, bundled TASK-2737 was
/// superseded into it with its mode unset, and the train refused "TASK-2737
/// is marked unset (supervised)". It now gates on the carrier's drain.
// trace:BUG-2413 | ai:claude
#[test]
fn bug_2413_a_superseded_unset_spec_gates_on_its_drain_carrier() {
    use aida_core::ExecutionMode;
    let carrier = bug_2413_spec(Some(ExecutionMode::Drain));
    let mut bundled = bug_2413_spec(None);
    bug_2413_supersede(&mut bundled, &carrier);
    let store = vec![carrier.clone(), bundled.clone()];
    let mode = crate::gate::ship::gating_execution_mode(&store, &bundled);
    assert_eq!(mode, Some(ExecutionMode::Drain));
    let records = vec![
        (
            "TASK-2731".to_string(),
            Vec::new(),
            carrier.execution_mode.into(),
        ),
        ("TASK-2737".to_string(), Vec::new(), mode.into()),
    ];
    assert_eq!(
        member_spec_policy_refusal(records, false, || Err(None)),
        None,
        "a drain carrier with its bundled spec needs no human"
    );
}

/// The inheritance never loosens the gate: a bundled spec's own mode wins, a
/// supervised carrier still supervises, an unset spec with no superseded-by
/// edge stays supervised, and a cycle terminates.
// trace:BUG-2413 | ai:claude
#[test]
fn bug_2413_inheritance_never_loosens_the_supervised_gate() {
    use aida_core::ExecutionMode;
    let guided = bug_2413_spec(Some(ExecutionMode::Guided));
    let mut bundled = bug_2413_spec(None);
    bug_2413_supersede(&mut bundled, &guided);
    let store = vec![guided.clone(), bundled.clone()];
    assert_eq!(
        crate::gate::ship::gating_execution_mode(&store, &bundled),
        Some(ExecutionMode::Guided)
    );
    let drain = bug_2413_spec(Some(ExecutionMode::Drain));
    let mut own = bug_2413_spec(Some(ExecutionMode::Guided));
    bug_2413_supersede(&mut own, &drain);
    assert_eq!(
        crate::gate::ship::gating_execution_mode(&[drain, own.clone()], &own),
        Some(ExecutionMode::Guided),
        "a spec's own mode is never overridden"
    );
    let lone = bug_2413_spec(None);
    assert_eq!(
        crate::gate::ship::gating_execution_mode(std::slice::from_ref(&lone), &lone),
        None
    );
    let mut a = bug_2413_spec(None);
    let mut b = bug_2413_spec(None);
    bug_2413_supersede(&mut a, &b);
    bug_2413_supersede(&mut b, &a);
    assert_eq!(
        crate::gate::ship::gating_execution_mode(&[a.clone(), b], &a),
        None
    );
}

#[test]
// trace:BUG-2423 | ai:codex
fn bug2423_delayed_ci_registration_lands_the_same_train() {
    let mut f = FakeForge::mains(&["m0"]);
    f.ci_states = Some(VecDeque::from([
        TrainCiReadiness::Unregistered,
        TrainCiReadiness::Unregistered,
        TrainCiReadiness::Unregistered,
        TrainCiReadiness::Pending(vec!["Build".into()]),
        TrainCiReadiness::Green,
    ]));
    let mut rails = ForgeRails::new(&mut f, "t".into());
    let out = drive(&mut rails, fms(&[1, 2])).unwrap();
    assert_eq!(out.landed.len(), 2);
    assert!(out.ejected.is_empty());
    assert!(out.error.is_none());
    assert_eq!(f.opened, 1);
    assert_eq!(f.merged.len(), 1);
    assert!(f.retired.is_empty());
}

#[test]
// trace:BUG-2423 | ai:codex
fn bug2423_ci_never_started_retains_train_and_members() {
    let mut f = FakeForge::mains(&["m0"]);
    f.ci_states = Some(VecDeque::new());
    let mut rails = ForgeRails::new(&mut f, "t".into());
    let out = drive(&mut rails, fms(&[1, 2])).unwrap();
    assert!(out.error.unwrap().contains("CI never started within 180s"));
    assert!(out.ejected.is_empty());
    assert!(out.landed.is_empty());
    assert_eq!(f.opened, 1);
    assert!(f.merged.is_empty());
    assert!(f.retired.is_empty());
    assert_eq!(f.comments, [901]);
}

/// Drive two members through a train whose CI wait fails deterministically;
/// the members must be ejected with `reason`, never paused as unreadable CI.
// trace:BUG-2423 | ai:claude
fn bug2423_assert_deterministic_ci_failure_ejects(mut f: FakeForge, reason: &str) {
    let mut rails = ForgeRails::new(&mut f, "t".into());
    let out = drive(&mut rails, fms(&[1, 2])).unwrap();
    let error = out.error.clone().expect("the CI error is in the outcome");
    assert!(error.contains(reason), "{error}");
    assert!(!error.contains("could not be read"), "{error}");
    assert!(out.landed.is_empty());
    assert_eq!(out.ejected.len(), 2, "{:?}", out.ejected);
    for e in &out.ejected {
        assert!(e.reason.contains(reason), "{e:?}");
        assert!(!e.reason.contains("could not be read"), "{e:?}");
    }
    assert_eq!(f.opened, 1, "no rerun or bisect");
    assert_eq!(f.retired.len(), 1, "the train PR is retired, not left open");
    assert_eq!(f.retired[0].0, 901);
    assert!(f.merged.is_empty());
}

#[test]
// trace:BUG-2423 | ai:claude
fn bug2423_refused_ci_ejects_members_with_the_refusal_reason() {
    let mut f = FakeForge::mains(&["m0"]);
    f.ci_states = Some(VecDeque::from([TrainCiReadiness::Refused(
        "required checks were skipped: Build".into(),
    )]));
    bug2423_assert_deterministic_ci_failure_ejects(f, "required checks were skipped: Build");
}

#[test]
// trace:BUG-2423 | ai:claude
fn bug2423_head_or_state_change_ejects_members_with_the_reason() {
    let mut f = FakeForge::mains(&["m0"]);
    f.ci_error = Some("train PR #901 head/base/state changed during CI readiness".into());
    bug2423_assert_deterministic_ci_failure_ejects(f, "head/base/state changed");
}

#[test]
// trace:BUG-2423 | ai:claude
fn story_2401_missing_required_check_timeout_ejects_members() {
    let mut f = FakeForge::mains(&["m0"]);
    f.ci_states = Some(
        std::iter::repeat_with(|| TrainCiReadiness::Missing(vec!["Build".into()]))
            .take(100)
            .collect(),
    );
    bug2423_assert_deterministic_ci_failure_ejects(f, "missing: Build");
}

#[test]
// trace:BUG-2423 | ai:codex
fn bug2423_transient_ci_reads_retry_but_persistent_errors_stop() {
    for recovers in [true, false] {
        let attempts = std::cell::Cell::new(0);
        let clock = std::cell::Cell::new(0);
        let result = wait_train_ci(
            901,
            0,
            || {
                attempts.set(attempts.get() + 1);
                if recovers && attempts.get() == 3 {
                    Ok(TrainCiReadiness::Green)
                } else {
                    Err(TrainCiReadError(anyhow::anyhow!("HTTP 503")).into())
                }
            },
            || clock.get(),
            |secs| clock.set(clock.get() + secs),
        );
        if recovers {
            assert_eq!(attempts.get(), 3);
            assert_eq!(result.unwrap(), CiVerdict::Green);
        } else {
            // trace:BUG-2939 | ai:claude
            assert_eq!(clock.get(), TRAIN_CI_OUTAGE_SECS);
            assert!(result.unwrap_err().to_string().contains("HTTP 503"));
        }
    }
    let result = wait_train_ci(
        901,
        0,
        || anyhow::bail!("authority revoked"),
        || 0,
        |_| panic!("authority refusals must not retry"),
    );
    assert!(result
        .unwrap_err()
        .to_string()
        .contains("authority revoked"));
}

/// Run the wait over `view(now)`; returns the result, the end time and the
/// number of reads.
// trace:BUG-2939 | ai:claude
fn bug2939_wait(
    settle_limit: u64,
    mut view: impl FnMut(u64) -> Result<TrainCiReadiness>,
) -> (Result<CiVerdict>, u64, usize) {
    let (clock, reads) = (std::cell::Cell::new(0), std::cell::Cell::new(0));
    let result = wait_train_ci(
        901,
        settle_limit,
        || {
            reads.set(reads.get() + 1);
            view(clock.get())
        },
        || clock.get(),
        |secs| clock.set(clock.get() + secs),
    );
    (result, clock.get(), reads.get())
}

// trace:BUG-2939 | ai:claude
fn bug2939_failed(text: &str) -> Result<TrainCiReadiness> {
    Err(TrainCiReadError(anyhow::anyhow!("{text}")).into())
}

#[test]
// trace:BUG-2939 | ai:claude
fn bug2939_outage_is_bounded_by_time_and_other_read_errors_by_count() {
    for text in [
        "HTTP 504",
        "gh timed out",
        "error connecting to api.github.com",
    ] {
        let (result, _, _) = bug2939_wait(0, |now| match now {
            0..180 => bug2939_failed(text),
            _ => Ok(TrainCiReadiness::Green),
        });
        assert_eq!(result.unwrap(), CiVerdict::Green, "{text}");
    }
    for (settle_limit, ends_at) in [(0, TRAIN_CI_OUTAGE_SECS), (300, 300)] {
        let (result, end, _) = bug2939_wait(settle_limit, |_| bug2939_failed("HTTP 504"));
        assert!(result.unwrap_err().is::<TrainCiReadError>());
        assert_eq!(end, ends_at);
    }
    for text in [
        "HTTP 403: Resource not accessible",
        "invalid JSON: expected value at line 1 column 1",
    ] {
        let (result, end, reads) = bug2939_wait(0, |_| bug2939_failed(text));
        assert!(result.unwrap_err().is::<TrainCiReadError>());
        assert_eq!((end, reads), (2 * TRAIN_CI_POLL_SECS, 3), "{text}");
    }
    // Alternating kinds restart neither limit.
    let mut n = 0;
    let (result, _, reads) = bug2939_wait(0, |_| {
        n += 1;
        bug2939_failed(if n % 2 == 1 { "HTTP 403" } else { "HTTP 504" })
    });
    assert!(result.unwrap_err().to_string().contains("HTTP 403"));
    assert_eq!(reads, 5);
}

#[test]
// trace:BUG-2939 | ai:claude
fn bug2939_outage_restarts_registration_clocks_but_not_definite_answers() {
    for (before, outage, registered) in [(400, 700, true), (100, 180, false)] {
        let (result, _, _) = bug2939_wait(0, |now| {
            if now >= before && now < before + outage {
                bug2939_failed("HTTP 504")
            } else if now >= before + outage + 100 {
                Ok(TrainCiReadiness::Green)
            } else if registered {
                Ok(TrainCiReadiness::Missing(vec!["Build".into()]))
            } else {
                Ok(TrainCiReadiness::Unregistered)
            }
        });
        assert_eq!(result.unwrap(), CiVerdict::Green, "{before}s, {outage}s");
    }
    for text in ["head/base/state changed", "authority revoked"] {
        let (result, _, reads) = bug2939_wait(0, |now| match now {
            0 => bug2939_failed("HTTP 504"),
            _ => anyhow::bail!("{text}"),
        });
        assert!(result.unwrap_err().to_string().contains(text));
        assert_eq!(reads, 2, "{text}");
    }
    let (result, _, reads) = bug2939_wait(0, |now| match now {
        0 => bug2939_failed("HTTP 504"),
        _ => Ok(TrainCiReadiness::Red("x".into())),
    });
    assert_eq!((result.unwrap(), reads), (CiVerdict::Red("x".into()), 2));
}

#[test]
// trace:BUG-2939 | ai:claude
fn bug2939_outage_prints_at_most_one_line_a_minute() {
    let mut printed = Vec::new();
    for now in (0..=TRAIN_CI_OUTAGE_SECS).step_by(10) {
        if outage_line_due(printed.last().copied(), now) {
            printed.push(now);
        }
    }
    assert_eq!(printed, (0..=900).step_by(60).collect::<Vec<_>>());
}

#[test]
// trace:BUG-2423 | ai:codex
fn bug2423_gh_no_checks_reported_is_empty_but_api_errors_refuse() {
    if crate::test_env::run_path_isolated_test() {
        return;
    }
    let root = tempfile::tempdir().unwrap();
    let gh = root.path().join("gh");
    crate::test_exec::write_executable(
        &gh,
        r#"#!/bin/sh
if test -f fail; then echo 'HTTP 503: Service Unavailable' >&2; exit 1; fi
if test -f malformed; then echo '[broken'; exit 1; fi
if test -f pending; then echo '[{"name":"Build","bucket":"pending","workflow":"CI"}]'; exit 8; fi
echo "no checks reported on the 'train/fixture' branch" >&2
exit 1
"#,
    );
    let path = format!(
        "{}:{}",
        root.path().display(),
        std::env::var("PATH").unwrap()
    );
    let _env = crate::test_env::EnvVarsGuard::set(&[("PATH", &path)]);
    let forge = crate::forge::forge_for_kind(root.path(), crate::forge::ForgeKind::GitHub);
    let change = crate::forge::ChangeRef {
        id: 901,
        url: "fixture".into(),
        branch: "train/fixture".into(),
        base: "main".into(),
        title: None,
    };
    for _ in 0..3 {
        assert!(forge.check_rows(&change).unwrap().is_empty());
    }
    write(root.path(), "pending", "");
    assert_eq!(forge.check_rows(&change).unwrap()[0].bucket, "pending");
    write(root.path(), "fail", "");
    assert!(forge
        .check_rows(&change)
        .unwrap_err()
        .to_string()
        .contains("HTTP 503"));
    std::fs::remove_file(root.path().join("fail")).unwrap();
    write(root.path(), "malformed", "");
    assert!(forge.check_rows(&change).is_err());
}

// trace:STORY-2401 | ai:codex
#[test]
fn story_2401_train_unconfirmed_failure_suspends_without_ejection_or_close() {
    let mut f = FakeForge::mains(&["base"]);
    f.ci_error = Some("train state could not be read".into());
    f.confirmation = Some(crate::forge_observed::Confirmed::Unconfirmed);
    let mut rails = ForgeRails::new(&mut f, "confirm".into());
    let outcome = drive(&mut rails, vec![member(1, "head1", "s")]).unwrap();
    assert!(outcome.error.is_some());
    assert!(outcome.ejected.is_empty());
    assert!(f.retired.is_empty());
    assert!(f.landed_members.is_empty());
    assert!(!f.comments.is_empty());
}

// trace:STORY-2401 | ai:codex
#[test]
fn story_2401_train_transient_then_merged_finishes_landing() {
    let mut f = FakeForge::mains(&["base"]);
    f.ci_unreadable = true;
    f.confirmation = Some(crate::forge_observed::Confirmed::Positive);
    let mut rails = ForgeRails::new(&mut f, "confirm".into());
    let outcome = drive(&mut rails, vec![member(1, "head1", "s")]).unwrap();
    assert!(outcome.error.is_none());
    assert!(outcome.ejected.is_empty());
    assert_eq!(outcome.landed.len(), 1);
    assert_eq!(f.landed_members, vec![1]);
    assert!(f.retired.is_empty());
    assert!(
        f.merged.is_empty(),
        "reconciled landing must not issue another merge"
    );
}

// trace:STORY-2401 | ai:codex
#[test]
fn story_2401_train_confirmed_closed_failure_can_retire() {
    let mut f = FakeForge::mains(&["base"]);
    f.ci_error = Some("train is closed".into());
    f.confirmation = Some(crate::forge_observed::Confirmed::Negative);
    let mut rails = ForgeRails::new(&mut f, "confirm".into());
    let outcome = drive(&mut rails, vec![member(1, "head1", "s")]).unwrap();
    assert!(outcome.error.is_some());
    assert_eq!(outcome.ejected.len(), 1);
    assert_eq!(f.retired.len(), 1);
}

// trace:STORY-2401 | ai:codex
#[test]
fn story_2401_git_confirmation_fetches_private_ref_and_refuses_unknown() {
    use crate::forge_observed::Observed;
    let tmp = repo();
    let r = tmp.path();
    git(r, &["remote", "add", "origin", r.to_str().unwrap()]);
    let head = pr_branch(r, "candidate", |r| write(r, "new.txt", "candidate"));
    assert_eq!(
        crate::forge_confirmation::on_base(r, "main", &head, 42),
        Observed::Known(false)
    );
    git(r, &["merge", "--quiet", "--ff-only", "candidate"]);
    assert_eq!(
        crate::forge_confirmation::on_base(r, "main", &head, 42),
        Observed::Known(true)
    );
    assert!(git(r, &["for-each-ref", "refs/aida/confirm/"]).is_empty());
    // A stale local origin/main must never substitute for a failed fetch.
    git(
        r,
        &["remote", "set-url", "origin", "/no-such-story-2401-origin"],
    );
    assert!(matches!(
        crate::forge_confirmation::on_base(r, "main", &head, 42),
        Observed::Transient(_)
    ));
    assert!(git(r, &["for-each-ref", "refs/aida/confirm/"]).is_empty());
}

// trace:STORY-2401 | ai:codex
#[test]
fn story_2401_positive_during_abort_keeps_landing_credit() {
    let mut f = FakeForge::mains(&["base"]);
    f.ci_error = Some("train is no longer open".into());
    f.confirmation = Some(crate::forge_observed::Confirmed::Positive);
    let mut rails = ForgeRails::new(&mut f, "confirm".into());
    let outcome = drive(&mut rails, vec![member(1, "head1", "s")]).unwrap();
    assert_eq!(outcome.landed.len(), 1);
    assert!(
        outcome.error.is_none(),
        "a fully reconciled landing is not a failed train"
    );
    assert!(outcome.ejected.is_empty());
    assert_eq!(f.landed_members, vec![1]);
    assert!(f.retired.is_empty());
}

// Settled policy refusal cannot finish retirement while the forge still
// reports Open after accepting a close; retain the member and its hold.
// trace:STORY-2401 | ai:codex
#[test]
fn story_2401_live_preland_gate_refusal_retains_unconfirmed_close() {
    let tmp = repo();
    let mut forge = crate::forge::fake::RecordingForge::new();
    forge.metadata_state = crate::forge::ChangeState::Open;
    forge.is_draft = true;
    let r = tmp.path();
    git(r, &["remote", "add", "origin", r.to_str().unwrap()]);
    let base = git(r, &["rev-parse", "main"]);
    git(r, &["checkout", "-b", "train"]);
    std::fs::write(r.join("train-change"), "train").unwrap();
    git(r, &["add", "train-change"]);
    git(r, &["commit", "-m", "train fixture"]);
    let tip = git(r, &["rev-parse", "HEAD"]);
    forge.metadata_head = tip.clone();
    crate::gate::merge_hold_core::write_hold(tmp.path(), 42, "new merge hold").unwrap();
    let mut host = LiveTrainForge {
        project_root: tmp.path().into(),
        main_worktree: tmp.path().into(),
        base: "main".into(),
        forge: &forge,
        named: true,
        dispatch_ctx: None,
        dispatch_abort: None,
    };
    assert!(
        matches!(host.observe_gate(42), crate::forge_observed::Observed::Known(Err(why))
        if why.contains("it is a draft"))
    );
    let train = Built {
        base: base.clone(),
        tip,
        dropped: vec![],
        regen: None,
        regen_refused: None,
        cars: vec![Car {
            member: member(42, "approved-head", "member"),
            commit: base.clone(),
            patch_id: "patch".into(),
            row_merged: Vec::new(),
        }],
    };
    let change = crate::forge::ChangeRef {
        id: 100,
        url: "fixture".into(),
        branch: "codex/task".into(),
        base: "main".into(),
        title: None,
    };
    let mut rails = ForgeRails::new(&mut host, "live-refusal".into());
    rails.opened.push((train.tip.clone(), change.clone()));
    rails.built.insert(change.id, train.clone());
    rails.live.push(change);
    let err = rails.land(&train).unwrap_err();
    assert!(
        format!("{err:#}").contains("closure unavailable"),
        "{err:#}"
    );
    assert_eq!(
        rails.live.len(),
        1,
        "unconfirmed close retains recovery work"
    );
    assert!(rails.landed_on_main.is_empty());
    drop(rails);
    assert_eq!(forge.closed.lock().unwrap()[0].0, 100);
    assert!(crate::gate::merge_hold_core::hold_is_open(tmp.path(), 42));
}

// trace:STORY-2401 | ai:codex
#[test]
fn story_2401_typed_member_gate_distinguishes_refusals_from_unavailable_reads() {
    let mut checks = FakeChecks::new();
    checks.labels = Err("HTTP 503".into());
    assert!(matches!(typed_gate_member_with(&mut checks, "main", 42),
        Err(MemberGateError::Unavailable(why)) if why.contains("HTTP 503")));
    checks.labels = Ok(None);
    checks.pin = None;
    assert!(matches!(typed_gate_member_with(&mut checks, "main", 42),
        Err(MemberGateError::Refused(why)) if why.contains("no approval")));
    checks.hold = Some("new hold".into());
    assert!(matches!(typed_gate_member_with(&mut checks, "main", 42),
        Err(MemberGateError::Refused(why)) if why.contains("merge hold")));
}

// trace:STORY-2401 BUG-2412 | ai:codex
fn crash_ready(marker: &std::path::Path, truth: &str) -> ! {
    // This file represents the forge receipt, outside the killed train's
    // journal. The parent SIGKILLs only after the fixture reaches the seam.
    // Publish the complete receipt before the parent can observe readiness.
    // Creating `marker` directly lets SIGKILL interrupt the write after create,
    // causing recovery to interpret an empty merge receipt as not landed.
    // Keep the recovery oracle unchanged; only synchronize the crash seam.
    // trace:TASK-3809 | ai:codex
    let mut receipt = tempfile::NamedTempFile::new_in(marker.parent().unwrap()).unwrap();
    std::io::Write::write_all(&mut receipt, truth.as_bytes()).unwrap();
    receipt.persist(marker).unwrap();
    loop {
        std::thread::park();
    }
}

#[test]
fn pr_train_journal_killed_merge_and_eject_resume_without_replay() {
    let environment = aida_core::exec_context::Environment::capture();
    const CHILD: &str = "AIDA_TRAIN_JOURNAL_CRASH_CHILD";
    if let Ok(stage) = environment.var(CHILD).map(str::to_owned) {
        let dir = std::path::PathBuf::from(environment.var("AIDA_TRAIN_JOURNAL_TEST_DIR").unwrap());
        let _lock = journal::lock(&dir).unwrap();
        let mut forge = FakeForge::mains(&["main"]);
        forge.crash_marker = Some((stage.clone(), dir.join("ready")));
        if stage == "retire" {
            forge.gates.insert(1, Err("approval withdrawn".into()));
        }
        let mut rails = ForgeRails::new(&mut forge, "crash-fixture".into()).with_journal(&dir);
        let _ = drive(&mut rails, vec![member(1, "head1", "s")]);
        panic!("crash seam was not reached");
    }
    let name = std::thread::current()
        .name()
        .expect("libtest thread name")
        .to_string();
    for stage in ["merge", "retire"] {
        let dir = tempfile::tempdir().unwrap();
        // The crash child is this test image, not the installed `aida`
        // (which `aida_exe_path` prefers on a developer host).
        // trace:STORY-2905 | ai:claude
        let mut child =
            std::process::Command::new(crate::aida_bin::current_executable_path().unwrap())
                .args(["--exact", &name, "--nocapture"])
                .env(CHILD, stage)
                .env("AIDA_TRAIN_JOURNAL_TEST_DIR", dir.path())
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .spawn()
                .unwrap();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while !dir.path().join("ready").exists() && std::time::Instant::now() < deadline {
            if let Some(status) = child.try_wait().unwrap() {
                panic!("crash child exited early: {status}");
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        let reached = dir.path().join("ready").exists();
        child.kill().unwrap();
        let status = child.wait().unwrap();
        assert!(reached, "child never reached {stage} seam");
        assert!(!status.success());
        let entries = journal::entries(dir.path()).unwrap();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].train.tip, "car1");
        assert_eq!(entries[0].train.members()[0].head, "head1");
        let _lock = journal::lock(dir.path()).unwrap();
        let mut forge = FakeForge::mains(&["main"]);
        let receipt = std::fs::read_to_string(dir.path().join("ready")).unwrap();
        if receipt == "eject_decided" {
            forge.gates.insert(1, Err("approval withdrawn".into()));
        }
        forge.confirmation = Some(if receipt == "merged" {
            crate::forge_observed::Confirmed::Positive
        } else {
            crate::forge_observed::Confirmed::Negative
        });
        let mut rails = ForgeRails::new(&mut forge, "resume".into()).with_journal(dir.path());
        let out = rails.resume().unwrap();
        if stage == "merge" {
            assert_eq!(out.landed.len(), 1);
            assert!(out.ejected.is_empty());
            assert_eq!(
                rails.ports.recover_change(&entries[0], false).unwrap().1,
                crate::forge::ChangeState::Merged
            );
        } else {
            assert_eq!(out.ejected.len(), 1);
            assert_eq!(out.ejected[0].pr, 1);
            assert!(out.landed.is_empty());
        }
        assert!(journal::entries(dir.path()).unwrap().is_empty());
        assert!(
            rails.resume().unwrap().landed.is_empty(),
            "completed journal must not replay"
        );
        drop(rails);
        assert_eq!(forge.opened, 0, "resume must not open another train");
        assert!(
            forge.merged.is_empty(),
            "completed merge must not run twice"
        );
        assert_eq!(forge.retired.len(), usize::from(stage == "retire"));
        assert_eq!(forge.landed_members.len(), usize::from(stage == "merge"));
    }
}

#[test]
fn pr_train_journal_unknown_recovery_and_write_failure_preserve_members() {
    let dir = tempfile::tempdir().unwrap();
    let mut forge = FakeForge::mains(&["main"]);
    {
        let mut rails = ForgeRails::new(&mut forge, "unknown".into()).with_journal(dir.path());
        rails
            .test(&[train_of("main", &[member(1, "head1", "s")])])
            .unwrap();
    }
    forge.confirmation = Some(crate::forge_observed::Confirmed::Unconfirmed);
    {
        let mut rails = ForgeRails::new(&mut forge, "resume".into()).with_journal(dir.path());
        assert!(rails.resume().is_err());
    }
    assert!(forge.retired.is_empty());
    assert!(forge.landed_members.is_empty());
    let missing = dir.path().join("missing");
    let mut rails = ForgeRails::new(&mut forge, "write-fails".into()).with_journal(&missing);
    assert!(rails
        .test(&[train_of("main", &[member(2, "head2", "s")])])
        .is_err());
    drop(rails);
    assert_eq!(forge.opened, 1, "failed intent write must precede open");
}

#[test]
fn pr_train_journal_completed_member_is_skipped_and_authority_is_not_restored() {
    let dir = tempfile::tempdir().unwrap();
    let mut forge = FakeForge::mains(&["main"]);
    let mut m = member(1, "head1", "s");
    m.release = Some(crate::gate::mandate_ship::MandateCover {
        gate_match: None,
        issued_supervised: false,
        supervised_by_mode: false,
        checked_hold: None,
        checked_head: None,
        id: "not-authority".into(),
        principal: "operator".into(),
    });
    let train = train_of("main", &[m, member(2, "head2", "s")]);
    let mut rails = ForgeRails::new(&mut forge, "member-progress".into()).with_journal(dir.path());
    rails.test(std::slice::from_ref(&train)).unwrap();
    journal::complete_member(1).unwrap();
    drop(rails);
    assert!(journal::entries(dir.path()).unwrap()[0].train.cars[0]
        .member
        .release
        .is_none());
    forge.confirmation = Some(crate::forge_observed::Confirmed::Positive);
    let mut rails = ForgeRails::new(&mut forge, "resume".into()).with_journal(dir.path());
    assert_eq!(rails.resume().unwrap().landed.len(), 2);
    drop(rails);
    assert_eq!(forge.landed_members, vec![2]);
}

// Exercise production checked cleanup, including a close that happened before
// the killed writer could save its completion receipt.
// trace:STORY-2401 | ai:codex
#[test]
fn bug2537_train_ownership_checked_cleanup_skips_closed_and_refuses_failed_or_moved() {
    let root = repo();
    let remote = tempfile::tempdir().unwrap();
    git(remote.path(), &["init", "--bare", "--quiet"]);
    git(
        root.path(),
        &["remote", "add", "origin", remote.path().to_str().unwrap()],
    );
    let tip = git(root.path(), &["rev-parse", "HEAD"]);
    git(
        root.path(),
        &["push", "--quiet", "origin", "HEAD:refs/heads/codex/task"],
    );
    let mut forge = crate::forge::fake::RecordingForge::new();
    forge.metadata_head = tip.clone();
    forge.metadata_state = crate::forge::ChangeState::Closed;
    let mut train = train_of("main", &[member(1, &tip, "s")]);
    train.tip = tip.clone();
    let change = crate::forge::ChangeRef {
        id: 901,
        url: String::new(),
        branch: "codex/task".into(),
        base: "main".into(),
        title: None,
    };
    let mut host = LiveTrainForge {
        project_root: root.path().into(),
        main_worktree: root.path().into(),
        base: "main".into(),
        forge: &forge,
        named: true,
        dispatch_ctx: None,
        dispatch_abort: None,
    };
    // trace:BUG-2537 | ai:codex
    crate::ownership::dual::enable_for_test();
    crate::ownership::dual::train_opened(root.path(), change.id, &[1]);
    host.retire_checked(&change, &train, "retire", false)
        .unwrap();
    assert!(
        ownership_rider_refusal_with(root.path(), 1, false, |_| panic!(
            "retirement must end ownership"
        ))
        .unwrap()
        .is_none()
    );
    assert_eq!(
        crate::ownership::reader::load(
            root.path(),
            &crate::ownership::WorkKey::Change {
                change: crate::ownership::dual::change(1),
            }
        )
        .unwrap()
        .unwrap()
        .phase,
        crate::ownership::Phase::Leased
    );
    assert!(git(
        root.path(),
        &["ls-remote", "origin", "refs/heads/codex/task"]
    )
    .is_empty());
    host.retire_checked(&change, &train, "retire", false)
        .unwrap();
    // A moved remote branch must survive even though forge metadata still
    // confirms the retired PR's pinned head. The journal remains retryable.
    write(root.path(), "moved", "another actor");
    let moved = commit(root.path(), "move remote train branch");
    git(
        root.path(),
        &["push", "--quiet", "origin", "HEAD:refs/heads/codex/task"],
    );
    assert!(host
        .retire_checked(&change, &train, "retire", false)
        .is_err());
    assert!(git(
        root.path(),
        &["ls-remote", "origin", "refs/heads/codex/task"]
    )
    .contains(&moved));
    host.member_landed_checked(&change, &train, &train.cars[0], Some("landed1"))
        .unwrap();
    assert!(
        forge.closed.lock().unwrap().is_empty(),
        "a completed close must not be replayed"
    );
    forge.metadata_state = crate::forge::ChangeState::Open;
    crate::ownership::dual::train_opened(root.path(), change.id, &[1]);
    let mut host = LiveTrainForge {
        project_root: root.path().into(),
        main_worktree: root.path().into(),
        base: "main".into(),
        forge: &forge,
        named: true,
        dispatch_ctx: None,
        dispatch_abort: None,
    };
    // RecordingForge accepts the close but still reports Open. A successful
    // command without confirmed closure cannot authorize branch deletion.
    assert!(host
        .retire_checked(&change, &train, "retire", false)
        .is_err());
    assert!(
        matches!(
            crate::ownership::reader::load(
                root.path(),
                &crate::ownership::WorkKey::Change {
                    change: crate::ownership::dual::change(1),
                }
            )
            .unwrap()
            .unwrap()
            .phase,
            crate::ownership::Phase::Training { .. }
        ),
        "unconfirmed close retains the rider"
    );
    assert!(git(
        root.path(),
        &["ls-remote", "origin", "refs/heads/codex/task"]
    )
    .contains(&moved));
    forge.close_error = Some("HTTP 503 after close".into());
    let mut host = LiveTrainForge {
        project_root: root.path().into(),
        main_worktree: root.path().into(),
        base: "main".into(),
        forge: &forge,
        named: true,
        dispatch_ctx: None,
        dispatch_abort: None,
    };
    assert!(host
        .retire_checked(&change, &train, "retire", false)
        .is_err());
    assert!(host
        .member_landed_checked(&change, &train, &train.cars[0], None)
        .is_err());
    assert!(
        git(
            root.path(),
            &["ls-remote", "origin", "refs/heads/codex/task"]
        )
        .contains(&moved),
        "failed close must retain remote branch"
    );
    let attempts = forge.closed.lock().unwrap().len();
    forge.metadata_head = "new-head".into();
    let mut host = LiveTrainForge {
        project_root: root.path().into(),
        main_worktree: root.path().into(),
        base: "main".into(),
        forge: &forge,
        named: true,
        dispatch_ctx: None,
        dispatch_abort: None,
    };
    assert!(host
        .retire_checked(&change, &train, "retire", false)
        .is_err());
    assert!(host
        .member_landed_checked(&change, &train, &train.cars[0], None)
        .is_err());
    assert_eq!(
        forge.closed.lock().unwrap().len(),
        attempts,
        "changed heads must stop before closing"
    );
}

// trace:STORY-2401 | ai:codex
// trace:BUG-2556 | ai:claude
#[test]
fn pr_train_journal_recovery_consents_only_for_the_named_train() {
    let dir = tempfile::tempdir().unwrap();
    let recording = crate::forge::fake::RecordingForge::new();
    let opts = |prs: &'static [u64], all_ready: bool| TrainOptions {
        prs,
        all_ready,
        dry_run: false,
        local_ci: None,
        max: 10,
        no_pull: true,
    };
    let recovery_host = |opts: &TrainOptions| {
        LiveTrainForge {
            project_root: dir.path().into(),
            main_worktree: dir.path().into(),
            base: "main".into(),
            forge: &recording,
            named: false,
            dispatch_ctx: None,
            dispatch_abort: None,
        }
        .for_recovery(opts)
        .named
    };
    // BUG-2556: the human at the terminal named exactly the recovered train's
    // members, so its supervised member #41 keeps their consent.
    let named = recovery_host(&opts(&[41], false));
    assert!(
        named,
        "a recovered train named on the command line keeps consent"
    );
    let mut checks = FakeChecks::shipping("TASK-9", &[], Some(aida_core::ExecutionMode::Guided));
    checks.tty = tty_consents(true, named);
    gate_member_with(&mut checks, "main", 41).expect("named recovered member gates");
    // An `--all-ready` sweep never consents for a supervised member.
    let mut checks = FakeChecks::shipping("TASK-9", &[], Some(aida_core::ExecutionMode::Guided));
    checks.tty = tty_consents(true, recovery_host(&opts(&[41], true)));
    let refusal = gate_member_with(&mut checks, "main", 41).unwrap_err();
    assert!(refusal.contains("TASK-9 is marked"), "{refusal}");
    assert!(checks.calls.contains(&"mandate"));
    // Naming #50 never authorizes the old train carrying #41: recovery does
    // not resume it at all (BUG-2547), so nothing gates or merges.
    let train = train_of("main", &fms(&[41]));
    let mut entry = journal::Entry::new(train, "train/old-all-ready-1".into());
    entry.change_id = Some(901);
    entry.step = journal::Step::Merge;
    journal::activate(dir.path(), entry).unwrap();
    journal::clear();
    let mut forge = FakeForge::mains(&["main"]);
    forge.gates.insert(41, Err(refusal));
    let mut rails = ForgeRails::new(&mut forge, "new".into()).with_journal(dir.path());
    let out = rails.resume_for(Some(&[50])).unwrap();
    assert!(out.ejected.is_empty() && out.landed.is_empty());
    drop(rails);
    assert!(forge.merged.is_empty());
}

// A driver killed after the open checkpoint left `Open` with the PR number;
// the rerun adopts that PR instead of opening a second one.
// trace:BUG-2789 | ai:claude
#[test]
fn bug2789_resume_adopts_the_train_pr_journaled_at_open() {
    let dir = tempfile::tempdir().unwrap();
    journal::activate(
        dir.path(),
        journal::Entry::new(train_of("main", &fms(&[1])), "train/killed-1".into()),
    )
    .unwrap();
    journal::opened(901).unwrap();
    journal::clear();
    let saved = journal::entries(dir.path()).unwrap();
    assert_eq!(
        (saved[0].step.label(), saved[0].change_id),
        ("Open", Some(901))
    );
    let mut forge = FakeForge::mains(&["main"]);
    forge.ci_states = Some(VecDeque::from([
        TrainCiReadiness::Green,
        TrainCiReadiness::Green,
    ]));
    let mut rails = ForgeRails::new(&mut forge, "resume".into()).with_journal(dir.path());
    let out = rails.resume_for(Some(&[1])).unwrap();
    assert_eq!(out.ci_runs, 1);
    drop(rails);
    assert_eq!(
        forge.opened, 0,
        "the journaled train PR is adopted, not reopened"
    );
    assert_eq!(forge.merged.len(), 1);
    assert!(journal::entries(dir.path()).unwrap().is_empty());
}

// trace:STORY-2401 | ai:codex
#[test]
fn pr_train_journal_recovered_ci_waits_and_retires_confirmed_red() {
    for step in [journal::Step::Gate, journal::Step::Merge] {
        for red in [true, false] {
            let dir = tempfile::tempdir().unwrap();
            let mut entry = journal::Entry::new(train_of("main", &fms(&[1])), "train/ci-1".into());
            entry.change_id = Some(901);
            entry.step = step.clone();
            journal::activate(dir.path(), entry).unwrap();
            journal::clear();
            let mut forge = FakeForge::mains(&["main"]);
            let settled = || {
                if red {
                    TrainCiReadiness::Red("failed check".into())
                } else {
                    TrainCiReadiness::Green
                }
            };
            forge.ci_states = Some(VecDeque::from([
                TrainCiReadiness::Pending(vec!["Build".into()]),
                settled(),
                settled(),
            ]));
            let mut rails = ForgeRails::new(&mut forge, "resume".into()).with_journal(dir.path());
            let out = rails.resume().unwrap();
            assert_eq!(out.ci_runs, 1);
            assert!(journal::entries(dir.path()).unwrap().is_empty());
            assert!(rails.resume().unwrap().landed.is_empty());
            drop(rails);
            assert_eq!(forge.retired.len(), usize::from(red));
            assert_eq!(forge.merged.len(), usize::from(!red));
            assert_eq!(forge.opened, 0);
        }
    }
}

// trace:STORY-2401 | ai:codex
#[test]
fn pr_train_journal_recovered_candidate_filter_and_empty_guard() {
    let recovered = Outcome {
        landed: vec![(1, "landed".into())],
        ejected: vec![Ejected {
            pr: 2,
            reason: "refused".into(),
        }],
        ..Outcome::default()
    };
    let mut candidates = vec![1, 2, 3, 3];
    filter_recovered_candidates(&mut candidates, &recovered).unwrap();
    assert_eq!(candidates, vec![3]);
    let mut candidates = vec![1, 2];
    filter_recovered_candidates(&mut candidates, &recovered).unwrap();
    assert!(candidates.is_empty());
    filter_recovered_candidates(&mut vec![], &recovered).unwrap();
    assert!(filter_recovered_candidates(&mut vec![], &Outcome::default()).is_err());
}

// Live recovery uses the real gh branch-search argv and real local push, with
// RecordingForge supplying only the forge create/metadata boundary.
// trace:STORY-2401 | ai:codex
#[test]
fn pr_train_journal_live_recover_reopens_ambiguity_and_pin_mismatches() {
    if crate::test_env::run_path_isolated_test() {
        return;
    }
    let environment = aida_core::exec_context::Environment::capture();
    // trace:BUG-2538 | ai:codex — reopening now budgets real source evidence.
    let root = repo_with_specs(&["TASK-9001"]);
    write(
        root.path(),
        ".git/info/exclude",
        ".aida-store/\n.aida/\ngh\nrows.json\ngh-calls\n",
    );
    let r = root.path();
    let remote = tempfile::tempdir().unwrap();
    git(remote.path(), &["init", "--quiet", "--bare"]);
    git(
        r,
        &["remote", "add", "origin", remote.path().to_str().unwrap()],
    );
    let gh = r.join("gh");
    crate::test_exec::write_executable(
        &gh,
        r#"#!/bin/sh
printf '%s\n' "$*" >> gh-calls
case "$*" in
  'pr list --state all --head train/recover-1 --limit 1000 --json number') cat rows.json ;;
  *) echo "unexpected gh: $*" >&2; exit 1 ;;
esac
"#,
    );
    let path = format!("{}:{}", r.display(), environment.var("PATH").unwrap());
    let _env = crate::test_env::EnvVarsGuard::set(&[
        ("PATH", &path),
        ("AIDA_TEST_GH_BINARY", gh.to_str().unwrap()),
    ]);
    let base = git(r, &["rev-parse", "HEAD"]);
    let source = pr_branch(r, "source/task-9001", |r| write(r, "rider", "reviewed\n"));
    let train = build(r, &base, &[member(1, &source, "fix: rider (TASK-9001)")]).unwrap();
    write(r, ".aida/config.toml", "store_path = \".aida-store\"\n");
    assert!(crate::load_store_for_lookup(r).is_some());
    let tip = train.tip.clone();
    let entry = journal::Entry::new(train, "train/recover-1".into());
    let mut forge = crate::forge::fake::RecordingForge::new();
    forge.opens_as = Some(901);
    forge.metadata_head = tip.clone();
    forge.metadata_branch = entry.branch.clone();
    write(r, "rows.json", "[]");
    let run = |forge: &crate::forge::fake::RecordingForge| {
        let mut host = LiveTrainForge {
            project_root: r.into(),
            main_worktree: r.into(),
            base: "main".into(),
            forge,
            named: false,
            dispatch_ctx: None,
            dispatch_abort: None,
        };
        host.recover_change(&entry, false)
    };
    // trace:BUG-2834 | ai:codex — the live reopen path must also recheck riders.
    for state in [ChangeState::Merged, ChangeState::Closed] {
        forge.metadata_state = state;
        assert!(run(&forge).unwrap_err().is::<ObsoleteTrain>());
        assert!(git(remote.path(), &["branch", "--list", &entry.branch]).is_empty());
    }
    forge.metadata_state = ChangeState::Open;
    std::fs::remove_file(r.join("gh-calls")).unwrap();
    let (change, state) = run(&forge).unwrap();
    assert_eq!(change.id, 901);
    assert_eq!(state, crate::forge::ChangeState::Open);
    assert_eq!(
        std::fs::read_to_string(r.join("gh-calls"))
            .unwrap()
            .lines()
            .count(),
        2
    );
    assert_eq!(forge.opened.lock().unwrap().len(), 1);
    assert_eq!(
        git(remote.path(), &["rev-parse", "refs/heads/train/recover-1"]),
        tip
    );
    write(r, "rows.json", r#"[{"number":901},{"number":902}]"#);
    assert!(run(&forge)
        .unwrap_err()
        .to_string()
        .contains("no unique forge change"));
    write(r, "rows.json", r#"[{"number":901}]"#);
    assert!(run(&forge).is_ok());
    forge.metadata_head = "different-head".into();
    assert!(run(&forge)
        .unwrap_err()
        .to_string()
        .contains("head/base changed"));
    forge.metadata_head = tip;
    forge.metadata_base = "other-base".into();
    assert!(run(&forge)
        .unwrap_err()
        .to_string()
        .contains("head/base changed"));
    forge.metadata_base = "main".into();
    forge.metadata_branch = "other-branch".into();
    assert!(run(&forge)
        .unwrap_err()
        .to_string()
        .contains("head/base changed"));
    assert_eq!(
        forge.opened.lock().unwrap().len(),
        1,
        "only two empty reads may reopen"
    );
    assert!(forge.closed.lock().unwrap().is_empty());
}

// trace:STORY-2401 | ai:codex
#[test]
fn pr_train_journal_confirmation_fetches_refuse_when_checkpoint_fails() {
    if crate::test_env::run_path_isolated_test() {
        return;
    }
    let environment = aida_core::exec_context::Environment::capture();
    let root = repo();
    let r = root.path();
    crate::test_exec::write_executable(
        &r.join("git"),
        r#"#!/bin/sh
for arg in "$@"; do
    case "$arg" in
        fetch)
            printf '%s\n' "$*" >> fetch-calls
            mv intent intent-saved || exit 2
            printf 'unavailable' > intent
            exit 0 ;;
        rev-parse) printf '%040d\n' 1; exit 0 ;;
        cat-file) exit 1 ;;
    esac
done
exit 0
"#,
    );
    let path = format!("{}:{}", r.display(), environment.var("PATH").unwrap());
    let _env = crate::test_env::EnvVarsGuard::set(&[("PATH", &path)]);
    for fail_before_base in [true, false] {
        let dir = r.join("intent");
        std::fs::create_dir(&dir).unwrap();
        let mut entry = journal::Entry::new(train_of("main", &fms(&[1])), "train/fetch-1".into());
        entry.change_id = Some(901);
        entry.step = journal::Step::Merge;
        journal::activate(&dir, entry).unwrap();
        let _scope = journal::Scope;
        if fail_before_base {
            std::fs::rename(&dir, r.join("intent-saved")).unwrap();
            std::fs::write(&dir, "unavailable").unwrap();
        }
        let observed = crate::forge_confirmation::rebase_landed(r, "main", &"b".repeat(40));
        assert!(
            matches!(observed, crate::forge_observed::Observed::Transient(ref why)
                if why.contains("could not persist train intent")),
            "{observed:?}"
        );
        let calls = std::fs::read_to_string(r.join("fetch-calls")).unwrap_or_default();
        assert_eq!(calls.lines().count(), usize::from(!fail_before_base));
        let saved = journal::entries(&r.join("intent-saved")).unwrap();
        assert_eq!(saved.len(), 1);
        assert_eq!(saved[0].step, journal::Step::Merge);
        assert_eq!(saved[0].train.tip, "car1");
        std::fs::remove_file(&dir).unwrap();
        std::fs::remove_dir_all(r.join("intent-saved")).unwrap();
    }
}

// trace:STORY-2401 | ai:codex
#[test]
fn pr_train_journal_nested_member_reads_refuse_when_checkpoint_fails() {
    if crate::test_env::run_path_isolated_test() {
        return;
    }
    let environment = aida_core::exec_context::Environment::capture();
    use crate::forge::Forge;
    let root = repo();
    let r = root.path();
    git(
        r,
        &[
            "remote",
            "add",
            "origin",
            "https://github.com/test/train.git",
        ],
    );
    let gh = r.join("gh");
    crate::test_exec::write_executable(
        &gh,
        "#!/bin/sh\nprintf '%s\\n' \"$*\" >> gh-calls\nexit 1\n",
    );
    let path = format!("{}:{}", r.display(), environment.var("PATH").unwrap());
    let _env = crate::test_env::EnvVarsGuard::set(&[("PATH", &path)]);
    let forge = crate::forge::fake::RecordingForge::new();
    let meta = forge
        .change_metadata(1, &mut crate::network_retry::NoopSink)
        .unwrap();
    let mut checks = LiveChecks {
        project_root: r,
        main_worktree: r,
        forge: &forge,
        base: "main",
        named: false,
        read_only: false,
        actor_probe: None,
        request_full: false,
        dry_run: false,
        released_member: None,
    };
    let dir = r.join("intent");
    std::fs::create_dir(&dir).unwrap();
    let mut entry = journal::Entry::new(train_of("main", &fms(&[1])), "train/nested-1".into());
    entry.step = journal::Step::Gate;
    journal::activate(&dir, entry).unwrap();
    let _scope = journal::Scope;
    // An earlier metadata checkpoint succeeded, but its response arrived after
    // the journal became unavailable. Each following remote read must refuse.
    std::fs::rename(&dir, r.join("intent-saved")).unwrap();
    std::fs::write(&dir, "unavailable").unwrap();
    assert!(checks
        .labels(1)
        .unwrap_err()
        .contains("could not persist train intent"));
    assert!(checks
        .message(1, &meta, "head1")
        .unwrap_err()
        .contains("could not persist train intent"));
    assert!(
        !r.join("gh-calls").exists(),
        "nested reads must not spawn gh"
    );
    let saved = journal::entries(&r.join("intent-saved")).unwrap();
    assert_eq!(saved.len(), 1);
    assert_eq!(saved[0].step, journal::Step::Gate);
    assert_eq!(saved[0].train.tip, "car1");
}

// trace:STORY-2401 | ai:codex
#[test]
fn pr_train_journal_hold_label_calls_refuse_when_checkpoint_fails() {
    if crate::test_env::run_path_isolated_test() {
        return;
    }
    let environment = aida_core::exec_context::Environment::capture();
    for seam in ["read", "write", "retry"] {
        let root = repo();
        let r = root.path();
        git(
            r,
            &[
                "remote",
                "add",
                "origin",
                "https://github.com/test/train.git",
            ],
        );
        crate::test_exec::write_executable(
            &r.join("gh"),
            r#"#!/bin/sh
printf '%s\n' "$*" >> gh-calls
mv intent intent-saved || exit 2
printf 'unavailable' > intent
case "$*" in
  'pr view '*)
    printf '%s\n' '{"url":"https://github.com/test/train/pull/1","state":"OPEN","headRefOid":"head1","labels":[{"name":"aida:merge-hold-recorded"}]}'
    ;;
  *) echo 'error connecting to api.github.com' >&2; exit 1 ;;
esac
"#,
        );
        let path = format!("{}:{}", r.display(), environment.var("PATH").unwrap());
        let _env = crate::test_env::EnvVarsGuard::set(&[("PATH", &path)]);
        let dir = r.join("intent");
        std::fs::create_dir(&dir).unwrap();
        let mut entry = journal::Entry::new(train_of("main", &fms(&[1])), "train/labels-1".into());
        entry.step = journal::Step::Gate;
        journal::activate(&dir, entry).unwrap();
        let _scope = journal::Scope;
        let error = if seam == "read" {
            std::fs::rename(&dir, r.join("intent-saved")).unwrap();
            std::fs::write(&dir, "unavailable").unwrap();
            crate::merge_hold::fetch_pinned_change(r, crate::forge::ForgeKind::GitHub, 1)
                .unwrap_err()
        } else {
            // Unhold probes first; re-arm writes directly. Either response
            // makes the journal unavailable before the next call/retry.
            crate::merge_hold::sync_label(r, 1, seam == "retry")
                .unwrap_err()
                .to_string()
        };
        assert!(
            error.contains("could not persist train intent"),
            "{seam}: {error}"
        );
        let calls = std::fs::read_to_string(r.join("gh-calls")).unwrap_or_default();
        assert_eq!(
            calls.lines().count(),
            usize::from(seam != "read"),
            "{seam}: {calls}"
        );
        if seam == "write" {
            assert!(calls.starts_with("pr view "), "no edit after the probe");
        }
        let saved = journal::entries(&r.join("intent-saved")).unwrap();
        assert_eq!(saved.len(), 1);
        assert_eq!(saved[0].step, journal::Step::Gate);
        assert_eq!(saved[0].train.tip, "car1");
    }
}

// trace:STORY-2401 | ai:codex
#[test]
fn pr_train_journal_metadata_retry_refuses_when_checkpoint_fails() {
    if crate::test_env::run_path_isolated_test() {
        return;
    }
    let environment = aida_core::exec_context::Environment::capture();
    use crate::forge::Forge;
    #[derive(Default)]
    struct Retries(usize);
    impl crate::network_retry::RetrySink for Retries {
        fn on_retry(&mut self, _: &crate::network_retry::RetryEvent) {
            self.0 += 1;
        }
    }
    let root = repo();
    let r = root.path();
    std::fs::create_dir_all(r.join(".aida")).unwrap();
    write(
        r,
        ".aida/config.toml",
        "[orchestrator]\nretry_max_attempts = 3\nretry_base_delay_ms = 0\n",
    );
    let gh = r.join("gh");
    crate::test_exec::write_executable(
        &gh,
        r#"#!/bin/sh
printf '%s\n' "$*" >> gh-calls
mv intent intent-saved || exit 2
printf 'unavailable' > intent
echo 'error connecting to api.github.com' >&2
exit 1
"#,
    );
    let path = format!("{}:{}", r.display(), environment.var("PATH").unwrap());
    let _env = crate::test_env::EnvVarsGuard::set(&[
        ("PATH", &path),
        ("AIDA_TEST_GH_BINARY", gh.to_str().unwrap()),
    ]);
    for fail_before_first in [true, false] {
        let dir = r.join("intent");
        std::fs::create_dir(&dir).unwrap();
        let mut entry = journal::Entry::new(train_of("main", &fms(&[1])), "train/retry-1".into());
        entry.change_id = Some(901);
        entry.step = journal::Step::Merge;
        journal::activate(&dir, entry).unwrap();
        let _scope = journal::Scope;
        if fail_before_first {
            std::fs::rename(&dir, r.join("intent-saved")).unwrap();
            std::fs::write(&dir, "unavailable").unwrap();
        }
        let forge = crate::forge::GitHubForge::new(r);
        let mut sink = Retries::default();
        let error = forge.change_metadata(901, &mut sink).unwrap_err();
        assert!(format!("{error:#}").contains("could not persist train intent"));
        assert_eq!(sink.0, usize::from(!fail_before_first));
        let calls = std::fs::read_to_string(r.join("gh-calls")).unwrap_or_default();
        assert_eq!(calls.lines().count(), usize::from(!fail_before_first));
        let saved = journal::entries(&r.join("intent-saved")).unwrap();
        assert_eq!(
            saved.len(),
            1,
            "failed checkpoint must retain recovery evidence"
        );
        assert_eq!(saved[0].step, journal::Step::Merge);
        assert_eq!(saved[0].train.tip, "car1");
        std::fs::remove_file(&dir).unwrap();
        std::fs::remove_dir_all(r.join("intent-saved")).unwrap();
    }
}

// trace:STORY-2401 | ai:codex
#[test]
fn pr_train_journal_hold_gate_poll_does_not_swallow_checkpoint_failure() {
    if crate::test_env::run_path_isolated_test() {
        return;
    }
    let environment = aida_core::exec_context::Environment::capture();
    for fail_before_first in [true, false] {
        let root = repo();
        let r = root.path();
        crate::test_exec::write_executable(
            &r.join("gh"),
            r#"#!/bin/sh
printf '%s\n' "$*" >> gh-calls
mv intent intent-saved || exit 2
printf 'unavailable' > intent
printf '%s\n' '[{"name":"merge-hold-gate","bucket":"pending","workflow":"hold"}]'
"#,
        );
        let path = format!("{}:{}", r.display(), environment.var("PATH").unwrap());
        let _env = crate::test_env::EnvVarsGuard::set(&[("PATH", &path)]);
        let dir = r.join("intent");
        std::fs::create_dir(&dir).unwrap();
        let mut entry =
            journal::Entry::new(train_of("main", &fms(&[1])), "train/hold-poll-1".into());
        entry.change_id = Some(901);
        entry.step = journal::Step::Gate;
        journal::activate(&dir, entry).unwrap();
        let _scope = journal::Scope;
        if fail_before_first {
            std::fs::rename(&dir, r.join("intent-saved")).unwrap();
            std::fs::write(&dir, "unavailable").unwrap();
        }
        let change = crate::forge::ChangeRef {
            id: 901,
            url: String::new(),
            branch: "train/hold-poll-1".into(),
            base: "main".into(),
            title: None,
        };
        let error = crate::ci_gate::wait_hold_gate_green(
            &crate::forge::GitHubForge::new(r),
            &change,
            std::time::Duration::from_secs(1),
            std::time::Duration::ZERO,
        )
        .expect_err("journal refusal must not take the unsupported-rows success fallback");
        assert!(format!("{error:#}").contains("could not persist train intent"));
        let calls = std::fs::read_to_string(r.join("gh-calls")).unwrap_or_default();
        assert_eq!(calls.lines().count(), usize::from(!fail_before_first));
        let saved = journal::entries(&r.join("intent-saved")).unwrap();
        assert_eq!(saved.len(), 1);
        assert_eq!(saved[0].step, journal::Step::Gate);
        assert_eq!(saved[0].train.tip, "car1");
    }
}

// trace:STORY-2401 | ai:codex
#[test]
fn pr_train_journal_carryover_fetches_require_durable_intent() {
    if crate::test_env::run_path_isolated_test() {
        return;
    }
    let environment = aida_core::exec_context::Environment::capture();
    for fail_before_base in [true, false] {
        let root = repo();
        let r = root.path();
        crate::test_exec::write_executable(
            &r.join("git"),
            r#"#!/bin/sh
repo="$2"
case "$3" in
    fetch)
        printf '%s\n' "$*" >> "$repo/fetch-calls"
        mv "$repo/intent" "$repo/intent-saved" || exit 2
        printf 'unavailable' > "$repo/intent"
        exit 0 ;;
    rev-parse)
        case "$*" in
            *refs/remotes/origin/main*) printf '%040d\n' 1; exit 0 ;;
            *) exit 1 ;;
        esac ;;
    check-ref-format) exit 0 ;;
esac
exit 2
"#,
        );
        let path = format!("{}:{}", r.display(), environment.var("PATH").unwrap());
        let _env = crate::test_env::EnvVarsGuard::set(&[("PATH", &path)]);
        let dir = r.join("intent");
        std::fs::create_dir(&dir).unwrap();
        let mut entry = journal::Entry::new(train_of("main", &fms(&[1])), "train/proof-1".into());
        entry.change_id = Some(901);
        entry.step = journal::Step::Gate;
        journal::activate(&dir, entry).unwrap();
        let _scope = journal::Scope;
        if fail_before_base {
            std::fs::rename(&dir, r.join("intent-saved")).unwrap();
            std::fs::write(&dir, "unavailable").unwrap();
        }
        let error = crate::gate::review_carryover::prove_carry_over(
            r,
            1,
            "main",
            &"a".repeat(40),
            &"b".repeat(40),
        )
        .unwrap_err();
        if fail_before_base {
            assert!(error.reason().contains("could not persist train intent"));
            assert!(!error.is_deterministic());
        }
        // The approval policy also fetches a missing reviewed commit to read
        // its date. A failed checkpoint must leave that evidence unknown.
        let approval = crate::gate::review_verdict::RecordedVerdict {
            kind: crate::gate::review_verdict::VerdictKind::Approved,
            reviewed_sha: Some("a".repeat(40)),
            recorded_at: Some("2026-11-06T00:00:00Z".into()),
            ..Default::default()
        };
        let policy = crate::gate::approval::ship_approval_policy(r, &[], None, &[approval]);
        assert!(policy.reviewed_committed_at.is_none());
        let calls = std::fs::read_to_string(r.join("fetch-calls")).unwrap_or_default();
        assert_eq!(calls.lines().count(), usize::from(!fail_before_base));
        let saved = journal::entries(&r.join("intent-saved")).unwrap();
        assert_eq!(saved.len(), 1);
        assert_eq!(saved[0].step, journal::Step::Gate);
        assert_eq!(saved[0].train.tip, "car1");
    }
}

// trace:STORY-2401 | ai:codex
#[test]
fn pr_train_journal_prunes_old_done_and_reports_corrupt_path() {
    let dir = tempfile::tempdir().unwrap();
    let mut entry = journal::Entry::new(train_of("main", &fms(&[1])), "train/old-1".into());
    entry.step = journal::Step::Done;
    write(
        dir.path(),
        "old-1.json",
        &serde_json::to_string(&entry).unwrap(),
    );
    assert!(journal::entries(dir.path()).unwrap().is_empty());
    assert!(!dir.path().join("old-1.json").exists());
    write(dir.path(), "broken.json", "{");
    let err = journal::entries(dir.path()).unwrap_err().to_string();
    assert!(err.contains("broken.json"), "{err}");
    // The documented discard moves the file outside the live scan.
    std::fs::create_dir(dir.path().join("archive")).unwrap();
    std::fs::rename(
        dir.path().join("broken.json"),
        dir.path().join("archive/broken.json"),
    )
    .unwrap();
    assert!(journal::entries(dir.path()).unwrap().is_empty());
}

// trace:STORY-2401 | ai:codex
#[test]
fn pr_train_journal_gitlab_ci_calls_require_durable_intent() {
    if crate::test_env::run_path_isolated_test() {
        return;
    }
    let environment = aida_core::exec_context::Environment::capture();
    use crate::forge::Forge;
    // Refuse before registration, watch, fallback rows, or the nested jobs read.
    for seam in ["initial", "registration", "watch", "jobs", "fallback-jobs"] {
        let root = repo();
        let r = root.path();
        let glab = r.join("glab");
        crate::test_exec::write_executable(
            &glab,
            r#"#!/bin/sh
printf '%s\n' "$*" >> glab-calls
seam=$(cat seam)
case " $* " in *" --include "*) printf 'HTTP/2.0 200 OK\n\n';; esac
case "$*" in
  'api -X GET projects/:id/pipelines'*)
    if [ "$seam" = registration ] || [ "$seam" = jobs ] || [ -f watched ]; then
      mv intent intent-saved || exit 2
      printf unavailable > intent
    fi
    printf '%s\n' '[{"id":42,"status":"success","sha":"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"}]'
    ;;
  *merge_requests/901*) printf '%s\n' '{"sha":"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"}' ;;
  'ci status -b '*)
    if [ "$seam" = fallback-jobs ]; then
      touch watched
    else
      mv intent intent-saved || exit 2
      printf unavailable > intent
    fi
    exit 1
    ;;
  *) echo 'unexpected call' >&2; exit 2 ;;
esac
"#,
        );
        let path = format!("{}:{}", r.display(), environment.var("PATH").unwrap());
        let _env = crate::test_env::EnvVarsGuard::set(&[
            ("PATH", &path),
            ("AIDA_TEST_GLAB_BINARY", glab.to_str().unwrap()),
        ]);
        write(r, "seam", seam);
        let dir = r.join("intent");
        std::fs::create_dir(&dir).unwrap();
        let mut entry = journal::Entry::new(train_of("main", &fms(&[1])), "train/gitlab-1".into());
        entry.change_id = Some(901);
        entry.step = journal::Step::Ci;
        journal::activate(&dir, entry).unwrap();
        let _scope = journal::Scope;
        if seam == "initial" {
            std::fs::rename(&dir, r.join("intent-saved")).unwrap();
            std::fs::write(&dir, "unavailable").unwrap();
        }
        let change = crate::forge::ChangeRef {
            id: 901,
            url: String::new(),
            branch: "train/gitlab-1".into(),
            base: "main".into(),
            title: None,
        };
        let forge = crate::forge::GitLabForge::new(r);
        let error = if seam == "jobs" {
            forge.check_rows(&change).unwrap_err()
        } else {
            let mut host = LiveTrainForge {
                project_root: r.into(),
                main_worktree: r.into(),
                base: "main".into(),
                forge: &forge,
                named: true,
                dispatch_ctx: None,
                dispatch_abort: None,
            };
            host.wait_ci(&change, &train_of("main", &fms(&[1])))
                .expect_err("intent failure must suspend CI waiting")
        };
        assert!(format!("{error:#}").contains("could not persist train intent"));
        let calls = std::fs::read_to_string(r.join("glab-calls")).unwrap_or_default();
        let expected = match seam {
            "initial" => 0,
            "watch" => 3,
            "fallback-jobs" => 4,
            _ => 1,
        };
        assert_eq!(calls.lines().count(), expected, "{seam}: {calls}");
        let saved = journal::entries(&r.join("intent-saved")).unwrap();
        assert_eq!(saved.len(), 1);
        assert_eq!(saved[0].step, journal::Step::Ci);
        assert_eq!(saved[0].train.tip, "car1");
    }
}

// trace:STORY-2401 | ai:codex
#[test]
fn pr_train_journal_verified_required_checks_require_durable_intent() {
    if crate::test_env::run_path_isolated_test() {
        return;
    }
    let environment = aida_core::exec_context::Environment::capture();
    for fail_before_first in [true, false] {
        let root = repo();
        let r = root.path();
        crate::test_exec::write_executable(
            &r.join("gh"),
            r#"#!/bin/sh
printf '%s\n' "$*" >> gh-calls
cp intent/required-1.json checkpoint.json || exit 2
mv intent intent-saved || exit 2
printf unavailable > intent
printf '%s\n' '[{"name":"Build","bucket":"pass","workflow":"CI","link":""}]'
"#,
        );
        let path = format!("{}:{}", r.display(), environment.var("PATH").unwrap());
        let _env = crate::test_env::EnvVarsGuard::set(&[("PATH", &path)]);
        let dir = r.join("intent");
        std::fs::create_dir(&dir).unwrap();
        let mut entry =
            journal::Entry::new(train_of("main", &fms(&[1])), "train/required-1".into());
        entry.change_id = Some(901);
        entry.step = journal::Step::Merge;
        journal::activate(&dir, entry).unwrap();
        let _scope = journal::Scope;
        let change = crate::forge::ChangeRef {
            id: 901,
            url: String::new(),
            branch: "train/required-1".into(),
            base: "main".into(),
            title: None,
        };
        if fail_before_first {
            std::fs::rename(&dir, r.join("intent-saved")).unwrap();
            std::fs::write(&dir, "unavailable").unwrap();
        } else {
            assert_eq!(
                crate::forge::github_required_checks(r, &change).unwrap(),
                vec!["Build".to_string()]
            );
            // Inspect the receipt captured by the forge stub at call time:
            // the nested read must have persisted its own call checkpoint.
            let checkpoint: serde_json::Value =
                serde_json::from_slice(&std::fs::read(r.join("checkpoint.json")).unwrap()).unwrap();
            assert_eq!(checkpoint["call"], "GitHub required checks");
        }
        let error = crate::forge::github_required_checks(r, &change).unwrap_err();
        assert!(format!("{error:#}").contains("could not persist train intent"));
        let calls = std::fs::read_to_string(r.join("gh-calls")).unwrap_or_default();
        assert_eq!(calls.lines().count(), usize::from(!fail_before_first));
        let saved = journal::entries(&r.join("intent-saved")).unwrap();
        assert_eq!(saved.len(), 1);
        assert_eq!(saved[0].step, journal::Step::Merge);
        assert_eq!(saved[0].change_id, Some(901));
        assert_eq!(saved[0].train.tip, "car1");
        assert_eq!(saved[0].train.members()[0].head, "head1");
    }
}

// trace:STORY-2401 | ai:codex
#[test]
fn pr_train_journal_commit_ci_pages_require_durable_intent() {
    if crate::test_env::run_path_isolated_test() {
        return;
    }
    let environment = aida_core::exec_context::Environment::capture();
    use crate::forge::Forge;
    let head = "a".repeat(40);
    for seam in ["initial", "page", "status"] {
        let root = repo();
        let r = root.path();
        let gh = r.join("gh");
        crate::test_exec::write_executable(
            &gh,
            r#"#!/bin/sh
printf '%s\n' "$*" >> gh-calls
cp intent/commit-ci-1.json checkpoint.json || exit 2
mv intent intent-saved || exit 2
printf unavailable > intent
cat check-runs.json
"#,
        );
        // A full first page forces another page; an empty complete listing
        // forces the separate commit-status read. Neither may reuse the first
        // request's successful checkpoint after its destination is lost.
        let runs: Vec<_> = if seam == "page" {
            (0..100)
                .map(|i| {
                    serde_json::json!({
                        "name": format!("check-{i}"), "head_sha": head,
                        "status": "completed", "conclusion": "success"
                    })
                })
                .collect()
        } else {
            Vec::new()
        };
        write(
            r,
            "check-runs.json",
            &serde_json::json!({
                "total_count": if seam == "page" { 101 } else { 0 },
                "check_runs": runs
            })
            .to_string(),
        );
        let path = format!("{}:{}", r.display(), environment.var("PATH").unwrap());
        let _env = crate::test_env::EnvVarsGuard::set(&[
            ("PATH", &path),
            ("AIDA_TEST_GH_BINARY", gh.to_str().unwrap()),
        ]);
        let dir = r.join("intent");
        std::fs::create_dir(&dir).unwrap();
        let mut train = train_of("main", &fms(&[1]));
        train.tip = head.clone();
        let mut entry = journal::Entry::new(train, "train/commit-ci-1".into());
        entry.change_id = Some(901);
        entry.step = journal::Step::Merge;
        journal::activate(&dir, entry).unwrap();
        let _scope = journal::Scope;
        if seam == "initial" {
            std::fs::rename(&dir, r.join("intent-saved")).unwrap();
            std::fs::write(&dir, "unavailable").unwrap();
        }
        let forge = crate::forge::GitHubForge::new(r);
        let error = forge.commit_checks(&head).unwrap_err();
        assert!(format!("{error:#}").contains("could not persist train intent"));
        let calls = std::fs::read_to_string(r.join("gh-calls")).unwrap_or_default();
        assert_eq!(calls.lines().count(), usize::from(seam != "initial"));
        if seam != "initial" {
            assert!(calls.contains("check-runs?per_page=100&page=1"));
            let checkpoint: serde_json::Value =
                serde_json::from_slice(&std::fs::read(r.join("checkpoint.json")).unwrap()).unwrap();
            assert_eq!(checkpoint["call"], "commit CI API read");
        }
        let saved = journal::entries(&r.join("intent-saved")).unwrap();
        assert_eq!(saved.len(), 1);
        assert_eq!(saved[0].step, journal::Step::Merge);
        assert_eq!(saved[0].change_id, Some(901));
        assert_eq!(saved[0].train.tip, head);
        assert_eq!(saved[0].train.members()[0].head, "head1");
    }
}

// trace:STORY-2401 | ai:codex
#[test]
fn pr_train_journal_lock_contention_is_typed_and_releases_on_exit() {
    let dir = tempfile::tempdir().unwrap();
    let lock = journal::lock(dir.path()).unwrap();
    let err = journal::lock(dir.path()).unwrap_err();
    assert!(err.downcast_ref::<TrainJournalBusy>().is_some(), "{err:#}");
    drop(lock);
    assert!(journal::lock(dir.path()).is_ok());
}

// trace:STORY-2325 | ai:codex
#[test]
fn bug2537_train_ownership_rider_refuses_missing_unknown_and_live_but_releases_closed_or_dead() {
    use crate::ownership::{
        dual,
        store::{Expect, OwnershipStore},
        Holder, Ownership, Phase, Role, Witness, WitnessKind, WorkKey,
    };
    let dir = repo();
    let p = dir.path();
    let store = OwnershipStore::for_project(p).unwrap().unwrap();
    assert!(ownership_rider_refusal_with(p, 9, false, |_| false)
        .unwrap()
        .is_none());
    let key = WorkKey::Change {
        change: dual::change(9),
    };
    let train = dual::change(12);
    store
        .update(&key, "ride", Expect::Absent, |_| {
            Some((
                Ownership {
                    key: key.clone(),
                    generation: 0,
                    holder: None,
                    phase: Phase::Training {
                        train: train.clone(),
                    },
                },
                None,
            ))
        })
        .unwrap();
    assert!(
        ownership_rider_refusal_with(p, 9, false, |_| false)
            .unwrap()
            .is_some(),
        "missing train retains rider"
    );
    let key = WorkKey::Train { train };
    for state in ["unknown", "alive", "dead", "closed"] {
        let witnesses = match state {
            "alive" | "dead" => vec![Witness {
                admission: None,
                kind: WitnessKind::Heartbeat {
                    at: if state == "alive" {
                        chrono::Utc::now()
                    } else {
                        chrono::Utc::now() - chrono::Duration::days(1)
                    },
                    every_secs: 10,
                },
                recorded_at: chrono::Utc::now(),
            }],
            _ => vec![],
        };
        let holder = Holder {
            seat: "train".into(),
            session: "train-owner".into(),
            role: Role::Train,
            tree: None,
            witnesses,
        };
        store
            .update(&key, "seed", Expect::Any, |_| {
                Some((
                    Ownership {
                        key: key.clone(),
                        generation: 0,
                        holder: Some(holder),
                        phase: if state == "closed" {
                            Phase::Closed {
                                why: "released".into(),
                            }
                        } else {
                            Phase::Leased
                        },
                    },
                    None,
                ))
            })
            .unwrap();
        assert_eq!(
            ownership_rider_refusal_with(p, 9, false, |_| false)
                .unwrap()
                .is_some(),
            matches!(state, "unknown" | "alive"),
            "{state}"
        );
    }
    std::fs::write(store.path_for(&key), "malformed").unwrap();
    assert!(ownership_rider_refusal_with(p, 9, false, |_| false).is_err());
}

// trace:BUG-2492 | ai:codex
#[test]
fn bug2492_train_pending_inspection_waits_instead_of_rebuilding() {
    let rows = [
        bug2401_row("Build", "pass"),
        bug2401_row("merge-hold-gate", "pending"),
    ];
    assert!(
        matches!(train_ci_readiness(&rows, &[], &crate::ci_gate::CiGateConfig::default(), false),
        TrainCiReadiness::Pending(names) if names == vec!["merge-hold-gate"])
    );
}

// trace:STORY-2691 | ai:codex
#[test]
fn story2691_automatic_empty_discovery_is_idle() {
    ADVISOR_LOOP.with(|automatic| {
        automatic.set(true);
        // Both no open PRs and train-only discovery produce zero candidates.
        assert!(automatic_idle(true, &[]));
        assert!(!automatic_idle(true, &[7]));
        assert!(!automatic_idle(false, &[]));
        automatic.set(false);
    });
    assert!(!automatic_idle(true, &[]));
}

// trace:STORY-2691 | ai:codex
#[test]
fn story2691_settled_gate_refusals_eject_before_land_and_on_recovery() {
    for reason in ["merge hold present", "approval withdrawn"] {
        for recovery in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let train = train_of("main", &fms(&[1]));
            let mut forge = FakeForge::mains(&["main"]);
            forge.gates.insert(1, Err(reason.into()));
            if recovery {
                let mut entry = journal::Entry::new(train.clone(), "train/old-1".into());
                entry.change_id = Some(901);
                entry.step = journal::Step::Merge;
                journal::activate(dir.path(), entry).unwrap();
                journal::clear();
                let mut rails =
                    ForgeRails::new(&mut forge, "recovery".into()).with_journal(dir.path());
                let outcome = rails.resume().unwrap();
                assert_eq!(outcome.ejected.len(), 1);
                assert!(outcome.ejected[0].reason.contains(reason));
                assert!(journal::entries(dir.path()).unwrap().is_empty());
            } else {
                let mut rails = ForgeRails::new(&mut forge, "preland".into());
                opened(&mut rails, &train);
                let Landing::Refused(ejected) = rails.land(&train).unwrap() else {
                    panic!("settled refusal must eject");
                };
                assert_eq!(ejected.len(), 1);
                assert!(ejected[0].reason.contains(reason));
            }
            assert!(forge.merged.is_empty());
            assert_eq!(forge.retired.len(), 1);
        }
    }
}

// trace:STORY-2691 | ai:codex
#[test]
fn story2691_recovered_last_member_is_logged_with_empty_discovery() {
    for landed in [true, false] {
        let dir = tempfile::tempdir().unwrap();
        let train = train_of("main", &fms(&[1]));
        let mut entry = journal::Entry::new(train, "train/old-1".into());
        entry.change_id = Some(901);
        entry.step = journal::Step::Merge;
        journal::activate(dir.path(), entry).unwrap();
        journal::clear();
        let mut forge = FakeForge::mains(&["main"]);
        forge.confirmation = Some(if landed {
            crate::forge_observed::Confirmed::Positive
        } else {
            forge.gates.insert(1, Err("approval withdrawn".into()));
            crate::forge_observed::Confirmed::Negative
        });
        let mut rails = ForgeRails::new(&mut forge, "recovery".into()).with_journal(dir.path());
        let recovered = rails.resume().unwrap();
        let mut output = Vec::new();
        ADVISOR_LOOP.with(|automatic| {
            automatic.set(true);
            let idle = report_automatic_idle(true, &[], &recovered, &mut output);
            // Idle must propagate a log failure instead of silently losing the
            // only recovered rider's terminal outcome.
            let failed_log =
                report_automatic_idle(true, &[], &recovered, std::io::Cursor::new(&mut [][..]));
            automatic.set(false);
            assert!(failed_log.is_err());
            assert!(idle.unwrap());
        });
        let output = String::from_utf8(output).unwrap();
        if landed {
            assert_eq!(recovered.landed.len(), 1);
            assert!(output.contains("landed #1 ("), "{output}");
        } else {
            assert_eq!(recovered.ejected.len(), 1);
            assert!(
                output.contains("ejected #1: approval withdrawn"),
                "{output}"
            );
        }
        assert!(journal::entries(dir.path()).unwrap().is_empty());
    }
}

// Reduced check-row fixture for recorded run 42913999193: seven CI matrix
// checks and the skipped Release job identified by the review evidence.
// trace:TASK-3782 | ai:codex
#[test]
fn train_ci_row_progress_recorded_run() {
    let rows =
        crate::ci_gate::parse_check_rows(include_str!("task_3782_run_42913999193.json")).unwrap();
    let text = train_ci_wait_details(&rows).join("; ");
    assert!(text.contains("run 42913999193: 7/7 shards passed"));
    assert!(text.contains("ancillary Release (${{ matrix.os }}): skipping"));
    assert!(text.contains("Build summary appears after all shards finish"));
    assert!(!text.contains("7/8"));
}

// trace:TASK-3782 | ai:codex
#[test]
fn train_ci_row_progress_buckets_runs_and_failure() {
    let mut rows =
        crate::ci_gate::parse_check_rows(include_str!("task_3782_run_42913999193.json")).unwrap();
    rows[0].bucket = "pending".into();
    rows[1].bucket = "fail".into();
    rows.push(crate::ci_gate::CheckRow {
        name: "CI (other)".into(),
        workflow: "Other".into(),
        bucket: "pass".into(),
        run_id: Some("99".into()),
        job_id: None,
    });
    let before = train_ci_readiness(
        &rows,
        &["Build (ubuntu-latest)".into()],
        &crate::ci_gate::CiGateConfig::default(),
        false,
    );
    let details = train_ci_wait_details(&rows);
    assert_eq!(details.len(), 2);
    assert!(details[0].contains("5/7 shards passed"));
    assert!(details[0].contains("CI (lib-0): pending"));
    assert!(details[0].contains("CI (lib-1): fail"));
    assert_eq!(details[1], "run 99; ancillary CI (other): pass");
    assert!(matches!(&before, TrainCiReadiness::Red(why) if why.contains("CI (lib-1)")));
    assert_eq!(
        before,
        train_ci_readiness(
            &rows,
            &["Build (ubuntu-latest)".into()],
            &crate::ci_gate::CiGateConfig::default(),
            false
        )
    );
    assert!(train_ci_wait_details(&[]).is_empty());
    rows.push(crate::ci_gate::CheckRow {
        name: "Build (ubuntu-latest)".into(),
        workflow: "CI".into(),
        bucket: "pass".into(),
        run_id: Some("42913999193".into()),
        job_id: None,
    });
    let text = train_ci_wait_details(&rows)[0].clone();
    assert!(text.contains("Build summary: pass"));
    assert!(!text.contains("appears after"));
}

// trace:TASK-3782 | ai:codex
#[test]
fn train_ci_row_progress_all_pending() {
    let mut rows =
        crate::ci_gate::parse_check_rows(include_str!("task_3782_run_42913999193.json")).unwrap();
    for row in &mut rows {
        row.bucket = "pending".into();
    }
    let details = train_ci_wait_details(&rows);
    assert_eq!(details.len(), 1);
    let text = &details[0];
    assert!(text.contains("run 42913999193: 0/7 shards passed"));
    for shard in [
        "lib-0",
        "lib-1",
        "cli-0",
        "cli-1",
        "rest",
        "gates",
        "contracts",
    ] {
        assert!(text.contains(&format!("CI ({shard}): pending")), "{text}");
    }
    assert!(text.contains("ancillary Release (${{ matrix.os }}): pending"));
    assert!(text.contains("Build summary appears after all shards finish"));
    assert!(!text.contains("0/8"));
}

// trace:TASK-3782 | ai:codex
#[test]
fn train_ci_row_progress_passing_build_with_separate_hold_run() {
    let mut rows =
        crate::ci_gate::parse_check_rows(include_str!("task_3782_run_42913999193.json")).unwrap();
    rows.push(crate::ci_gate::CheckRow {
        name: "Build (ubuntu-latest)".into(),
        workflow: "CI".into(),
        bucket: "pass".into(),
        run_id: Some("42913999193".into()),
        job_id: None,
    });
    rows.push(crate::ci_gate::CheckRow {
        name: "publish-merge-hold-status".into(),
        workflow: "merge-hold-gate".into(),
        bucket: "pending".into(),
        run_id: Some("99".into()),
        job_id: None,
    });
    let details = train_ci_wait_details(&rows);
    assert_eq!(details.len(), 2);
    assert!(details[0].contains("7/7 shards passed"));
    assert!(details[0].contains("Build summary: pass"));
    assert!(!details[0].contains("appears after"));
    assert_eq!(
        details[1],
        "run 99; ancillary publish-merge-hold-status: pending"
    );
}

// Same-run ancillary checks and similarly named checks from other workflows
// remain visible without entering the CI shard count.
// trace:TASK-3782 | ai:codex
#[test]
fn train_ci_row_progress_same_run_ancillary_identity() {
    let mut rows =
        crate::ci_gate::parse_check_rows(include_str!("task_3782_run_42913999193.json")).unwrap();
    for (name, workflow) in [
        ("CI (ancillary)", "Release"),
        ("CI helper", "CI"),
        ("Build (ubuntu-latest)", "CI"),
    ] {
        rows.push(crate::ci_gate::CheckRow {
            name: name.into(),
            workflow: workflow.into(),
            bucket: "pending".into(),
            run_id: Some("42913999193".into()),
            job_id: None,
        });
    }
    assert_eq!(rows.iter().filter(|row| train_ci_is_shard(row)).count(), 7);
    let text = train_ci_wait_details(&rows).join("; ");
    assert!(text.contains("run 42913999193: 7/7 shards passed"));
    assert!(text.contains("ancillary Release (${{ matrix.os }}): skipping"));
    assert!(text.contains("ancillary CI (ancillary): pending"));
    assert!(text.contains("ancillary CI helper: pending"));
    assert!(text.contains("Build summary: pending"));
    assert!(!text.contains("appears after"));
}

// Two trains opened by one process: releasing A's merge lease must leave B,
// still waiting for its own lease, Training with its rider refused.
// trace:BUG-2537 | ai:claude
#[test]
fn bug2537_lease_release_keeps_sibling_open_train() {
    use crate::ownership::{dual, store::OwnershipStore, Phase, WorkKey};
    dual::enable_for_test();
    let dir = repo();
    let root = dir.path();
    let store = OwnershipStore::for_project(root).unwrap().unwrap();
    dual::train_opened(root, 70, &[21]);
    dual::train_opened(root, 80, &[22]);
    dual::train_lease_taken_with(root, 70, Vec::new());
    let train = |n| WorkKey::Train {
        train: dual::change(n),
    };
    let rider = |n| WorkKey::Change {
        change: dual::change(n),
    };
    assert_eq!(
        store
            .load(&train(70))
            .unwrap()
            .unwrap()
            .holder
            .unwrap()
            .session,
        dual::merge_lease_session(std::process::id())
    );
    dual::train_lease_released(root);
    assert!(matches!(
        store.load(&train(70)).unwrap().unwrap().phase,
        Phase::Closed { .. }
    ));
    assert_eq!(
        store.load(&rider(21)).unwrap().unwrap().phase,
        Phase::Leased
    );
    let b = store.load(&train(80)).unwrap().unwrap();
    assert!(matches!(b.phase, Phase::Training { .. }));
    assert_eq!(
        b.holder.unwrap().session,
        dual::train_open_session(std::process::id(), 80)
    );
    assert!(matches!(
        store.load(&rider(22)).unwrap().unwrap().phase,
        Phase::Training { .. }
    ));
    assert!(ownership_rider_refusal_with(root, 22, false, |_| false)
        .unwrap()
        .is_some());
}

// trace:BUG-2537 | ai:codex
#[test]
fn bug2537_train_ownership_open_retire_before_lease_and_readmit() {
    use crate::ownership::{dual, store::OwnershipStore, Phase, WorkKey};
    dual::enable_for_test();
    let dir = repo();
    let root = dir.path();
    let store = OwnershipStore::for_project(root).unwrap().unwrap();
    dual::train_opened(root, 50, &[11, 12]);
    let key = WorkKey::Train {
        train: dual::change(50),
    };
    let opened = store.load(&key).unwrap().unwrap();
    assert_eq!(
        opened.holder.unwrap().session,
        dual::train_open_session(std::process::id(), 50)
    );
    assert!(matches!(opened.phase, Phase::Training { .. }));
    assert!(store.journal().iter().any(|e| e.op == "open-train"));
    assert!(ownership_rider_refusal_with(root, 11, false, |_| false)
        .unwrap()
        .is_some());
    // A rider that moved to a different train must survive old-train cleanup.
    dual::train_opened(root, 60, &[12]);
    dual::train_retired(root, 50, &[11, 12], "retired before lease").unwrap();
    assert!(matches!(
        store.load(&key).unwrap().unwrap().phase,
        Phase::Closed { .. }
    ));
    assert!(ownership_rider_refusal_with(root, 11, false, |_| panic!(
        "ended train needs no forge read"
    ))
    .unwrap()
    .is_none());
    assert_eq!(
        store
            .load(&WorkKey::Change {
                change: dual::change(11)
            })
            .unwrap()
            .unwrap()
            .phase,
        Phase::Leased
    );
    assert_eq!(
        store
            .load(&WorkKey::Change {
                change: dual::change(12)
            })
            .unwrap()
            .unwrap()
            .phase,
        Phase::Training {
            train: dual::change(60)
        }
    );
    let journal = store.journal();
    dual::train_retired(root, 50, &[11, 12], "retired before lease").unwrap();
    assert_eq!(store.journal(), journal, "retirement is idempotent");
    dual::train_opened(root, 70, &[11]);
    assert_eq!(
        store
            .load(&WorkKey::Change {
                change: dual::change(11)
            })
            .unwrap()
            .unwrap()
            .phase,
        Phase::Training {
            train: dual::change(70)
        }
    );
}

// trace:BUG-2537 | ai:codex
#[test]
fn bug2537_train_ownership_legacy_closed_self_heals_but_open_unknown_and_dry_run_retain() {
    use crate::ownership::{
        dual, ops,
        store::{Expect, OwnershipStore},
        Phase, WorkKey,
    };
    dual::enable_for_test();
    let dir = repo();
    let root = dir.path();
    let store = OwnershipStore::for_project(root).unwrap().unwrap();
    let key = WorkKey::Change {
        change: dual::change(11),
    };
    store
        .update(&key, "ride", Expect::Absent, |cur| {
            ops::ride(cur, &key, &dual::change(50))
        })
        .unwrap();
    assert!(store
        .load(&WorkKey::Train {
            train: dual::change(50)
        })
        .unwrap()
        .is_none());
    let journal = store.journal();
    assert!(ownership_rider_refusal_with(root, 11, false, |_| false)
        .unwrap()
        .is_some());
    assert!(ownership_rider_refusal_with(root, 11, true, |_| true)
        .unwrap()
        .is_none());
    assert_eq!(store.journal(), journal, "dry run preserves the ride");
    assert!(ownership_rider_refusal_with(root, 11, false, |n| {
        assert_eq!(n, 50);
        true
    })
    .unwrap()
    .is_none());
    assert_eq!(store.load(&key).unwrap().unwrap().phase, Phase::Leased);
    assert!(store.journal().iter().any(|e| e.op == "leave-train"
        && e.note
            .as_deref()
            .is_some_and(|n| n.contains("train #50 closed"))));
}

// Exercise the production confirmation boundary, including unreadable forge
// evidence, rather than authorizing recovery from a list omission.
// trace:BUG-2537 | ai:codex
#[test]
fn bug2537_train_ownership_forge_terminal_repair_and_unknown_refusal() {
    use crate::forge::ChangeState;
    use crate::ownership::{
        dual, ops,
        store::{Expect, OwnershipStore},
        Phase, WorkKey,
    };
    dual::enable_for_test();
    let dir = repo();
    let root = dir.path();
    let store = OwnershipStore::for_project(root).unwrap().unwrap();
    let key = WorkKey::Change {
        change: dual::change(11),
    };
    let mut forge = crate::forge::fake::RecordingForge::new();
    for (state, unavailable, refused) in [
        (ChangeState::Open, false, true),
        (ChangeState::Closed, true, true),
        (ChangeState::Closed, false, false),
        (ChangeState::Merged, false, false),
    ] {
        store
            .update(&key, "ride", Expect::Any, |cur| {
                ops::ride(cur, &key, &dual::change(50))
            })
            .unwrap();
        forge.metadata_state = state;
        forge.metadata_error = unavailable.then(|| "unavailable".into());
        assert_eq!(
            ownership_rider_refusal(root, 11, false, &forge)
                .unwrap()
                .is_some(),
            refused
        );
        let record = store.load(&key).unwrap().unwrap();
        assert_eq!(matches!(record.phase, Phase::Training { .. }), refused);
    }
}

// trace:BUG-2547 | ai:codex
#[test]
fn bug2547_recovery_only_matches_requested_member_set() {
    let dir = tempfile::tempdir().unwrap();
    let entry = journal::Entry::new(
        train_of("main", &fms(&[3902, 3903])),
        "train/stale-1".into(),
    );
    assert!(entry.matches(&[3903, 3902, 3902]));
    assert!(!entry.matches(&[3902]));
    assert!(!entry.matches(&[3887]));
    assert!(!entry.matches(&[]));
    journal::activate(dir.path(), entry).unwrap();
    journal::clear();
    let mut forge = FakeForge::mains(&["main"]);
    let mut rails = ForgeRails::new(&mut forge, "fresh".into()).with_journal(dir.path());
    let out = rails.resume_for(Some(&[3887])).unwrap();
    assert!(out.landed.is_empty());
    assert!(out.ejected.is_empty());
    assert_eq!(journal::entries(dir.path()).unwrap().len(), 1);
}

// trace:BUG-2547 | ai:codex
#[test]
fn bug2547_abandon_is_locked_and_local_even_for_malformed_journals() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("stale-1.json");
    std::fs::write(&path, "malformed").unwrap();
    assert!(journal::abandon(dir.path(), "../stale-1.json").is_err());
    let lock = journal::lock(dir.path()).unwrap();
    assert!(journal::abandon(dir.path(), "stale-1.json").is_err());
    assert!(path.exists());
    drop(lock);
    journal::abandon(dir.path(), "stale-1.json").unwrap();
    assert!(!path.exists());
    assert!(journal::abandon(dir.path(), "stale-1.json").is_err());
}

// trace:BUG-2547 | ai:codex
#[test]
fn bug2547_abandon_cli_is_exclusive() {
    assert!(crate::TEST_CLI
        .try_parse_from(["aida", "pr", "train", "--abandon", "stale-1.json"])
        .is_ok());
    for extra in ["3887", "--all-ready", "--dry-run", "--no-pull"] {
        assert!(crate::TEST_CLI
            .try_parse_from(["aida", "pr", "train", "--abandon", "stale-1.json", extra])
            .is_err());
    }
}

// trace:STORY-2733 trace:TASK-3785 | ai:codex
// Train policy and journaling assertions belong with the command that owns them.
#[test]
fn mandate_include_gate_paths_audits_train_member() {
    use crate::gate::mandate_gates::ProtectedPaths;
    use crate::gate::mandate_ship::MandateCover;

    let paths = vec!["aida-cli-lib/src/gate/mandate.rs".to_owned()];
    let cover = MandateCover::from_checked_paths(
        "mandate-test".into(),
        "joe".into(),
        &paths,
        ProtectedPaths::floor_ref(),
        false,
    );
    let audit = cover.gate_audit().unwrap();
    let records = || {
        vec![(
            "TASK-1".into(),
            Vec::new(),
            Some(aida_core::ExecutionMode::Guided).into(),
        )]
    };
    assert!(member_spec_policy_refusal(records(), false, || Ok(())).is_none());
    assert!(
        member_spec_policy_refusal(records(), false, || Err(Some("protected paths".into())))
            .is_some()
    );
    let member = Member {
        coverage_baseline: None,
        gate_audit: Some(audit.clone()),
        cover: None,
        pr: 7,
        head: "a".repeat(40),
        subject: "work".into(),
        body: String::new(),
        release: Some(cover),
    };
    let message = car_message(&member);
    assert!(message.contains(&audit));
    let restored: Member = serde_json::from_value(serde_json::to_value(&member).unwrap()).unwrap();
    assert!(
        restored.release.is_none(),
        "live authority is never journaled"
    );
    assert_eq!(car_message(&restored), message);
}

// The `--check` report runs this file's scripted member gate.
// trace:STORY-2824 | ai:claude
#[path = "story_2824_train_check_tests.rs"]
mod story_2824_train_check_tests;

#[path = "bug_2948_dry_run_ship_row_tests.rs"]
mod bug_2948_dry_run_ship_row_tests;
// ─────────────── full-tier CI on the approved head (STORY-2809) ───────────────

// trace:STORY-2809 | ai:claude — AC2 (and AC1: the train asks for the missing run)
#[test]
fn live_gate_refuses_an_approved_head_with_no_full_tier_run_and_requests_one() {
    // trace:STORY-b6b1278890774ef993d2ebc327862470-732.acbd1c12 | ai:claude
    // trace:STORY-b6b1278890774ef993d2ebc327862470-732.accf1a65 | ai:claude
    let mut c = FakeChecks::new();
    c.full_tier = Some(crate::full_tier::FullTier::Missing);
    let why = gate_member_with(&mut c, "main", 41).unwrap_err();
    assert!(
        why.contains("no full-tier CI run exists at its head aaaaaaa"),
        "{why}"
    );
    assert!(why.contains("requested just now"), "{why}");
    assert!(why.contains("--skip-full-check"), "{why}");
    assert_eq!(c.full_requests, vec![41]);
    // The check follows the approval and precedes every later gate.
    assert_eq!(c.calls.last(), Some(&"approval"));
}

// trace:STORY-2809 | ai:claude — AC2
#[test]
fn live_gate_preserves_running_full_ci_and_checks_red_runs_for_cancelled_retries() {
    // trace:STORY-b6b1278890774ef993d2ebc327862470-732.accf1a65 | ai:claude
    for (tier, expected) in [
        (
            crate::full_tier::FullTier::Pending {
                run: "901".into(),
                waiting: vec!["CI (lib-0)".into()],
            },
            "full-tier CI run 901 at its head aaaaaaa has not finished (waiting on CI (lib-0))",
        ),
        (
            crate::full_tier::FullTier::Failed {
                run: "902".into(),
                failing: vec!["CI (cli-1)".into()],
            },
            "full-tier CI run 902 at its head aaaaaaa is red (failing: CI (cli-1))",
        ),
    ] {
        let mut c = FakeChecks::new();
        // trace:TASK-3105 | ai:codex
        let red = matches!(tier, crate::full_tier::FullTier::Failed { .. });
        c.full_tier = Some(tier);
        let why = gate_member_with(&mut c, "main", 41).unwrap_err();
        assert!(why.contains(expected), "{why}");
        assert_eq!(c.full_requests, if red { vec![41] } else { vec![] });
    }
}

// trace:STORY-2809 | ai:claude — AC2
#[test]
fn live_gate_admits_a_green_full_tier_head_and_never_asks_an_unapproved_one() {
    // trace:STORY-b6b1278890774ef993d2ebc327862470-732.accf1a65 | ai:claude
    let mut c = FakeChecks::new();
    c.full_tier = Some(crate::full_tier::FullTier::Green { run: "900".into() });
    gate_member_with(&mut c, "main", 41).unwrap();
    assert!(c.full_requests.is_empty());

    let mut c = FakeChecks::new();
    c.full_tier = Some(crate::full_tier::FullTier::Missing);
    c.pin = None;
    let why = gate_member_with(&mut c, "main", 41).unwrap_err();
    assert!(why.contains("no approval is recorded"), "{why}");
    assert!(c.full_requests.is_empty());
}

// trace:STORY-2809 | ai:claude — AC2: `--skip-full-check` overrides and is logged
#[test]
fn skip_full_check_admits_and_logs_the_override() {
    // trace:STORY-b6b1278890774ef993d2ebc327862470-732.accf1a65 | ai:claude
    let mut c = FakeChecks::new();
    c.full_tier = Some(crate::full_tier::FullTier::Missing);
    let m = with_skip_full_check(true, || gate_member_with(&mut c, "main", 41)).unwrap();
    assert_eq!(m.pr, 41);
    assert!(c.full_requests.is_empty());
    let log = std::fs::read_to_string(c.root.path().join(".aida/advisor-activity.jsonl")).unwrap();
    let event: serde_json::Value = serde_json::from_str(log.lines().next().unwrap()).unwrap();
    assert_eq!(event["step"], "train-admit-skip-full-check");
    assert_eq!(event["status"], "overridden");
    assert_eq!(event["pr"], 41);
    assert_eq!(event["head_sha"], "a".repeat(40));
    // The override ends with the invocation that asked for it.
    let mut c = FakeChecks::new();
    c.full_tier = Some(crate::full_tier::FullTier::Missing);
    assert!(gate_member_with(&mut c, "main", 41).is_err());
}

// trace:STORY-2809 | ai:claude — AC2: a dry run and a pre-landing re-check
// pass the override without logging it, so one admission logs one entry.
#[test]
fn skip_full_check_logs_nothing_when_the_gate_run_does_not_admit() {
    // trace:STORY-b6b1278890774ef993d2ebc327862470-732.accf1a65 | ai:claude
    let mut c = FakeChecks::new();
    c.full_tier = Some(crate::full_tier::FullTier::Missing);
    c.admitting = false;
    // A directory where the log file belongs would fail any write.
    std::fs::create_dir_all(c.root.path().join(".aida/advisor-activity.jsonl")).unwrap();
    let m = with_skip_full_check(true, || gate_member_with(&mut c, "main", 41)).unwrap();
    assert_eq!(m.pr, 41);
    assert!(c.full_requests.is_empty());

    // An admission, then two re-checks: one entry.
    let mut c = FakeChecks::new();
    c.full_tier = Some(crate::full_tier::FullTier::Missing);
    with_skip_full_check(true, || gate_member_with(&mut c, "main", 41)).unwrap();
    c.admitting = false;
    for _ in 0..2 {
        with_skip_full_check(true, || gate_member_with(&mut c, "main", 41)).unwrap();
    }
    let log = std::fs::read_to_string(c.root.path().join(".aida/advisor-activity.jsonl")).unwrap();
    assert_eq!(log.lines().count(), 1, "{log}");
}

// trace:STORY-2809 | ai:claude — AC2: an override that cannot be logged does
// not admit.
#[test]
fn skip_full_check_refuses_when_the_override_cannot_be_logged() {
    // trace:STORY-b6b1278890774ef993d2ebc327862470-732.accf1a65 | ai:claude
    let mut c = FakeChecks::new();
    c.full_tier = Some(crate::full_tier::FullTier::Missing);
    // A directory where the log file belongs makes the write fail.
    std::fs::create_dir_all(c.root.path().join(".aida/advisor-activity.jsonl")).unwrap();
    let why = with_skip_full_check(true, || gate_member_with(&mut c, "main", 41)).unwrap_err();
    assert!(why.contains("could not record the override"), "{why}");
    assert!(why.contains("no full-tier CI run exists"), "{why}");
}

// trace:STORY-b6b1278890774ef993d2ebc327862470-732.accf1a65 | ai:codex
#[test]
fn full_tier_workflow_discovery_errors_are_unavailable_even_with_override() {
    for stage in ["directory", "entry", "file"] {
        let mut c = FakeChecks::new();
        c.workflow_error = Some(format!("workflow {stage}: permission denied"));
        for skip in [false, true] {
            let result = with_skip_full_check(skip, || full_tier_gate(&mut c, 41, &"a".repeat(40)));
            assert!(matches!(result, Err(MemberGateError::Unavailable(_))));
        }
        assert!(c.full_requests.is_empty());
    }
}

// trace:BUG-2635 | ai:codex
#[test]
fn bug_2635_narrowed_promotion_body_completes_only_claimed_specs() {
    // Literal squash message of b4c4b98, whose historical trailers reopened
    // the unrelated BUG-2531 round when promotion 15 landed.
    let original = include_str!("fixtures/bug2635-promotion15.txt");
    let (subject, body) = original.split_once("\n\n").unwrap();
    let claims = crate::trailer_coverage::commit_completion_ids(subject);
    assert_eq!(claims, vec!["TASK-3797"]);
    let direct_claims = crate::pr_ship::derive_squash_trailer(
        subject,
        "promote/integration-15",
        "",
        false,
        |_| true,
        |_| None,
    );
    assert_eq!(direct_claims.ids, claims, "direct ship and train agree");
    let mut m = member(4128, "abc", subject);
    m.body = body.to_string();
    let message = car_message(&m);
    assert_eq!(
        m.body, body,
        "gate evidence retains every constituent trailer"
    );
    assert!(m.body.contains("(BUG-2531)"));
    assert_eq!(
        crate::trailer_coverage::commit_completion_ids(&message),
        vec!["TASK-3797"]
    );
    let direct = crate::trailer_coverage::restrict_body_to_claims(body, &claims);
    assert!(message.contains(direct.trim()));
    m.body = crate::pr_cmd::non_completing_squash_body(body);
    assert!(crate::trailer_coverage::commit_completion_ids(&car_message(&m)).is_empty());
}

// trace:BUG-2635 | ai:codex
#[test]
fn bug_2635_member_body_preserves_policy_evidence_and_no_complete() {
    let tmp = repo();
    let r = tmp.path();
    git(r, &["checkout", "--quiet", "-b", "promotion"]);
    write(r, "old.txt", "earlier round");
    let head = commit(r, "fix: old round (BUG-2531)");
    let raw = member_body(r, "main", &head, "").unwrap();
    assert!(raw.contains("(BUG-2531)"));
    let no_complete = member_body(r, "main", &head, "aida: no-complete").unwrap();
    assert!(crate::trailer_coverage::commit_completion_ids(&format!(
        "work (TASK-3797) (#4128)\n\n{no_complete}"
    ))
    .is_empty());
}

// trace:BUG-2635 | ai:codex
#[test]
fn bug_2635_promotion_annotation_and_inline_refs_are_bounded() {
    for suffix in [" [promotion 15] (#4128)", " (#4128)", ""] {
        let subject = format!("work (TASK-3797 Refs BUG-2531){suffix}");
        assert_eq!(
            crate::trailer_coverage::commit_completion_ids(&subject),
            vec!["TASK-3797"]
        );
    }
    assert!(crate::trailer_coverage::commit_completion_ids(
        "work (TASK-3797) [promotion draft] (#4128)"
    )
    .is_empty());
    assert!(crate::trailer_coverage::commit_completion_ids(
        "work (Refs BUG-2531) [promotion 15] (#4128)"
    )
    .is_empty());
}

// trace:BUG-2635 | ai:codex
#[test]
fn bug_2635_comma_claim_groups_preserve_refs_and_policy_evidence() {
    for group in [
        "TASK-3797,BUG-2 Refs BUG-2531, BUG-3",
        "TASK-3797, BUG-2, Refs: BUG-2531,BUG-3",
        "TASK-3797 BUG-2 Refs:BUG-2531 BUG-3",
        "TASK-3797, BUG-2 Refs BUG-2531, BUG-3",
    ] {
        let subject = format!("promotion ({group}) [promotion 15] (#4128)");
        let claims = crate::trailer_coverage::commit_completion_ids(&subject);
        assert_eq!(claims, vec!["TASK-3797", "BUG-2"], "{subject}");
        let mut m = member(4128, "abc", &subject);
        m.body = include_str!("fixtures/bug2635-promotion15.txt").to_string();
        m.body.push_str("\nold round (BUG-3, BUG-4)\n");
        let raw = m.body.clone();
        let message = car_message(&m);
        assert_eq!(m.body, raw, "policy sees the full car body");
        assert_eq!(
            crate::trailer_coverage::commit_completion_ids(&message),
            claims
        );
        assert_eq!(
            crate::pr_ship::extract_trailing_spec_ids_from_subject(&subject),
            claims
        );
    }
    for group in ["Refs BUG-1, BUG-2", "Refs: BUG-1,BUG-2"] {
        let message = format!("promotion (TASK-3797) (#4128)\n\nold ({group}) (BUG-1,BUG-2)");
        assert_eq!(
            crate::trailer_coverage::commit_completion_ids(&message),
            vec!["TASK-3797"]
        );
    }
}

// trace:BUG-2723 | ai:codex
#[test]
fn bug2723_train_replaces_cancelled_fast_only_with_verified_full() {
    use crate::forge::tier_runs::fixture::{read, run, HEAD};
    let fast = run(10, "fast", "cancelled");
    let full = run(11, "full", "success");
    let judge = |runs: &[serde_json::Value]| {
        let selection = read(runs).unwrap();
        // The PR rollup omitted FULL Build and retained a stale FAST failure.
        let mut row = bug2401_row(TRAIN_CI_AGGREGATE, "fail");
        row.run_id = Some("10".into());
        let mut rows = vec![row];
        super::apply_train_selection(&mut rows, &selection).unwrap();
        let required = [TRAIN_CI_AGGREGATE.into()];
        let cfg = Default::default();
        let mut state = train_ci_readiness(&rows, &required, &cfg, false);
        super::describe_train_ci_refusal(&mut state, &rows, &required, &cfg, false, &selection);
        state
    };
    assert_eq!(
        judge(&[fast.clone(), full.clone()]),
        TrainCiReadiness::Green
    );
    let mut jobless = run(11, "", "cancelled");
    jobless["fixture_tier"] = serde_json::Value::Null;
    assert_eq!(
        judge(&[fast.clone(), jobless.clone(), run(12, "full", "success")]),
        TrainCiReadiness::Green
    );
    // A job-less cancelled run is no evidence; the FULL run decides. trace:TASK-3879 | ai:claude
    assert_eq!(
        judge(&[run(10, "full", "success"), jobless.clone()]),
        TrainCiReadiness::Green
    );
    assert!(
        matches!(judge(&[jobless]), TrainCiReadiness::InfraRed(detail) | TrainCiReadiness::Red(detail) if detail.contains("run 11 attempt 1 tier unavailable conclusion cancelled"))
    );
    let mut rerun = run(10, "fast", "failure");
    rerun["run_attempt"] = 2.into();
    assert_eq!(
        judge(&[rerun.clone(), full.clone()]),
        TrainCiReadiness::Green
    );
    assert!(
        matches!(judge(&[rerun.clone(),run(12,"fast","cancelled")]),TrainCiReadiness::InfraRed(s) if s.contains("run 12 attempt 1 tier FAST conclusion cancelled"))
    );
    assert!(matches!(
        judge(&[rerun.clone(), run(12, "fast", "in_progress")]),
        TrainCiReadiness::Pending(_)
    ));
    assert!(
        matches!(judge(&[rerun.clone(),run(12,"fast","failure")]), TrainCiReadiness::Red(reason)
        if reason.contains("run 12 attempt 1") && !reason.contains("run 10"))
    );
    for cause in ["failure", "cancelled"] {
        assert!(
            matches!(judge(&[rerun.clone(),run(11,"full",cause)]),TrainCiReadiness::Red(s) if s.contains("run 10 attempt 2 tier FAST conclusion failure"))
        );
    }
    for (field, value) in [
        ("path", serde_json::json!("another.yml")),
        ("workflow_id", 2.into()),
        ("head_repository", serde_json::json!({"id":2})),
        ("head_branch", "another".into()),
    ] {
        let mut other = full.clone();
        other[field] = value;
        assert!(
            matches!(judge(&[rerun.clone(), other]), TrainCiReadiness::Red(_)),
            "{field}"
        );
    }
    // An untiered workflow can cancel even though one of its jobs reports failure.
    let mut external = run(42, "", "cancelled");
    external["path"] = ".github/workflows/audit.yml".into();
    external["fixture_tier"] = serde_json::Value::Null;
    let selection = read(&[external]).unwrap();
    let mut row = bug2401_row("audit", "fail");
    row.run_id = Some("42".into());
    let cfg = Default::default();
    let rows = [row];
    let mut state = train_ci_readiness(&rows, &[], &cfg, false);
    super::describe_train_ci_refusal(&mut state, &rows, &[], &cfg, false, &selection);
    assert!(
        matches!(state, TrainCiReadiness::Red(s) if s.contains("run 42 conclusion cancelled") && s.contains("supersession unavailable"))
    );
    let checks = crate::forge::CommitChecks {
        sha: HEAD.into(),
        checks: vec![crate::forge::CommitCheck {
            name: "audit".into(),
            outcome: crate::forge::CheckOutcome::Failed,
            run_id: Some("42".into()),
            workflow_id: None,
            cancelled: false,
            job_id: Some(123),
            run_attempt: Some(1),
            run_in_progress: false,
        }],
    };
    assert!(
        matches!(selection.judge_commit_checks(checks, &[]).unwrap(),
        crate::forge::CommitCi::Failed(names) if names[0].contains("run 42 conclusion cancelled") && names[0].contains("supersession unavailable"))
    );
    let target = serde_json::json!({"number":1,"base":{"ref":"main"}});
    for owners in [
        serde_json::json!([{"number":2,"base":{"ref":"integration"}}]),
        serde_json::json!([{"number":2,"base":{"ref":"main"}}]),
        serde_json::json!([{"number":1,"base":{"ref":"integration"}}]),
        serde_json::json!([target, {"number":2,"base":{"ref":"integration"}}]),
        serde_json::json!([]),
        serde_json::Value::Null,
    ] {
        let mut foreign = full.clone();
        foreign["pull_requests"] = owners;
        let error = read(&[rerun.clone(), foreign]).unwrap_err();
        assert!(error.to_string().contains("not uniquely associated"));
    }
    let mut wrong = full;
    wrong["head_sha"] = "b".repeat(40).into();
    assert!(read(&[fast, wrong]).is_err());
    for bytes in [
        b"broken".as_slice(),
        br#"{"total_count":1,"workflow_runs":[]}"#,
    ] {
        assert!(
            crate::forge::tier_runs::latest_runs_at(HEAD, 1, "main", |_| Ok(bytes.to_vec()))
                .is_err()
        );
    }
    let err = crate::forge::tier_runs::latest_runs_at(HEAD, 1, "main", |_| {
        anyhow::bail!("checkpoint failure")
    })
    .unwrap_err();
    assert!(err.to_string().contains("checkpoint failure"));
}

/// TASK-3917 AC1: the one member predicate the pass and the auto-train
/// pre-scan share refuses a PR already riding a live train before any gate
/// read; the legacy automatic eligibility gate alone could not see that.
// trace:TASK-3917 | ai:claude
#[test]
fn task3917_member_predicate_refuses_a_rider_before_any_gate_read() {
    let root = repo();
    let mut checks = FakeChecks::new();
    let opts = TrainOptions {
        prs: &[],
        all_ready: true,
        dry_run: true,
        local_ci: None,
        max: 10,
        no_pull: true,
    };
    let open = vec![(12, Some(vec![(9, "abc1234".to_string())]))];
    let verdict = admit_member(
        &mut checks,
        root.path(),
        "main",
        9,
        &opts,
        (&open, &[]),
        |_| false,
    )
    .unwrap();
    assert!(
        matches!(&verdict, Err(MemberGateError::Refused(why)) if why.contains("riding live train PR #12")),
        "{verdict:?}"
    );
    assert!(checks.calls.is_empty(), "{:?}", checks.calls);
}

/// TASK-3912 AC2: with `max_prs_per_train = 3` and six ready PRs, the
/// automatic train admits the first three and the next pass the next three.
// trace:TASK-3912 | ai:claude
#[test]
fn max_prs_per_train_admits_three_now_and_the_next_three_next_pass() {
    let policy = crate::landing_policy::from_body(Some("[landing]\nmax_prs_per_train = 3\n"));
    let max = policy.auto_train_max();
    let mut first: Vec<u64> = vec![11, 12, 13, 14, 15, 16];
    let waiting = split_bounded_train(&mut first, max);
    assert_eq!(first, [11, 12, 13]);
    assert_eq!(waiting, [14, 15, 16]);
    let mut second = waiting;
    assert!(split_bounded_train(&mut second, max).is_empty());
    assert_eq!(second, [14, 15, 16]);
    // Unset keeps today's cap: all six ride one train.
    let mut all: Vec<u64> = (1..=6).collect();
    let default_max = crate::landing_policy::from_body(Some("[landing]\n")).auto_train_max();
    assert!(split_bounded_train(&mut all, default_max).is_empty());
    assert_eq!(all.len(), 6);
    // A zero max still admits one, as `--max` always has.
    let mut one = vec![1u64, 2];
    assert_eq!(split_bounded_train(&mut one, 0), [2]);
}

// A low budget backs the automatic train off; it must not widen recovery to a
// stale retained journal whose member set the pass never requested.
// trace:BUG-2735 | ai:claude
#[test]
fn bug2735_low_budget_backoff_never_resumes_a_stale_retained_journal() {
    let dir = tempfile::tempdir().unwrap();
    let mut entry = journal::Entry::new(train_of("main", &fms(&[3902])), "train/stale-1".into());
    entry.step = journal::Step::Open;
    journal::activate(dir.path(), entry).unwrap();
    journal::clear();
    assert!(journal::recovery_needed(dir.path()).unwrap());
    // Backed off: recovery is skipped outright.
    assert_eq!(recovery_request(true, &[]), None);
    assert_eq!(recovery_request(true, &[3902]), None);
    // Not backed off: the BUG-2547 set match still decides, and an empty or
    // different request resumes nothing.
    for requested in [&[][..], &[3887][..]] {
        let asked = recovery_request(false, requested).expect("recovery runs");
        let mut forge = FakeForge::mains(&["main"]);
        let mut rails = ForgeRails::new(&mut forge, "fresh".into()).with_journal(dir.path());
        let out = rails.resume_for(Some(asked)).unwrap();
        assert!(out.landed.is_empty() && out.ejected.is_empty());
        drop(rails);
        assert!(forge.merged.is_empty());
    }
    assert_eq!(journal::entries(dir.path()).unwrap().len(), 1);
}

// The same back-off, through the handler: the automatic train below 20% core
// budget skips recovery, so a stale retained journal is never resumed.
// trace:TASK-3930 | ai:claude
#[test]
fn task3930_low_budget_handler_never_resumes_a_stale_retained_journal() {
    if let Some(out) = crate::test_env::run_path_isolated_test_output() {
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            stderr.contains("auto-train: skipping candidate discovery: backing off"),
            "{stderr}"
        );
        // Recovery ran nowhere: it would report skipping the stale journal.
        assert!(
            !stderr.contains("Skipping retained train journal"),
            "{stderr}"
        );
        return;
    }
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let origin = root.join("origin.git");
    crate::test_git::commit_fixture(root);
    let git = |args: &[&str]| {
        let out = crate::test_git::git_command()
            .current_dir(root)
            .args(args)
            .output()
            .unwrap();
        assert!(out.status.success(), "git {args:?}: {out:?}");
    };
    git(&[
        "init",
        "-q",
        "--bare",
        "-b",
        "main",
        origin.to_str().unwrap(),
    ]);
    git(&["remote", "add", "origin", origin.to_str().unwrap()]);
    git(&["push", "-q", "origin", "main"]);
    std::fs::create_dir_all(root.join(".aida")).unwrap();
    std::fs::write(
        root.join(".aida/config.toml"),
        "[forge]\nprovider = \"github\"\n",
    )
    .unwrap();
    // A forge with 1/5000 core budget left; any other call is recorded.
    let gh = root.join("gh");
    crate::test_exec::write_executable(
        &gh,
        "#!/bin/sh\n[ \"$1\" = --version ] && { echo 'gh version 2.60.0'; exit 0; }\necho \"$*\" >> \"$(dirname \"$0\")/gh-calls\"\ncase \"$*\" in\n  'api rate_limit --cache 60s') echo '{\"resources\":{\"core\":{\"limit\":5000,\"remaining\":1}}}' ;;\n  *) exit 1 ;;\nesac\n",
    );
    let journal_dir = root.join(".aida/train");
    std::fs::create_dir_all(&journal_dir).unwrap();
    let mut entry = journal::Entry::new(train_of("main", &fms(&[3902])), "train/stale-1".into());
    entry.step = journal::Step::Open;
    journal::activate(&journal_dir, entry).unwrap();
    journal::clear();
    assert!(journal::recovery_needed(&journal_dir).unwrap());
    let _env = crate::test_env::AmbientGuard::hermetic_and(
        root,
        None,
        &[
            ("AIDA_TEST_GH_BINARY", Some(gh.to_str().unwrap())),
            ("GH_REPO", Some("github.com/org/repo")),
        ],
    );
    ADVISOR_LOOP.with(|v| v.set(true));
    let result = pr_train_handler_with_dispatch_ctx(
        &TrainOptions {
            prs: &[],
            all_ready: true,
            dry_run: false,
            local_ci: None,
            max: 10,
            no_pull: true,
        },
        None,
    );
    ADVISOR_LOOP.with(|v| v.set(false));
    result.unwrap();
    // Recovery never took the run lock or touched the retained journal.
    assert!(!journal_dir.join("run.lock").exists());
    let entries = journal::entries(&journal_dir).unwrap();
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0].branch, "train/stale-1");
    assert_eq!(entries[0].step, journal::Step::Open);
    let calls = std::fs::read_to_string(root.join("gh-calls")).unwrap();
    assert!(
        calls.lines().all(|l| l == "api rate_limit --cache 60s"),
        "{calls}"
    );
}

// trace:BUG-2796.AC1 | trace:BUG-2796.AC2 | trace:BUG-2796.AC3 | ai:codex
#[test]
#[cfg(target_os = "linux")]
fn next_train_boards_while_landed_trains_pull_is_running() {
    use std::time::{Duration, Instant};
    let environment = aida_core::exec_context::Environment::capture();
    if let Some(root) = environment.get("AIDA_TEST_SECOND_TRAIN") {
        let _env = crate::test_env::AmbientGuard::hermetic(Path::new(root), None);
        pr_train_handler(&TrainOptions {
            prs: &[3],
            all_ready: false,
            dry_run: false,
            local_ci: None,
            max: 10,
            no_pull: true,
        })
        .unwrap();
        return;
    }
    if let Some(out) = crate::test_env::run_path_isolated_test_output() {
        let log = String::from_utf8_lossy(&out.stderr);
        assert!(log.contains("aida pull exited with"), "{log}");
        assert!(log.contains("aida pull timed out"), "{log}");
        assert_eq!(
            String::from_utf8_lossy(&out.stdout)
                .matches("1 landed, 0 ejected")
                .count(),
            2
        );
        return;
    }
    let tmp = repo();
    let root = tmp.path();
    let base = git(root, &["rev-parse", "HEAD"]);
    write(root, "merged", "landed");
    let tip = commit(root, "s (#1)");
    git(root, &["init", "-q", "--bare", "-b", "main", "origin.git"]);
    git(
        root,
        &[
            "remote",
            "add",
            "origin",
            root.join("origin.git").to_str().unwrap(),
        ],
    );
    git(root, &["push", "-q", "origin", "main"]);
    let journal_dir = root.join(".aida/train");
    std::fs::create_dir_all(&journal_dir).unwrap();
    write(
        root,
        ".aida/config.toml",
        "[forge]\nprovider = \"github\"\n[admission]\nwait_secs=0\n",
    );
    let gh = root.join("gh");
    crate::test_exec::write_executable(
        &gh,
        format!(
            r#"#!/bin/sh
case "$1 $2" in
    'pr view')
        printf '{{"state":"MERGED","baseRefName":"main","headRefName":"train/test-%s","headRefOid":"{tip}"}}\n' "$3" ;;
    'pr list') echo '[]' ;;
    '--version ') echo 'gh version 2.60.0' ;;
    *) exit 1 ;;
esac
"#
        ),
    );
    let path = format!("{}:{}", root.display(), environment.var("PATH").unwrap());
    let _env = crate::test_env::AmbientGuard::hermetic_and(
        root,
        None,
        &[
            ("PATH", Some(&path)),
            ("AIDA_TEST_GH_BINARY", gh.to_str()),
            ("GH_REPO", Some("github.com/org/repo")),
        ],
    );
    let fake = root.join("aida");
    let _exe = crate::kernel::test_aida_exe::set(fake.clone());
    for timed_out in [false, true] {
        for (member, train) in [(1, 2), (3, 4)] {
            let mut built = train_of(&base, &fms(&[member]));
            built.tip = tip.clone();
            built.cars[0].commit = tip.clone();
            let mut entry = journal::Entry::new(built, format!("train/test-{train}"));
            entry.step = journal::Step::Members;
            entry.change_id = Some(train);
            entry.completed_members.push(member);
            journal::activate(&journal_dir, entry).unwrap();
            journal::clear();
        }
        let end = if timed_out { "sleep 30" } else { "exit 7" };
        crate::test_exec::write_executable(&fake, &format!(
            "#!/bin/sh\n[ \"$*\" = pull ] && [ \"$(readlink /proc/self/fd/0)\" = /dev/null ] || exit 9\ntouch started\nwhile [ ! -f boarded ]; do sleep 0.02; done\ntouch finishing\n{end}\n"
        ));
        let test_name = std::thread::current().name().unwrap().to_owned();
        std::thread::scope(|scope| {
            let next = scope.spawn(|| {
                let deadline = Instant::now() + Duration::from_secs(15);
                while !root.join("started").exists() {
                    assert!(Instant::now() < deadline, "pull never started");
                    std::thread::sleep(Duration::from_millis(10));
                }
                let second =
                    std::process::Command::new(crate::aida_bin::current_executable_path().unwrap())
                        .args(["--exact", &test_name, "--nocapture"])
                        .env("AIDA_TEST_SECOND_TRAIN", root)
                        .output()
                        .unwrap();
                assert!(second.status.success(), "{second:?}");
                assert!(String::from_utf8_lossy(&second.stdout).contains("landed #3"));
                write(root, "boarded", "");
            });
            pr_train_handler(&TrainOptions {
                prs: &[1],
                all_ready: false,
                dry_run: false,
                local_ci: None,
                max: 10,
                no_pull: false,
            })
            .unwrap();
            next.join().unwrap();
        });
        for marker in ["started", "boarded", "finishing"] {
            std::fs::remove_file(root.join(marker)).unwrap();
        }
    }
}

// trace:BUG-2796 | ai:codex
#[test]
#[cfg(target_os = "linux")]
fn train_interrupt_reaps_the_pull_and_stops_its_group() {
    use std::process::Command;
    let environment = aida_core::exec_context::Environment::capture();
    if let Some(dir) = environment.get("AIDA_TEST_TRAIN_INTERRUPT_DIR") {
        let mut pull = Command::new("/bin/sh");
        pull.current_dir(dir).args([
            "-c",
            r#"echo $$ > leader
               sleep 30 &
               echo $! > descendant
               kill -"$1" "$PPID"
               wait"#,
            "pull",
            environment.var("AIDA_TEST_TRAIN_SIGNAL").unwrap(),
        ]);
        journal::post_landing_pull(pull, std::time::Duration::from_secs(5)).unwrap();
        panic!("train survived the interrupt");
    }
    for (signal, code) in [("INT", 130), ("TERM", 143)] {
        let tmp = tempfile::tempdir().unwrap();
        let result = Command::new(crate::aida_bin::current_executable_path().unwrap())
            .args(["--exact", std::thread::current().name().unwrap()])
            .env("AIDA_TEST_TRAIN_INTERRUPT_DIR", tmp.path())
            .env("AIDA_TEST_TRAIN_SIGNAL", signal)
            .status()
            .unwrap();
        assert_eq!(result.code(), Some(code));
        let proc_stat = |name| {
            let pid = std::fs::read_to_string(tmp.path().join(name)).unwrap();
            std::fs::read_to_string(format!("/proc/{}/stat", pid.trim())).ok()
        };
        assert!(proc_stat("leader").is_none(), "pull was not reaped");
        // The orphan's system reaper may still have its zombie. Scheduler
        // delivery of the group SIGKILL can also lag the leader's wait.
        let until = std::time::Instant::now() + std::time::Duration::from_secs(2);
        while proc_stat("descendant").is_some_and(|s| !s.contains(") Z ")) {
            assert!(std::time::Instant::now() < until, "descendant survived");
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
    }
}

// trace:TASK-3636 | ai:codex
#[test]
#[cfg(target_os = "linux")]
fn train_sigterm_after_open_checkpoints_and_releases_lock() {
    use std::time::{Duration, Instant};

    let environment = aida_core::exec_context::Environment::capture();
    if let Some(dir) = environment.get("AIDA_TEST_TRAIN_OPEN_DRIVER") {
        let dir = std::path::Path::new(dir);
        journal::SIGTERM_TEST_DRIVER.set(true);
        let _lock = journal::lock(dir).unwrap();
        let entry = journal::Entry::new(train_of("main", &fms(&[1])), "train/signal-1".into());
        journal::activate(dir, entry).unwrap();
        journal::opened(901).unwrap();
        assert!(journal::lock_held(dir).unwrap());
        assert_eq!(journal::entries(dir).unwrap()[0].call, "train PR opened");
        signal_hook::low_level::raise(libc::SIGTERM).unwrap();
        loop {
            std::thread::park();
        }
    }

    let tmp = tempfile::tempdir().unwrap();
    let mut child = std::process::Command::new(crate::aida_bin::current_executable_path().unwrap())
        .args(["--exact", std::thread::current().name().unwrap()])
        .env("AIDA_TEST_TRAIN_OPEN_DRIVER", tmp.path())
        .spawn()
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(20);
    let status = loop {
        if let Some(status) = child.try_wait().unwrap() {
            break status;
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            panic!("driver exceeded SIGTERM watchdog");
        }
        std::thread::sleep(Duration::from_millis(10));
    };
    assert_eq!(status.code(), Some(143));
    let entries = journal::entries(tmp.path()).unwrap();
    let [entry] = entries.as_slice() else {
        panic!("expected one interrupted train journal");
    };
    assert_eq!(entry.call, "interrupted by SIGTERM; driver exited");
    assert_eq!((entry.step.label(), entry.change_id), ("Open", Some(901)));
    assert!(tmp.path().join("run.lock").is_file());
    assert!(!journal::lock_held(tmp.path()).unwrap());
}

// trace:BUG-2834 | ai:codex
#[test]
fn bug_2834_train_rebuilds_then_retires_after_riders_merge() {
    let dir = tempfile::tempdir().unwrap();
    let train = train_of("base", &[member(1, "one", "first")]);
    let mut forge = FakeForge::mains(&["base"]);
    forge.merged_rider = Some(1);
    let mut rails = ForgeRails::new(&mut forge, "test".into()).with_journal(dir.path());
    let out = drive(&mut rails, train.members()).unwrap();
    assert_eq!(out.ci_runs, 0);
    assert_eq!(out.ejected[0].reason, "already merged");
    let mut entry = journal::Entry::new(train, "train/older".into());
    entry.change_id = Some(901);
    journal::activate(dir.path(), entry).unwrap();
    rails.resume_for(Some(&[])).unwrap();
    assert!(journal::entries(dir.path()).unwrap().is_empty());
    // One open rider: recovery and the ordinary retirement both pass false.
    // trace:BUG-2847 | ai:claude
    let mut entry = journal::Entry::new(train_of("base", &fms(&[1, 2])), "train/open".into());
    entry.change_id = Some(902);
    entry.step = journal::Step::Retire { why: "red".into() };
    journal::activate(dir.path(), entry).unwrap();
    rails.resume().unwrap();
    drop(rails);
    assert_eq!(forge.members_merged, [true, true, false, false]);
    assert_eq!(forge.opened, 0);
    assert_eq!(forge.retired[0].0, 901);
    assert!(forge.retired[0].1.contains("already merged"));
}

// trace:BUG-2847 | ai:claude
#[test]
fn bug_2847_live_recovery_closes_an_open_train_whose_riders_merged() {
    let (root, remote, dir) = (repo(), repo(), tempfile::tempdir().unwrap());
    let r = root.path();
    let url = remote.path().to_str().unwrap();
    git(r, &["remote", "add", "origin", url]);
    let mut train = train_of("main", &[member(1, "one", "first")]);
    train.tip = git(r, &["rev-parse", "HEAD"]);
    let mut entry = journal::Entry::new(train, "train/older".into());
    entry.change_id = Some(901);
    journal::activate(dir.path(), entry.clone()).unwrap();
    let mut good = crate::forge::fake::RecordingForge::new();
    good.metadata_state = ChangeState::Merged; // the rider
    good.landed_open = Some((901, ChangeState::Closed));
    good.metadata_head = entry.train.tip.clone();
    good.metadata_branch = entry.branch.clone();
    let [mut head, mut branch, mut base, mut stuck] = std::array::from_fn(|_| good.clone());
    head.metadata_head = "moved".into();
    branch.metadata_branch = "moved".into();
    base.metadata_base = "moved".into();
    stuck.landed_open = Some((901, ChangeState::Open));
    stuck.closed = Default::default();
    let host = |forge| LiveTrainForge {
        project_root: r.into(),
        main_worktree: r.into(),
        base: "main".into(),
        forge,
        named: false,
        dispatch_ctx: None,
        dispatch_abort: None,
    };
    let (change, state) = host(&good).recover_change(&entry, true).unwrap();
    assert_eq!(state, ChangeState::Open);
    for (forge, merged) in [
        (&good, false),
        (&head, true),
        (&branch, true),
        (&base, true),
    ] {
        assert!(host(forge).recover_change(&entry, merged).is_err());
        let retired = host(forge).retire_checked(&change, &entry.train, "why", merged);
        assert!(retired.is_err());
    }
    assert!(good.closed().is_empty(), "a refusal must precede the close");
    for (forge, closes) in [(&stuck, false), (&good, true)] {
        let mut live = host(forge);
        let mut rails = ForgeRails::new(&mut live, "test".into()).with_journal(dir.path());
        let resumed = rails.resume_for(Some(&[])).map(|_| ());
        assert_eq!(resumed.is_ok(), closes, "{resumed:?}");
        let why = "All member PRs are already merged. Closing this train.";
        assert_eq!(forge.closed(), [(901, why.to_string())]);
        let retained = !journal::entries(dir.path()).unwrap().is_empty();
        assert_eq!(retained, !closes, "only a confirmed close ends the journal");
    }
}

#[test]
fn bug_2847_live_open_rechecks_riders_before_create() {
    use ChangeState::{Closed, Merged, Open};
    let (root, remote) = (repo_with_specs(&["TASK-9001"]), repo());
    let r = root.path();
    write(r, ".git/info/exclude", ".aida-store/\n.aida/\n");
    crate::test_env::write_project_config_fixture(r, "store_path = \".aida-store\"\n");
    let url = remote.path().to_str().unwrap();
    git(r, &["remote", "add", "origin", url]);
    let head = pr_branch(r, "rider", |r| write(r, "rider", "work\n"));
    let train = build(r, "main", &[member(1, &head, "rider (TASK-9001)")]).unwrap();
    for (state, reason) in [(Merged, "already merged"), (Closed, "already closed")] {
        let mut forge = crate::forge::fake::RecordingForge::new();
        forge.opens_as = Some(901);
        forge.metadata_state = state;
        // The preflight and the original rider check both read Open.
        *forge.metadata_states.lock().unwrap() = [Open; 2].into();
        let mut live = LiveTrainForge {
            project_root: r.into(),
            main_worktree: r.into(),
            base: "main".into(),
            forge: &forge,
            named: false,
            dispatch_ctx: None,
            dispatch_abort: None,
        };
        let err = live.open(&train, "train/test").unwrap_err();
        assert_eq!(err.downcast::<ObsoleteTrain>().unwrap().0[0].reason, reason);
        assert!(forge.opened.lock().unwrap().is_empty());
        assert!(git(remote.path(), &["branch", "--list", "train/test"]).is_empty());
    }
}

#[test]
fn bug_2900_train_lists_gitlinks_ignored_in_gitmodules() {
    use crate::test_git::submodule;

    let temp = submodule::repo();
    let repo = temp.path();
    let path = "aida-cli-lib/src/gate/vendor";
    submodule::stage(repo, path, "HEAD");
    let head = submodule::commit(repo, "add gitlink");
    submodule::hide(repo, path, "gitmodules");
    assert_eq!(
        super::regen::touched_paths(repo, "HEAD^", &head).unwrap(),
        vec![path]
    );
}

// trace:STORY-3607 | ai:claude
fn trial(lines: &[(&str, u64, &str)]) -> (tempfile::TempDir, std::path::PathBuf) {
    let (root, torn) = (
        tempfile::tempdir().unwrap(),
        r#"{"kind":"decision","pr":9,"answer":"skip-ide"#,
    );
    let dir = root.path().join(".aida/train");
    let body = lines.iter().fold(format!("{torn}\n"), |body, (kind, pr, value)| {
        body + &format!(r#"{{"kind":"{kind}","pr":{pr},"head":"head{pr}","train_tip":"car{pr}","answer":"{value}","result":"{value}"}}"#) + "\n"
    });
    std::fs::create_dir_all(&dir)
        .and_then(|()| std::fs::write(dir.join("train-ci-trial.jsonl"), body))
        .unwrap();
    (root, dir)
}

// trace:STORY-3607 | ai:codex
#[test]
fn story_3607_a_skipped_train_lands_and_records_skipped() {
    let dir = tempfile::tempdir().unwrap();
    let mut forge = FakeForge::mains(&["m0"]);
    forge.ci_skipped = true;
    forge.on_main = vec![("Lcar1".into(), "m0".into())];
    let mut rails = ForgeRails::new(&mut forge, "skip".into()).with_journal(dir.path());
    let out = drive(&mut rails, fms(&[1])).unwrap();
    assert_eq!(out.landed, [(1, "car1".into())]);
    drop(rails);
    assert_eq!(forge.merged.len(), 1);
    let trial =
        std::fs::read_to_string(dir.path().join(concat!("train-ci-", "trial.jsonl"))).unwrap();
    assert!(trial.contains(r#""result":"skipped""#), "{trial}");
    assert!(!trial.contains(r#""result":"green""#), "{trial}");

    let mut rails = ForgeRails::new(&mut forge, "direct".into());
    let train = train_of("m0", &fms(&[1]));
    assert_eq!(rails.test(&[train]).unwrap(), [CiVerdict::Skipped]);
    assert!(rails.green_times.is_empty(), "{:?}", rails.green_times);
}

// trace:STORY-3607 | ai:codex
#[test]
fn story_3607_a_skipped_train_resumes_after_final_gate_unavailability() {
    let dir = tempfile::tempdir().unwrap();
    let mut forge = FakeForge::mains(&["m0"]);
    forge.ci_skipped = true;
    forge.final_gate_unavailable = Some("final gate CI unavailable".into());
    forge.on_main = vec![("Lcar1".into(), "m0".into())];
    let members = fms(&[1]);
    let mut rails = ForgeRails::new(&mut forge, "skip".into()).with_journal(dir.path());
    let first = drive(&mut rails, members.clone()).unwrap();
    assert!(first.ejected.is_empty(), "{:?}", first.ejected);
    assert!(first.landed.is_empty());
    assert!(first.error.unwrap().contains("final gate CI unavailable"));
    drop(rails);
    assert!(forge.merged.is_empty());
    assert!(forge.retired.is_empty());
    assert_eq!(forge.opened, 1);
    assert_eq!(forge.wait_calls, 1);
    assert_eq!(forge.rechecks, 0);

    let saved = journal::entries(dir.path()).unwrap();
    let [entry] = saved.as_slice() else {
        panic!("expected one unfinished journal, found {}", saved.len());
    };
    let change_id = entry.change_id.unwrap();
    let branch = &entry.branch;
    let tip = &entry.train.tip;
    let [car] = entry.train.cars.as_slice() else {
        panic!("expected one saved member");
    };
    assert_eq!(car.member.pr, members[0].pr);
    assert_eq!(car.member.head, members[0].head);

    let mut rails = ForgeRails::new(&mut forge, "resume".into()).with_journal(dir.path());
    let second = rails.resume_for(Some(&[1])).unwrap();
    assert!(second.ejected.is_empty(), "{:?}", second.ejected);
    assert_eq!(&rails.change_for(tip).unwrap().branch, branch);
    drop(rails);
    assert_eq!(forge.wait_calls, 2);
    assert_eq!(forge.merged, [(change_id, tip.clone())]);
    assert_eq!(second.landed, [(1, "Lcar1".into())]);
    assert_eq!(forge.opened, 1);
    assert!(forge.retired.is_empty());
    assert!(journal::entries(dir.path()).unwrap().is_empty());
}

#[test]
fn story_3607_trial_report_counts_the_last_50_one_pr_train_starts() {
    let mut lines: Vec<_> = (100..160)
        .flat_map(|pr| [("decision", pr, "skip-identical"), ("result", pr, "red")])
        .collect();
    lines.extend((200..246).map(|pr| ("decision", pr, "run")));
    let fixture = [
        (1, "skip-identical", "red"),
        (2, "skip-disjoint", "green"),
        (3, "run", "red"),
        (4, "not-measured", "unknown"),
    ];
    lines.extend(
        fixture
            .into_iter()
            .flat_map(|(pr, answer, result)| [("decision", pr, answer), ("result", pr, result)]),
    );
    lines.extend([("decision", 0, "run: several PRs"), ("decision", 1, "run")]);
    let (json, text) = check::trial_report(&trial(&lines).1);
    let counts = r#"{"trains":50,"would_skip_identical":1,"would_skip_disjoint_only":1,"run":47,"not_measured":1,"would_skip_with_red_train_ci":1,"untrained":{"landings":0,"would_skip_identical":0,"would_skip_disjoint_only":0,"run":0,"not_measured":0}}"#;
    assert_eq!(
        json,
        serde_json::from_str::<serde_json::Value>(counts).unwrap()
    );
    assert_eq!(text, "Train CI trial (last 50 of 50 one-PR trains and untrained ships, information only): would-skip-identical 1, would-skip-disjoint only 1, run 47, not-measured 1; untrained 0: would-skip-identical 0, would-skip-disjoint only 0, run 0, not-measured 0; WOULD-SKIP WITH A RED TRAIN CI: 1");
}

#[test]
fn story_3607_an_unwritable_trial_file_leaves_the_train_unchanged_and_a_skip_still_waits() {
    let run = |blocked: bool| {
        let ((_root, dir), started) = (
            trial(&[("decision", 1, "skip-identical")]),
            std::time::Instant::now(),
        );
        let skips = check::trial_report(&dir).0["would_skip_identical"].clone();
        if blocked {
            let path = dir.join("train-ci-trial.jsonl");
            std::fs::remove_file(&path)
                .and_then(|()| std::fs::create_dir(&path))
                .unwrap();
        }
        let (mut f, train) = (FakeForge::mains(&["m0"]), train_of("m0", &fms(&[1])));
        f.on_main = vec![("Lcar1".into(), "m0".into())];
        let mut rails = ForgeRails::new(&mut f, "t".into()).with_journal(&dir);
        let verdicts = rails
            .test(std::slice::from_ref(&train))
            .map_err(|e| format!("{e:#}"));
        let landing = rails.land(&train).map_err(|e| format!("{e:#}"));
        assert!(
            started.elapsed().as_secs() < 10,
            "the train waited on the recorder"
        );
        drop(rails);
        (verdicts, landing, f.merged.clone(), f.wait_calls, skips)
    };
    let landed = (
        Ok(vec![CiVerdict::Green]),
        Ok(Landing::Landed("m0".into())),
        vec![(901, "car1".into())],
        1,
        1.into(),
    );
    assert_eq!((run(true), run(false)), (landed.clone(), landed));
}

#[test]
fn story_3607_a_low_rate_limit_records_not_measured_without_check_reads() {
    let ((_root, dir), reads) = (
        trial(&[]),
        std::sync::Arc::new(std::sync::Mutex::new(Vec::new())),
    );
    let (seen, train) = (reads.clone(), train_of("m0", &fms(&[1])));
    let api: check::TrialApi = Box::new(move |_, endpoint| {
        seen.lock().unwrap().push(endpoint.to_owned());
        let stdout = br#"{"resources":{"core":{"remaining":499}}}"#.to_vec();
        Ok(std::process::Output {
            status: Default::default(),
            stdout,
            stderr: Vec::new(),
        })
    });
    check::record_train_start(
        &dir,
        &train,
        &FakeForge::default().open(&train, "t-1").unwrap(),
        api,
    );
    for _ in 0..500 {
        if check::trial_report(&dir).0["trains"] == 0 {
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
    }
    assert_eq!(check::trial_report(&dir).0["not_measured"], 1);
    assert_eq!(*reads.lock().unwrap(), ["rate_limit"]);
}

// ─────────────────────── --expect-head (BUG-2952) ───────────────────────

/// T1: the pin takes exactly one PR and a full lower-case SHA; everything
/// else is refused before any forge read.
// trace:BUG-2952 | ai:claude
#[test]
fn bug2952_expect_head_takes_one_pr_and_a_full_sha() {
    let x = "a".repeat(40);
    let parse = |args: &[&str]| {
        crate::TEST_CLI.try_parse_from(["aida", "pr", "train"].iter().chain(args.iter()))
    };
    assert!(parse(&["41", "--expect-head", &x]).is_ok());
    let upper = "A".repeat(40);
    for bad in [
        &["--all-ready", "--expect-head", &x][..],
        &["--check", "41", "--expect-head", &x],
        &["--status", "--expect-head", &x],
        &["--sweep", "--expect-head", &x],
        &["41", "--expect-head", "abc1234"],
        &["41", "--expect-head", &upper],
        &["41", "--expect-head", &"g".repeat(40)],
    ] {
        assert!(parse(bad).is_err(), "{bad:?}");
    }
    for prs in [
        vec!["41".to_string(), "42".into()],
        vec!["hold".into(), "41".into()],
    ] {
        let why = crate::pr_cmd::handle_pr_command(&crate::pr_cmd::PrCommand::Train {
            status: false,
            json: false,
            abandon: None,
            sweep: false,
            prs,
            all_ready: false,
            dry_run: false,
            local_ci: None,
            max: 10,
            no_pull: false,
            check: false,
            all_open: false,
            timeout: 45,
            skip_full_check: false,
            expect_head: Some(x.clone()),
        })
        .unwrap_err();
        assert!(format!("{why}").contains("exactly one PR"), "{why}");
    }
}

/// T2: a head other than the pinned one is refused at the member gate; the
/// pinned head is admitted exactly as without the flag.
// trace:BUG-2952 | ai:claude
#[test]
fn bug2952_member_gate_refuses_a_head_other_than_the_pinned_one() {
    let (x, y) = ("a".repeat(40), "b".repeat(40));
    let mut c = FakeChecks::new();
    let why = with_expect_head(Some((41, y)), || gate_member_with(&mut c, "main", 41)).unwrap_err();
    assert_eq!(
        why,
        "PR 41 head is aaaaaaaaaa but --expect-head named bbbbbbbbbb; request the train again for the new head"
    );
    let pinned = with_expect_head(Some((41, x)), || gate_member_with(&mut c, "main", 41)).unwrap();
    let mut plain = FakeChecks::new();
    assert_eq!(pinned, gate_member_with(&mut plain, "main", 41).unwrap());
    // The pin is scoped to the call.
    assert!(expect_head_refusal(41, "z").is_none());
}

/// T3: a pinned member whose head moves before landing is dropped from the
/// follow-up train and never re-admitted at the new head in the same run:
/// any later gate of it (re-admission, or the final re-gate before the
/// merge) refuses the new head.
// trace:BUG-2952 | ai:claude
#[test]
fn bug2952_a_pinned_member_that_moves_is_dropped_and_not_readmitted() {
    let z = "c".repeat(40);
    let mut rails = Script {
        bad: vec![2],
        moved: vec![(2, z.clone())],
        ..Script::default()
    };
    let pin = Some((2, ms(&[2])[0].head.clone()));
    let out = with_expect_head(pin.clone(), || drive(&mut rails, ms(&[1, 2, 3, 4]))).unwrap();
    assert!(
        rails.tested[1..].iter().all(|t| !t.contains(&2)),
        "{:?}",
        rails.tested
    );
    assert!(rails.landed.iter().all(|l| !l.contains(&2)));
    assert_eq!(prs_of(&out.ejected), vec![2]);
    let reason = &out.ejected[0].reason;
    assert!(reason.contains("--expect-head named h;"), "{reason}");
    assert!(!reason.contains("re-enters"), "{reason}");
    let mut c = FakeChecks::new();
    c.meta.head_sha = z;
    let pin = Some((41, "a".repeat(40)));
    let why = with_expect_head(pin, || gate_member_with(&mut c, "main", 41)).unwrap_err();
    assert!(why.contains("request the train again"), "{why}");
}

#[test]
fn story_3607_untrained_ships_share_the_window_and_never_count_as_a_red_train() {
    let mut lines: Vec<_> = (200..248).map(|pr| ("decision", pr, "run")).collect();
    lines.extend([
        ("untrained", 1, "skip-identical"),
        ("untrained", 1, "run"),
        ("result", 1, "red"),
        ("untrained", 2, "not-measured"),
        ("decision", 3, "skip-disjoint"),
    ]);
    let (json, text) = check::trial_report(&trial(&lines).1);
    let untrained = r#"{"landings":2,"would_skip_identical":1,"would_skip_disjoint_only":0,"run":0,"not_measured":1}"#;
    assert_eq!(
        json["untrained"],
        serde_json::from_str::<serde_json::Value>(untrained).unwrap()
    );
    assert_eq!((&json["trains"], &json["run"]), (&48.into(), &47.into()));
    assert_eq!(json["would_skip_with_red_train_ci"], 0);
    assert!(text.contains("(last 50 of 50 "), "{text}");
    assert!(text.contains("; untrained 2: would-skip-identical 1, would-skip-disjoint only 0, run 0, not-measured 1; WOULD-SKIP WITH A RED TRAIN CI: 0"), "{text}");
}

// Ship's recorder: one rate_limit read, at most `wait` of Ship's time.
fn untrained_ship_with(
    remaining: Option<u64>,
    wait: std::time::Duration,
) -> (
    tempfile::TempDir,
    std::time::Duration,
    Vec<String>,
    serde_json::Value,
) {
    let (root, reads) = (
        tempfile::tempdir().unwrap(),
        std::sync::Arc::new(std::sync::Mutex::new(Vec::new())),
    );
    let (seen, (release, blocked)) = (reads.clone(), std::sync::mpsc::channel::<()>());
    let api: check::TrialApi = Box::new(move |_, endpoint| {
        seen.lock().unwrap().push(endpoint.to_owned());
        let Some(left) = remaining else {
            let _ = blocked.recv_timeout(std::time::Duration::from_secs(60));
            anyhow::bail!("blocked rate_limit read");
        };
        let stdout = format!(r#"{{"resources":{{"core":{{"remaining":{left}}}}}}}"#).into();
        Ok(std::process::Output {
            status: Default::default(),
            stdout,
            stderr: Vec::new(),
        })
    });
    let started = std::time::Instant::now();
    check::untrained_ship(
        (root.path(), root.path()),
        (7, Some("h7".into())),
        wait,
        api,
    );
    let elapsed = started.elapsed();
    drop(release);
    let dir = root.path().join(".aida/train");
    for _ in 0..500 {
        if check::trial_report(&dir).0["untrained"]["landings"] == 0 {
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
    }
    let line = std::fs::read_to_string(dir.join("train-ci-trial.jsonl")).unwrap();
    let reads = reads.lock().unwrap().clone();
    (
        root,
        elapsed,
        reads,
        serde_json::from_str(line.trim()).unwrap(),
    )
}

#[test]
fn story_3607_a_blocked_ship_recorder_costs_ship_at_most_its_wait() {
    let wait = std::time::Duration::from_secs(2);
    let (_root, elapsed, reads, line) = untrained_ship_with(None, wait);
    assert!(
        elapsed >= wait && elapsed < wait + std::time::Duration::from_secs(5),
        "{elapsed:?}"
    );
    assert_eq!(reads, ["rate_limit"]);
    assert_eq!(
        (&line["kind"], &line["pr"], &line["answer"]),
        (&"untrained".into(), &7.into(), &"not-measured".into())
    );
}

#[test]
fn story_3607_a_low_rate_limit_ship_records_not_measured_without_check_reads() {
    let wait = std::time::Duration::from_secs(30);
    let (_root, elapsed, reads, line) = untrained_ship_with(Some(499), wait);
    assert!(elapsed < std::time::Duration::from_secs(5), "{elapsed:?}");
    assert_eq!(reads, ["rate_limit"]);
    let expected =
        r#"{"kind":"untrained","pr":7,"head":"h7","main_tip":null,"answer":"not-measured"}"#;
    assert_eq!(
        line,
        serde_json::from_str::<serde_json::Value>(expected).unwrap()
    );
}

// trace:STORY-3607 | ai:codex
#[test]
fn story_3607_rerun_always_train_waits() {
    use crate::forge::tier_runs::fixture::{read, run, HEAD};
    use serde_json::json;

    let job = |id, attempt, name: &str, status: &str, conclusion: Option<&str>| {
        json!({"id":id,"name":name,"run_id":20,"run_attempt":attempt,"head_sha":HEAD,
            "status":status,"conclusion":conclusion})
    };
    let mut rerun = run(20, "full", "in_progress");
    rerun["run_attempt"] = 2.into();
    rerun["fixture_attempts"] = json!({"1": [
        job(1, 1, "ci-tier: full", "completed", Some("success")),
        job(2, 1, "CI (unit)", "completed", Some("failure")),
        job(3, 1, TRAIN_CI_AGGREGATE, "completed", Some("failure")),
    ]});
    let queued = job(4, 2, TRAIN_CI_AGGREGATE, "queued", None);
    let running = job(5, 2, "CI (unit)", "in_progress", None);
    let judge = |rerun: &serde_json::Value, tolerate_hold| {
        let selection = read(std::slice::from_ref(rerun)).unwrap();
        let mut rows = vec![bug2401_row(crate::ci_gate::HOLD_GATE_CHECK, "pass")];
        super::apply_train_selection(&mut rows, &selection).unwrap();
        train_ci_readiness(
            &rows,
            &[TRAIN_CI_AGGREGATE.into()],
            &Default::default(),
            tolerate_hold,
        )
    };
    for shard_listed in [false, true] {
        rerun["fixture_jobs"] = if shard_listed {
            json!([running, queued])
        } else {
            json!([queued])
        };
        for tolerate_hold in [false, true] {
            let state = judge(&rerun, tolerate_hold);
            assert!(
                matches!(state, TrainCiReadiness::Pending(_)),
                "shard_listed={shard_listed}, tolerate_hold={tolerate_hold}: {state:?}"
            );
        }
    }

    rerun["status"] = "completed".into();
    for conclusion in ["success", "failure"] {
        rerun["conclusion"] = conclusion.into();
        rerun["fixture_jobs"] = json!([
            job(5, 2, "CI (unit)", "completed", Some(conclusion)),
            job(4, 2, TRAIN_CI_AGGREGATE, "completed", Some(conclusion)),
        ]);
        for tolerate_hold in [false, true] {
            let state = judge(&rerun, tolerate_hold);
            if conclusion == "success" {
                assert_eq!(state, TrainCiReadiness::Green);
            } else {
                assert!(matches!(state, TrainCiReadiness::Red(_)), "{state:?}");
            }
        }
    }
}

// trace:STORY-3607 | ai:codex
#[test]
#[rustfmt::skip]
fn story_3607_omission_rule() {
    use crate::{ci_gate::HOLD_GATE_CHECK as HOLD, forge::tier_runs::fixture::{read, run, HEAD}};
    let failures: Vec<_> = ["omit", "missing Build", "pending Build", "FAST Build", "pending hold",
                 "mixed holds", "failed hold beside a passed one", "quality path", "failed job", "cancelled job", "inherited failure",
                 "FAST Build, FULL Build not registered", "hold outside required",
                 "missing hold outside required", "mixed-case hold failure"].into_iter().filter_map(|case| {
        let job = |id, name, conclusion| serde_json::json!({"id":id,"name":name,"run_id":20,"head_sha":HEAD,
            "status":"completed","conclusion":conclusion});
        let mut full = run(20, "full", "in_progress");
        match case {
            "missing Build" | "FAST Build, FULL Build not registered" => full["fixture_jobs"] = serde_json::json!([job(1, "ci-tier: full", "success")]),
            "quality path" => full["path"] = ".github/workflows/quality.yml".into(),
            "failed job" => full["fixture_jobs"] = serde_json::json!([job(1, "ci-tier: full", "success"), job(2, "CI (unit)", "failure")]),
            "cancelled job" => full["fixture_jobs"] = serde_json::json!([job(1, "ci-tier: full", "success"), job(2, "CI (unit)", "cancelled")]),
            "inherited failure" => {
                full["run_attempt"] = 2.into();
                full["fixture_attempts"] = serde_json::json!({"1": [job(2, "CI (unit)", "failure")]});
            }
            _ => {}
        }
        let mut runs = vec![full];
        let unregistered = case == "FAST Build, FULL Build not registered";
        if case == "FAST Build" || unregistered { runs.push(run(10, "fast", "success")); }
        let selection = read(&runs).unwrap();
        let outside_required = case.ends_with("outside required");
        let required = if outside_required {
            &["Quality".into()][..]
        } else {
            &[HOLD.into(), TRAIN_CI_AGGREGATE.into()][..1 + usize::from(case.ends_with("Build") || unregistered)]
        };
        let mut rows = vec![bug2401_row(HOLD, if case == "pending hold" { "pending" } else { "pass" })];
        if case == "mixed holds" { rows.push(bug2401_row(HOLD, "pending")); }
        if case == "missing hold outside required" { rows.clear(); }
        if outside_required { rows.push(bug2401_row("Quality", "pass")); }
        let tolerate_hold = matches!(case, "failed hold beside a passed one" | "mixed-case hold failure");
        if tolerate_hold {
            let failed_name = if case == "mixed-case hold failure" { "MERGE-HOLD-GATE" } else { HOLD };
            rows.push(bug2401_row(failed_name, "fail"));
        }
        super::apply_train_selection(&mut rows, &selection).unwrap();
        let omitted = super::leave_train_ci_running(&mut rows, &selection, required).unwrap();
        let state = train_ci_readiness(&rows, required, &Default::default(), tolerate_hold);
        let verdict_matches = matches!((omitted, &state), (true, TrainCiReadiness::Green) | (false, TrainCiReadiness::Pending(_)));
        let expect_omission = matches!(case, "omit" | "hold outside required");
        (!verdict_matches || omitted != expect_omission).then(|| format!("{case}: omitted={omitted}, {state:?}"))
    }).collect();
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

#[test]
#[rustfmt::skip]
fn story_3607_omission_rule_at_the_exact_tip() {
    use crate::{ci_gate::HOLD_GATE_CHECK as HOLD, forge::{tier_runs::fixture::{read, run, HEAD},
        CheckOutcome, CommitCheck, CommitChecks, CommitCi}};
    let passed = |name: &str, id: Option<&str>| CommitCheck {
        name: name.into(), outcome: CheckOutcome::Passed, run_id: id.map(String::from),
        workflow_id: None, cancelled: false, job_id: None, run_attempt: None, run_in_progress: false,
    };
    let pending_raw = CommitCheck {
        outcome: CheckOutcome::Pending,
        ..passed("CI (unit)", Some("20"))
    };
    let quality_run = |name, id| CommitCheck {
        workflow_id: Some("2".into()),
        ..passed(name, Some(id))
    };
    for (case, checks, required) in [
        ("omit", vec![passed(HOLD, None), pending_raw], &[HOLD][..]),
        ("quality case mismatch", vec![passed(HOLD, None), passed("quality", None)], &[HOLD, "Quality"][..]),
        ("old Build", vec![passed(HOLD, None), passed(TRAIN_CI_AGGREGATE, Some("10"))], &[HOLD, TRAIN_CI_AGGREGATE][..]),
        ("old hold", vec![passed(HOLD, Some("10"))], &[HOLD][..]),
        ("superseded Quality", vec![passed(HOLD, None), quality_run("Quality", "11"),
            quality_run("Lint", "11"), quality_run("Lint", "12")], &[HOLD, "Quality"][..]),
    ] {
        let mut pending = run(20, "full", "in_progress");
        pending["fixture_jobs"] = serde_json::json!([{"id":1,"name":"ci-tier: full","run_id":20,
            "head_sha":HEAD,"status":"completed","conclusion":"success"}]);
        let mut selection = read(&[run(10, "full", "success"), pending]).unwrap();
        let checks = CommitChecks { sha: HEAD.into(), checks };
        let omitted = super::leave_exact_tip_ci_running(&checks, &mut selection, required).unwrap();
        let state = selection.judge_commit_checks(checks, required).unwrap();
        assert!(matches!((omitted, &state), (true, CommitCi::Green) | (false, CommitCi::Pending(_))) && omitted == (case == "omit"), "{case}: omitted={omitted}, {state:?}");
    }
}

// trace:STORY-3607 | ai:codex
#[test]
fn story_3607_omission_rule_keeps_other_evidence() {
    use crate::ci_gate::HOLD_GATE_CHECK as HOLD;
    use crate::forge::{
        tier_runs::fixture::{read, run, HEAD},
        CheckOutcome, CommitCheck, CommitChecks, CommitCi,
    };
    use serde_json::json;

    let required = [HOLD.into()];
    let hold = bug2401_row(HOLD, "pass");
    let pending = run(20, "full", "in_progress");
    let mut quality = run(30, "full", "in_progress");
    quality["name"] = "Quality".into();
    quality["path"] = ".github/workflows/quality.yml".into();
    quality["workflow_id"] = 2.into();
    let mut red_quality = quality.clone();
    red_quality["fixture_jobs"] = json!([
        {"id": 1, "name": "ci-tier: full", "run_id": 30, "head_sha": HEAD,
            "status": "completed", "conclusion": "success"},
        {"id": 2, "name": "Lint", "run_id": 30, "head_sha": HEAD,
            "status": "completed", "conclusion": "failure"},
    ]);

    for (case, runs) in [
        ("successful CI", vec![run(20, "full", "success")]),
        ("red job in another run", vec![pending.clone(), red_quality]),
    ] {
        let selection = read(&runs).unwrap();
        assert_eq!(selection.selected.len(), runs.len(), "{case}");
        let mut rows = vec![hold.clone()];
        super::apply_train_selection(&mut rows, &selection).unwrap();
        let before = rows.clone();
        let omitted = super::leave_train_ci_running(&mut rows, &selection, &required).unwrap();
        assert!(!omitted, "{case}: omitted={omitted}");
        assert_eq!(rows, before, "{case}: lost selected rows");
    }

    let mut selection = read(&[pending, quality]).unwrap();
    let mut rows = vec![hold.clone()];
    super::apply_train_selection(&mut rows, &selection).unwrap();
    let mut expected = rows.clone();
    expected.retain(|row| row.run_id.as_deref() != Some("20"));
    assert!(expected
        .iter()
        .any(|row| row.run_id.as_deref() == Some("30")));
    assert!(super::leave_train_ci_running(&mut rows, &selection, &required).unwrap());
    assert_eq!(rows, expected, "train adapter must retain quality.yml rows");
    assert!(matches!(
        train_ci_readiness(&rows, &required, &Default::default(), false),
        TrainCiReadiness::Pending(_)
    ));

    let checks = CommitChecks {
        sha: HEAD.into(),
        checks: vec![CommitCheck {
            name: HOLD.into(),
            outcome: CheckOutcome::Passed,
            run_id: None,
            workflow_id: None,
            cancelled: false,
            job_id: None,
            run_attempt: None,
            run_in_progress: false,
        }],
    };
    assert!(super::leave_exact_tip_ci_running(&checks, &mut selection, &[HOLD]).unwrap());
    let retained: Vec<_> = selection.selected.iter().map(|run| run.id).collect();
    assert_eq!(retained, [30], "exact-tip adapter must retain quality.yml");
    assert!(matches!(
        selection.judge_commit_checks(checks, &[HOLD]).unwrap(),
        CommitCi::Pending(_)
    ));
}
