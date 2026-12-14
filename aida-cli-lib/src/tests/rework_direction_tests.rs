//! BUG-057: a lane relaunched with a merge-only `ADVISOR BRIEF` re-ran the
//! older review verdict's work instead. These pin what the rework pickup
//! prompt leads with, end to end through `assemble_pickup_prompt` (the
//! function `handle_queue_work` calls), and the git conflict forecast.
// trace:BUG-B6B1278890774EF993D2EBC327862470-057 | ai:claude
use super::*;
use crate::queue_cmd::{QueueWorkMode, QueueWorkPlan};
use crate::session::HeadlessVendor;

fn pickup_prompt_text(inputs: &PickupInputs<'_>) -> String {
    assemble_pickup_prompt(inputs).0
}

fn comment(mins_ago: i64, content: &str) -> aida_core::Comment {
    let mut c = aida_core::Comment::new("advisor".to_string(), content.to_string());
    c.created_at = Utc::now() - chrono::Duration::minutes(mins_ago);
    c
}

fn item_plan() -> QueueWorkPlan {
    QueueWorkPlan {
        done_rework_change: None,
        mode: QueueWorkMode::Item,
        entries: Vec::new(),
        scope: "BUG-051".into(),
        review_target: None,
        anchor_display: "BUG-051".into(),
        anchor_title: "anchor".into(),
    }
}

const FINDINGS: &str =
    "REVIEW FINDINGS TO ADDRESS (PR #3169):\nVerdict: request-changes\n- run the bwrap tests";

fn assemble(
    plan: &QueueWorkPlan,
    findings: Option<&str>,
    comments: &[aida_core::Comment],
    conflict: Option<&MainConflict>,
) -> String {
    assemble_led(plan, findings, comments, conflict, false)
}

// trace:BUG-2918 | ai:claude
fn assemble_led(
    plan: &QueueWorkPlan,
    findings: Option<&str>,
    comments: &[aida_core::Comment],
    conflict: Option<&MainConflict>,
    brief_leads: bool,
) -> String {
    pickup_prompt_text(&PickupInputs {
        plan,
        role: "implementer",
        plan_only: false,
        guided: false,
        review_findings: findings
            .map(ReviewResult::Available)
            .unwrap_or(ReviewResult::Unavailable),
        selected_change: None,
        change_state: &|_| Some(crate::forge::ChangeState::Open),
        spec_comments: comments,
        spec: None,
        conflict,
        ci_failures: None,
        brief_leads,
    })
}

/// The merge with main (BUG-2380): the PR head's CI failures sit on top of
/// the base prompt, below the advisor leads, as main ordered them.
// trace:BUG-B6B1278890774EF993D2EBC327862470-057 | ai:claude
#[test]
fn ci_failures_sit_below_the_leads_and_above_the_findings() {
    let _g = no_gate();
    let comments = vec![
        comment(90, FINDINGS),
        comment(30, "Advisor ruling: keep the config-only change"),
    ];
    let plan = item_plan();
    let conflict = MainConflict {
        pr: 3177,
        base: "main".into(),
        files: vec!["f.txt".into()],
    };
    let prompt = pickup_prompt_text(&PickupInputs {
        plan: &plan,
        role: "implementer",
        plan_only: false,
        guided: false,
        review_findings: ReviewResult::Available(FINDINGS),
        selected_change: None,
        change_state: &|_| Some(crate::forge::ChangeState::Open),
        spec_comments: &comments,
        spec: None,
        conflict: Some(&conflict),
        ci_failures: Some("CI FAILURES AT THE PR HEAD:\n- lib-0: some_test\n"),
        brief_leads: false,
    });
    let at = |needle: &str| {
        prompt
            .find(needle)
            .unwrap_or_else(|| panic!("{needle} missing: {prompt}"))
    };
    assert!(prompt.starts_with("FIRST TASK"), "{prompt}");
    assert!(at("ADVISOR RULING (") < at("CI FAILURES AT THE PR HEAD"));
    assert!(at("CI FAILURES AT THE PR HEAD") < at("run the bwrap tests"));
}

fn no_gate() -> crate::test_env::EnvVarsGuard {
    crate::test_env::EnvVarsGuard::apply(&[("AIDA_AGENT_GATE_NAME", None)])
}

// trace:BUG-2523 | ai:codex
#[test]
fn story_2688_signoff_supersedes_sketch_only_brief_in_lane_prompt() {
    let _g = no_gate();
    for header in [
        "ADVISOR SIGNOFF 2026-11-11 02:45: implement S1 now",
        "## Advisor amendment: implement S1 now",
        "**ADVISOR RULING:** implement S1 now",
    ] {
        let mut brief = comment(1440, "ADVISOR BRIEF: sketch-only lane; no implementation");
        brief.created_at = "2026-11-10T12:00:00Z".parse().unwrap();
        let mut instruction = comment(5, header);
        instruction.created_at = "2026-11-11T09:45:00Z".parse().unwrap();
        // Storage order must not replace timestamp ordering.
        let comments = vec![instruction, brief];
        let prompt = assemble(&item_plan(), None, &comments, None);
        assert!(prompt.starts_with("ADVISOR RULING ("), "{prompt}");
        let brief_at = prompt.find("ADVISOR BRIEF (").unwrap();
        assert!(prompt[..brief_at].contains(header), "{prompt}");
        assert!(prompt[..brief_at].contains("binding"), "{prompt}");
        assert!(
            prompt[brief_at..].contains("EARLIER DIRECTION, superseded"),
            "{prompt}"
        );
        assert!(!prompt[brief_at..].contains("binding"), "{prompt}");

        let control = assemble(&item_plan(), None, &comments[1..], None);
        assert!(control.starts_with("ADVISOR BRIEF ("), "{control}");
    }
    assert!(!crate::queue_cmd::is_ruling_comment(
        "see the advisor signoff above"
    ));
    assert!(!crate::queue_cmd::is_ruling_comment(
        "Implementation complete\nADVISOR AMENDMENT"
    ));
}

#[test]
fn brief_comments_are_advisor_direction() {
    assert!(is_brief_comment(
        "ADVISOR BRIEF 13:10 (merge-only, retry): PR-3169 CONFLICTS with main"
    ));
    assert!(is_brief_comment("**Rework brief:** merge main"));
    assert!(!is_brief_comment("see the advisor brief above"));
    assert!(is_brief_comment("## ADVISOR BRIEF\nmerge"));
    assert!(!is_brief_comment("Advisor ruling: keep it"));
    assert!(!is_brief_comment("Returned from NeedsAttention"));
    // The header the advisor actually writes, plain / H2 / bold, any case.
    assert!(is_brief_comment(REWORK_BRIEF));
    assert!(is_brief_comment(&format!("## {REWORK_BRIEF}")));
    assert!(is_brief_comment(
        "**Advisor Rework Brief round 2**\nmerge main"
    ));
    assert!(is_brief_comment("advisor rework brief round 1: rebase"));
}

/// The exact header the advisor writes on a relaunched lane.
const REWORK_BRIEF: &str =
    "ADVISOR REWORK BRIEF round 6 (21:10), PR-3177. FIRST TASK: git merge origin/main, resolve, push";

/// Acceptance (1), real-world header: an `ADVISOR REWORK BRIEF round N`
/// written after the verdict leads and supersedes it, end to end.
#[test]
fn advisor_rework_brief_header_supersedes_the_older_verdict_end_to_end() {
    let _g = no_gate();
    let plan = item_plan();
    for header in [
        REWORK_BRIEF.to_string(),
        format!("## {REWORK_BRIEF}"),
        format!("**{REWORK_BRIEF}**"),
    ] {
        let comments = vec![comment(90, FINDINGS), comment(10, &header)];
        let prompt = assemble(&plan, Some(FINDINGS), &comments, None);
        assert!(
            prompt.starts_with("ADVISOR BRIEF ("),
            "the rework brief leads: {prompt}"
        );
        assert!(prompt.contains("FIRST TASK: git merge origin/main"));
        assert!(prompt.contains("SUPERSEDED CONTEXT"), "{prompt}");
        assert!(
            !prompt.contains("AUTHORITATIVE TASK"),
            "the stale verdict is not the task: {prompt}"
        );
    }
}

/// Acceptance (1), end to end: the brief leads, the findings are relabelled
/// superseded context, and the authoritative round is gone.
#[test]
fn newer_brief_leads_and_supersedes_the_older_verdict_end_to_end() {
    let _g = no_gate();
    let comments = vec![
        comment(120, "Advisor ruling: config-only change"),
        comment(90, FINDINGS),
        comment(
            10,
            "ADVISOR BRIEF 13:10 (merge-only, retry): git merge origin/main, resolve, push",
        ),
    ];
    let plan = item_plan();
    let prompt = assemble(&plan, Some(FINDINGS), &comments, None);
    assert!(
        prompt.starts_with("ADVISOR BRIEF ("),
        "first task is the brief: {prompt}"
    );
    assert!(prompt.contains("This is your task"));
    let brief_at = prompt.find("merge-only").unwrap();
    let ctx_at = prompt
        .find("SUPERSEDED CONTEXT")
        .expect("findings labelled superseded");
    assert!(brief_at < ctx_at);
    assert!(prompt[ctx_at..].contains("run the bwrap tests"));
    assert_eq!(
        prompt.matches("run the bwrap tests").count(),
        1,
        "the findings appear once, as superseded context: {prompt}"
    );
    assert!(
        !prompt.contains("AUTHORITATIVE TASK"),
        "the superseded verdict is not the authoritative round: {prompt}"
    );
    assert!(prompt.ends_with(
        include_str!("../../../aida-core/templates/dispatch/code-navigation.md").trim()
    ));

    // Control: without the brief the same inputs DO produce the
    // authoritative round, so the assertion above is not vacuous.
    let control = assemble(&plan, Some(FINDINGS), &comments[..2], None);
    assert!(control.contains("ITEMS STILL OPEN (AUTHORITATIVE TASK)"));
    assert!(!control.contains("SUPERSEDED CONTEXT"));
}

/// Finding 1: verdict T0 -> brief T1 -> ruling T2. The newer ruling must not
/// hide the post-verdict brief; both are shown, with the ruling leading and
/// the brief labelled superseded. The brief still supersedes the verdict.
// trace:BUG-2489 | ai:codex
#[test]
fn ruling_after_a_post_verdict_brief_leads_without_hiding_it() {
    let _g = no_gate();
    let comments = vec![
        comment(90, FINDINGS),
        comment(30, "ADVISOR BRIEF (merge-only): merge main and push"),
        comment(5, "Advisor ruling: keep the config-only scope"),
    ];
    let direction = resolve_direction(&comments, Some(FINDINGS));
    assert!(direction.supersedes_verdict());
    assert!(direction.ruling.is_some());

    let prompt = assemble(&item_plan(), Some(FINDINGS), &comments, None);
    assert!(prompt.starts_with("ADVISOR RULING ("), "{prompt}");
    let brief_at = prompt.find("ADVISOR BRIEF (").unwrap();
    let ruling_at = prompt.find("ADVISOR RULING (").expect("ruling shown");
    assert!(ruling_at < brief_at);
    assert!(prompt[brief_at..].contains("EARLIER DIRECTION, superseded"));
    assert!(!prompt[brief_at..].contains("This is your task"));
    assert!(prompt.contains("keep the config-only scope"));
    assert!(prompt.contains("SUPERSEDED CONTEXT"));
    assert!(!prompt.contains("AUTHORITATIVE TASK"));
}

/// Advisor direction is ordered by creation time, including nested replies,
/// regardless of storage order. Only the newest comment gets binding wording.
// trace:BUG-2489 | ai:codex
#[test]
fn newest_advisor_direction_is_binding_and_older_direction_is_background() {
    let _g = no_gate();
    for (newest, older, newest_label, older_label) in [
        (
            "ADVISOR BRIEF: NEXT = S5",
            "Advisor ruling: fix exactly two CI gates, nothing else",
            "ADVISOR BRIEF (",
            "ADVISOR RULING (",
        ),
        (
            "Advisor ruling: NEXT = S5",
            "ADVISOR BRIEF: fix exactly two CI gates, nothing else",
            "ADVISOR RULING (",
            "ADVISOR BRIEF (",
        ),
    ] {
        let mut parent = comment(120, "Earlier discussion");
        parent.replies.push(comment(5, newest));
        let comments = vec![parent, comment(60, older)];
        let prompt = assemble(&item_plan(), None, &comments, None);
        assert!(prompt.starts_with(newest_label), "{prompt}");
        let older_at = prompt.find(older_label).expect("older direction retained");
        assert!(prompt[..older_at].contains("binding"), "{prompt}");
        assert!(
            prompt[older_at..]
                .contains("EARLIER DIRECTION, superseded by the newer advisor direction above"),
            "{prompt}"
        );
        assert!(!prompt[older_at..].contains("binding"), "{prompt}");
        assert!(!prompt[older_at..].contains(" wins"), "{prompt}");
        assert_eq!(prompt.matches(newest).count(), 1, "{prompt}");
        assert_eq!(prompt.matches(older).count(), 1, "{prompt}");
    }
}

/// A newer brief does not revive an older ruling when the verdict remains
/// authoritative over that brief.
// trace:BUG-2489 | ai:codex
#[test]
fn pre_verdict_brief_keeps_older_ruling_as_background() {
    let _g = no_gate();
    let comments = vec![
        comment(90, "Advisor ruling: obsolete scope"),
        comment(60, "ADVISOR BRIEF: earlier plan"),
        comment(5, FINDINGS),
    ];
    let prompt = assemble(&item_plan(), Some(FINDINGS), &comments, None);
    let findings_at = prompt
        .find("ITEMS STILL OPEN (AUTHORITATIVE TASK)")
        .unwrap();
    let brief_at = prompt.find("ADVISOR BRIEF (").unwrap();
    let ruling_at = prompt.find("ADVISOR RULING (").unwrap();
    assert!(findings_at < brief_at && brief_at < ruling_at, "{prompt}");
    assert!(prompt[brief_at..].contains("the findings win"), "{prompt}");
    assert!(
        prompt[ruling_at..].contains("EARLIER DIRECTION, superseded"),
        "{prompt}"
    );
    assert!(!prompt.contains("binding"), "{prompt}");
    assert!(!prompt.contains("SUPERSEDED CONTEXT"), "{prompt}");
}

/// Finding 2: a brief OLDER than the last verdict must not override it. It
/// is shown as context that defers to the findings, which stay the task.
#[test]
fn brief_older_than_the_verdict_defers_to_the_findings() {
    let _g = no_gate();
    let comments = vec![
        comment(60, "ADVISOR BRIEF (merge-only): just merge main"),
        comment(5, FINDINGS),
    ];
    let direction = resolve_direction(&comments, Some(FINDINGS));
    assert!(!direction.supersedes_verdict());
    assert_eq!(
        direction.brief.map(|(_, s)| s),
        Some(BriefStanding::PredatesVerdict)
    );

    let prompt = assemble(&item_plan(), Some(FINDINGS), &comments, None);
    assert!(prompt.contains("ITEMS STILL OPEN (AUTHORITATIVE TASK)"));
    assert!(!prompt.contains("SUPERSEDED CONTEXT"));
    assert!(!prompt.contains("This is your task"));
    assert!(
        !prompt.contains("the brief wins") && !prompt.contains("the ruling wins"),
        "a stale brief carries no binding wording: {prompt}"
    );
    let brief_line = prompt
        .lines()
        .find(|l| l.starts_with("ADVISOR BRIEF ("))
        .expect("brief shown as context");
    assert!(brief_line.contains("OLDER CONTEXT"));
    assert!(brief_line.contains("the findings win"));
    let task_at = prompt
        .find("ITEMS STILL OPEN (AUTHORITATIVE TASK)")
        .unwrap();
    let older_at = prompt.find("OLDER CONTEXT").unwrap();
    assert!(
        task_at < older_at,
        "the findings come first; the stale brief is background below them: {prompt}"
    );
    assert!(prompt.ends_with(
        include_str!("../../../aida-core/templates/dispatch/code-navigation.md").trim()
    ));
}

/// Brief item 3(d), end to end: findings with no verdict time at all stay
/// the authoritative task, and any brief is older context below them.
#[test]
fn untimed_findings_stay_authoritative_over_a_brief_end_to_end() {
    let _g = no_gate();
    let comments = vec![comment(1, "ADVISOR BRIEF (merge-only): just merge main")];
    let prompt = assemble(&item_plan(), Some(FINDINGS), &comments, None);
    let task_at = prompt
        .find("ITEMS STILL OPEN (AUTHORITATIVE TASK)")
        .unwrap_or_else(|| panic!("findings stay the task: {prompt}"));
    assert!(!prompt.contains("SUPERSEDED CONTEXT"), "{prompt}");
    assert!(!prompt.contains("This is your task"), "{prompt}");
    let older_at = prompt
        .find("OLDER CONTEXT")
        .unwrap_or_else(|| panic!("brief labelled older context: {prompt}"));
    assert!(
        task_at < older_at,
        "brief sits below the findings: {prompt}"
    );
    assert!(prompt.ends_with(
        include_str!("../../../aida-core/templates/dispatch/code-navigation.md").trim()
    ));
}

/// Round 3, finding 1, the real-world order: verdict recorded at T0, the
/// advisor posts `ADVISOR REWORK BRIEF round N` at T1, then `aida queue
/// rework` posts the findings comment at T2. The cut-off is the block's
/// `Recorded:` time, not the later findings comment, so the brief leads.
#[test]
fn brief_between_recorded_verdict_and_queue_rework_comment_leads() {
    let _g = no_gate();
    let recorded_at = Utc::now() - chrono::Duration::minutes(30);
    let findings = format!(
        "REVIEW FINDINGS TO ADDRESS (PR #3177):\nVerdict: CHANGES REQUESTED\n\
         Recorded: {}\n- run the bwrap tests",
        recorded_at.to_rfc3339()
    );
    let comments = vec![comment(20, REWORK_BRIEF), comment(10, &findings)];
    let prompt = assemble(&item_plan(), Some(findings.as_str()), &comments, None);
    assert!(
        prompt.starts_with("ADVISOR BRIEF ("),
        "the brief written after the recorded verdict leads: {prompt}"
    );
    assert!(prompt.contains("SUPERSEDED CONTEXT"), "{prompt}");
    assert!(
        !prompt.contains("AUTHORITATIVE TASK"),
        "the recorded verdict predates the brief: {prompt}"
    );

    // Older-brief behaviour holds: a brief before `Recorded:` still defers.
    let older = vec![comment(40, REWORK_BRIEF), comment(10, &findings)];
    let prompt = assemble(&item_plan(), Some(findings.as_str()), &older, None);
    assert!(
        prompt.contains("ITEMS STILL OPEN (AUTHORITATIVE TASK)"),
        "{prompt}"
    );
    assert!(prompt.contains("OLDER CONTEXT"), "{prompt}");
    assert!(!prompt.contains("SUPERSEDED CONTEXT"), "{prompt}");
}

// trace:BUG-2509 | ai:codex
#[test]
fn remote_lane_without_ledger_uses_durable_findings_and_recorded_time() {
    let _g = no_gate();
    let recorded_at = Utc::now() - chrono::Duration::minutes(30);
    let findings = format!(
        "REVIEW FINDINGS TO ADDRESS (PR #3177):\nRecorded: {}\n- fix remote pickup",
        recorded_at.to_rfc3339()
    );
    // The hand-off is posted after both briefs. Its Recorded time, rather
    // than its creation time, separates stale direction from current direction.
    for (brief_age, standing) in [
        (60, BriefStanding::PredatesVerdict),
        (20, BriefStanding::SupersedesVerdict),
    ] {
        let mut parent = comment(120, "Review discussion");
        parent.replies.push(comment(5, &findings));
        let comments = vec![comment(brief_age, REWORK_BRIEF), parent];
        let direction = resolve_direction(&comments, None);
        assert_eq!(direction.brief.map(|(_, s)| s), Some(standing));
        let prompt = assemble(&item_plan(), None, &comments, None);
        assert_eq!(prompt.matches("fix remote pickup").count(), 1, "{prompt}");
        assert!(!prompt.contains("binding;"), "{prompt}");
        if standing == BriefStanding::PredatesVerdict {
            assert!(
                prompt.contains("ITEMS STILL OPEN (AUTHORITATIVE TASK)"),
                "{prompt}"
            );
            assert!(prompt.contains("OLDER CONTEXT"), "{prompt}");
            assert!(!prompt.contains("SUPERSEDED CONTEXT"), "{prompt}");
        } else {
            assert!(prompt.starts_with("ADVISOR BRIEF ("), "{prompt}");
            assert!(prompt.contains("SUPERSEDED CONTEXT"), "{prompt}");
        }
    }
}

// trace:BUG-2509 | ai:codex
#[test]
fn remote_lane_untimed_findings_use_comment_time_and_ignore_quoted_markers() {
    let comments = vec![comment(60, REWORK_BRIEF), comment(5, FINDINGS)];
    assert_eq!(
        resolve_direction(&comments, None).brief.map(|(_, s)| s),
        Some(BriefStanding::PredatesVerdict)
    );
    let discussion = vec![
        comment(60, REWORK_BRIEF),
        comment(5, &format!("Discussion quoting: {FINDINGS}")),
    ];
    assert_eq!(
        resolve_direction(&discussion, None).brief.map(|(_, s)| s),
        Some(BriefStanding::Binding)
    );
}

#[test]
fn verdict_time_comes_from_the_recorded_line_or_comments() {
    let brief = vec![comment(60, "ADVISOR BRIEF: merge main")];
    // The live block's own `Recorded:` time counts even with no comment.
    let recorded = format!(
        "REVIEW FINDINGS TO ADDRESS (PR #1):\nRecorded: {}",
        Utc::now().to_rfc3339()
    );
    assert!(!resolve_direction(&brief, Some(recorded.as_str())).supersedes_verdict());
    // No verdict time at all: the findings stay authoritative.
    let untimed = "REVIEW FINDINGS TO ADDRESS (PR #1):\nVerdict: request-changes";
    let d = resolve_direction(&brief, Some(untimed));
    assert_eq!(
        d.brief.map(|(_, s)| s),
        Some(BriefStanding::PredatesVerdict)
    );
    // A ruling never supersedes a verdict; only a brief does.
    let ruling = vec![comment(90, untimed), comment(1, "Advisor ruling: widen")];
    assert!(!resolve_direction(&ruling, Some(untimed)).supersedes_verdict());
    // No open findings: the brief is binding direction.
    let d = resolve_direction(&brief, None);
    assert_eq!(d.brief.map(|(_, s)| s), Some(BriefStanding::Binding));
}

#[test]
fn conflicting_pr_adds_resolve_conflicts_first() {
    let _g = no_gate();
    let conflict = MainConflict {
        pr: 3169,
        base: "main".to_string(),
        files: vec!["aida-cli-lib/src/session_end.rs".to_string()],
    };
    let comments = vec![comment(1, "ADVISOR BRIEF: merge main")];
    let prompt = assemble(&item_plan(), None, &comments, Some(&conflict));
    assert!(prompt.starts_with("FIRST TASK — resolve conflicts with main first"));
    assert!(prompt.contains("PR #3169"));
    assert!(prompt.contains("session_end.rs"));
    assert!(prompt.contains("git merge origin/main"));
    assert!(prompt.find("ADVISOR BRIEF").unwrap() > prompt.find("FIRST TASK").unwrap());
    assert!(prompt.ends_with(
        include_str!("../../../aida-core/templates/dispatch/code-navigation.md").trim()
    ));

    // No conflict or direction: keep the skill invocation first.
    // trace:STORY-2630 | ai:codex
    assert_eq!(
        assemble(&item_plan(), None, &[], None),
        format!(
            "/aida-pickup BUG-051\n\n{}",
            include_str!("../../../aida-core/templates/dispatch/code-navigation.md").trim()
        )
    );
}

#[test]
fn agent_gates_get_the_prompt_unchanged() {
    let _g = crate::test_env::EnvVarsGuard::apply(&[("AIDA_AGENT_GATE_NAME", Some("security"))]);
    let conflict = MainConflict {
        pr: 1,
        base: "main".to_string(),
        files: vec![],
    };
    assert_eq!(
        lead_rework_prompt(
            "p".to_string(),
            &AdvisorDirection::default(),
            None,
            Some(&conflict),
            &mut Default::default(),
        ),
        "p"
    );
}

fn git(dir: &std::path::Path, args: &[&str]) {
    let out = crate::test_git::git_command()
        .arg("-C")
        .arg(dir)
        .args([
            "-c",
            "user.name=t",
            "-c",
            "user.email=t@example.test",
            "-c",
            "commit.gpgsign=false",
        ])
        .args(args)
        .output()
        .expect("git runs");
    assert!(
        out.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

fn rev_parse(dir: &std::path::Path, rev: &str) -> String {
    let out = crate::test_git::git_command()
        .arg("-C")
        .arg(dir)
        .args(["rev-parse", "--verify", rev])
        .output()
        .expect("git runs");
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

fn commit_file(dir: &std::path::Path, content: &str, msg: &str) {
    std::fs::write(dir.join("f.txt"), content).unwrap();
    git(dir, &["add", "f.txt"]);
    git(dir, &["commit", "-q", "-m", msg]);
}

/// Acceptance (2), through git: a clean PR branch forecasts `None`; after
/// origin's main gains a conflicting commit (seen only via the fetch), the
/// forecast names the conflicting file.
#[test]
fn detect_main_conflict_forecasts_through_fetch_and_merge_tree() {
    let tmp = tempfile::tempdir().unwrap();
    let origin = tmp.path().join("origin");
    std::fs::create_dir(&origin).unwrap();
    git(&origin, &["init", "-q", "-b", "main"]);
    commit_file(&origin, "base\n", "base");
    git(&origin, &["checkout", "-q", "-b", "pr-branch"]);
    commit_file(&origin, "pr change\n", "pr");
    git(&origin, &["checkout", "-q", "main"]);

    let clone = tmp.path().join("clone");
    let out = crate::test_git::git_command()
        // trace:TASK-73022632D35647CCA3858B18AC0723E3-092 | ai:codex
        .current_dir(tmp.path())
        .arg("clone")
        .arg("-q")
        .arg(&origin)
        .arg(&clone)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "clone: {}",
        String::from_utf8_lossy(&out.stderr)
    );

    // Each step asserts on its own, so a failure names the step: a refused
    // or failed git run otherwise surfaces only as a `None` forecast.
    assert_eq!(
        crate::worktree_gc::detect_default_branch_ref(&clone).as_deref(),
        Some("origin/main"),
        "default branch of the clone"
    );
    assert!(
        matches!(
            crate::worktree_gc::forecast_rebase_onto(&clone, "origin/main", "origin/pr-branch"),
            crate::integrate::RebaseForecast::Clean
        ),
        "merge-tree forecast before main moves"
    );
    assert_eq!(
        detect_base_conflict(&clone, 7, "pr-branch", "origin/main"),
        None
    );

    // main moves on origin only; the clone learns of it through the fetch.
    commit_file(&origin, "main change\n", "main");
    let conflict = detect_base_conflict(&clone, 7, "pr-branch", "origin/main");
    assert_eq!(
        rev_parse(&clone, "origin/main"),
        rev_parse(&origin, "main"),
        "the forecast's fetch updated origin/main in the clone"
    );
    let conflict = conflict.expect("conflict forecast");
    assert_eq!(conflict.pr, 7);
    assert_eq!(conflict.base, "main");
    assert_eq!(conflict.files, vec!["f.txt".to_string()]);

    // Round 3, finding 3: the fetch fails, so the stale refs (which still
    // conflict) are not trusted and the forecast is skipped.
    let gone = tmp.path().join("gone");
    git(
        &clone,
        &["remote", "set-url", "origin", gone.to_str().unwrap()],
    );
    assert!(
        matches!(
            crate::worktree_gc::forecast_rebase_onto(&clone, "origin/main", "origin/pr-branch"),
            crate::integrate::RebaseForecast::Conflict(_)
        ),
        "the stale refs alone would still forecast a conflict"
    );
    assert_eq!(
        detect_base_conflict(&clone, 7, "pr-branch", "origin/main"),
        None
    );
}

// trace:BUG-2509 | ai:codex
#[test]
fn newer_local_approval_does_not_replay_durable_refusal_in_pickup() {
    use crate::gate::ledger::{store, ChangeKey, EventBody, GateEvent};
    let _env = crate::test_env::EnvVarsGuard::apply(&[
        ("AIDA_AGENT_GATE_NAME", None),
        ("AIDA_CONTAINED", None),
    ]);
    let root = tempfile::tempdir().unwrap();
    let comments = vec![comment(60, REWORK_BRIEF), comment(30, FINDINGS)];
    let plan = item_plan();
    let render = || {
        let review = crate::queue_cmd::resolve_rework_review(
            root.path(),
            "BUG-051",
            "BUG-051",
            Some("PR-3291"),
        )
        .unwrap();
        pickup_prompt_text(&PickupInputs {
            plan: &plan,
            role: "implementer",
            plan_only: false,
            guided: false,
            review_findings: review.as_deref(),
            selected_change: None,
            change_state: &|_| Some(crate::forge::ChangeState::Open),
            spec_comments: &comments,
            spec: None,
            conflict: None,
            ci_failures: None,
            brief_leads: false,
        })
    };
    // With no ledger, the durable refusal remains authoritative.
    assert!(render().contains("ITEMS STILL OPEN (AUTHORITATIVE TASK)"));
    for (kind, age, findings) in [
        ("request_changes", 30, vec!["run the bwrap tests"]),
        ("unknown", 10, vec![]),
        ("approved", 5, vec![]),
    ] {
        let record = serde_json::json!({
            "verdict": kind,
            "reviewed_sha": "34031ff4a06c1d24c08846619f87aaa66b31dec7",
            "recorded_by": "claude-reviewer",
            "recorded_at": (Utc::now() - chrono::Duration::minutes(age)).to_rfc3339(),
            "findings": findings,
        })
        .as_object()
        .unwrap()
        .clone();
        let key = ChangeKey::pr(3291);
        let mut event = GateEvent::new(key, EventBody::Verdict { record });
        event.head = Some("34031ff4a06c1d24c08846619f87aaa66b31dec7".into());
        store::append(root.path(), key, vec![event]).unwrap();
        let prompt = render();
        if kind != "approved" {
            assert!(
                prompt.contains("ITEMS STILL OPEN (AUTHORITATIVE TASK)"),
                "{prompt}"
            );
            assert!(prompt.contains("OLDER CONTEXT"), "{prompt}");
        } else {
            assert!(!prompt.contains("run the bwrap tests"), "{prompt}");
            assert!(!prompt.contains("ITEMS STILL OPEN"), "{prompt}");
            assert!(!prompt.contains("OLDER CONTEXT"), "{prompt}");
            assert!(prompt.contains("binding;"), "{prompt}");
        }
    }
}

// trace:BUG-2603 | ai:codex
#[test]
fn bug_2603_latest_timestamped_advisor_correction_leads_pickup() {
    let _g = no_gate();
    let mut old = comment(60, "Advisor ruling: implement the old approach");
    old.replies.push(comment(
        1,
        "ADVISOR 2026-11-15 14:48 MST: correction; use the new approach",
    ));
    let prompt = assemble(&item_plan(), None, &[old], None);
    assert!(prompt.contains("14:48 MST: correction"), "{prompt}");
    assert!(
        prompt.find("14:48 MST: correction").unwrap()
            < prompt.find("implement the old approach").unwrap()
    );
    assert!(!is_brief_comment("Advisory information"));
}

#[test]
fn bug_2891_durable_findings_follow_the_named_change() {
    use ChangeState::{Closed, Merged, Open};
    let _env = no_gate();
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("brief.md");
    std::fs::write(&path, "Implement the new slice").unwrap();
    let brief = crate::brief::PickupBrief::read_explicit(&path, "BUG-051", "BUG-051").unwrap();
    let plan = item_plan();
    let render = |plan: &QueueWorkPlan,
                  comments: &[aida_core::Comment],
                  selected,
                  observe: &dyn Fn(ChangeKey) -> Option<ChangeState>| {
        pickup_prompt_text(&PickupInputs {
            plan,
            role: "implementer",
            plan_only: false,
            guided: false,
            review_findings: ReviewResult::Unavailable,
            selected_change: selected,
            change_state: observe,
            spec_comments: comments,
            spec: None,
            conflict: None,
            ci_failures: None,
            brief_leads: false,
        })
    };
    let pr = ChangeKey::pr(3169);
    let signoff = comment(5, "ADVISOR SIGNOFF: proceed with the new slice");
    for (header, state) in [
        ("PR #3169", Some(Merged)),
        ("PR #3169", Some(Closed)),
        ("PR #3169", None),
        ("MR #3169", Some(Merged)),
    ] {
        let comments = [
            comment(30, &FINDINGS.replace("PR #3169", header)),
            signoff.clone(),
        ];
        let mut prompt = render(&plan, &comments, None, &|_| state);
        crate::brief::lead_with_pickup_briefs(&mut prompt, "", std::slice::from_ref(&brief));
        assert!(
            !prompt.contains("AUTHORITATIVE TASK") && !prompt.contains("previous round's commit"),
            "{prompt}"
        );
        assert!(prompt.contains(&format!("Findings from {header} are history")));
        assert_eq!(prompt.contains("state could not be read"), state.is_none());
        assert!(prompt.contains("ADVISOR SIGNOFF") && prompt.contains("Implement the new slice"));
    }
    let current = comment(30, FINDINGS);
    let comments = std::slice::from_ref(&current);
    let task = "AUTHORITATIVE TASK";
    let other = ChangeKey::pr(42);
    assert!(render(&plan, comments, Some(pr), &|_| None).contains(task));
    assert!(render(&plan, comments, Some(other), &|_| Some(Open)).contains(task));
    let spec = comment(30, &FINDINGS.replace("PR #3169", "BUG-051"));
    assert!(render(&plan, &[spec], None, &|_| unreachable!()).contains(task));
    // An older refusal that is not history still counts as a round.
    let mut earlier = comment(40, &FINDINGS.replace("PR #3169", "BUG-051"));
    let both = [earlier.clone(), current.clone()];
    assert!(render(&plan, &both, None, &|_| Some(Open)).contains("ROUND 3"));
    earlier.content = FINDINGS.replace("3169", "42");
    let both = [earlier, current.clone()];
    assert!(render(&plan, &both, None, &|_| Some(Open)).contains("ROUND 3"));
    let newer = comment(10, &FINDINGS.replace("3169", "42"));
    let prompt = render(&plan, &[current, newer.clone(), newer], None, &|key| {
        Some(if key == pr { Open } else { Merged })
    });
    assert!(prompt.contains("ROUND 2") && prompt.contains(FINDINGS));
    assert_eq!(prompt.matches("PR #42 are history").count(), 1);
}

/// The prompt a launch delivers, as `handle_queue_work` puts it together.
// trace:BUG-2918 | ai:claude
fn deliver(
    findings: Option<&str>,
    comments: &[aida_core::Comment],
    conflict: &str,
    brief: Option<&str>,
    vendor: HeadlessVendor,
) -> String {
    let dir = tempfile::tempdir().unwrap();
    let briefs: Vec<_> = brief
        .map(|text| {
            let path = dir.path().join("brief.md");
            std::fs::write(&path, text).unwrap();
            crate::brief::PickupBrief::read_explicit(&path, "BUG-051", "BUG-051").unwrap()
        })
        .into_iter()
        .collect();
    let mut prompt = assemble_led(&item_plan(), findings, comments, None, !briefs.is_empty());
    if !briefs.is_empty() {
        prompt = crate::vendors::headless::expand_invocation(vendor, prompt);
    }
    crate::brief::lead_with_pickup_briefs(&mut prompt, conflict, &briefs);
    prompt
}

fn assert_brief_file_leads_over(later: &str) {
    let _g = no_gate();
    let comments = [
        comment(90, "ADVISOR BRIEF: an even older plan"),
        comment(60, FINDINGS),
        comment(1, later),
    ];
    let text = "Do slice S2b.";
    let vendor = HeadlessVendor::Claude;
    let prompt = deliver(Some(FINDINGS), &comments, "", Some(text), vendor);
    assert!(prompt.starts_with("PICKUP BRIEF — "), "{prompt}");
    for once in [text, "binding", later] {
        assert_eq!(prompt.matches(once).count(), 1, "{once}: {prompt}");
    }
    let lower = prompt.to_lowercase();
    for absent in ["superseded", "earlier", "authoritative", "even older"] {
        assert!(!lower.contains(absent), "{absent}: {prompt}");
    }
    let at = |needle: &str| prompt.find(needle).expect(needle);
    let heading = at("OTHER DIRECTION ON THE SPEC");
    assert!(at(text) < at("/aida-pickup BUG-051") && at(text) < heading);
    assert!(heading < at(later) && heading < at("run the bwrap tests"));
    // Each background item carries its own date.
    for c in &comments[1..] {
        let date = c.created_at.format("(%Y-%m-%d %H:%M UTC").to_string();
        assert!(prompt[heading..].contains(&date), "{date}: {prompt}");
    }
}

// trace:BUG-2918 | ai:claude
#[test]
fn bug_2918_brief_file_leads_over_a_later_ruling() {
    assert_brief_file_leads_over("Advisor ruling: work the old direction");
}

// trace:BUG-2918 | ai:claude
#[test]
fn bug_2918_brief_file_leads_over_a_later_deferred_finding() {
    assert_brief_file_leads_over("Advisor: deferred finding, work the old direction");
}

// trace:BUG-2918 | ai:claude
#[test]
fn bug_2918_conflict_precedes_the_brief_and_no_brief_changes_nothing() {
    use HeadlessVendor::Claude;
    let _g = no_gate();
    let task = "\n\nFIRST TASK — resolve the host-staged merge";
    let prompt = deliver(None, &[], task, Some("Do slice S2b."), Claude);
    assert!(prompt.starts_with("FIRST TASK — resolve the host-staged merge\n\nPICKUP BRIEF — "));
    assert!(!prompt.contains("OTHER DIRECTION"), "{prompt}");

    let body = format!(
        "/aida-pickup BUG-051\n\n{}",
        include_str!("../../../aida-core/templates/dispatch/code-navigation.md").trim()
    );
    assert_eq!(
        deliver(None, &[], task, None, Claude),
        format!("{body}{task}")
    );
    for (text, label, noun) in [
        ("Advisor ruling: keep it", "ADVISOR RULING", "ruling"),
        ("ADVISOR BRIEF: merge main", "ADVISOR BRIEF", "brief"),
    ] {
        let c = comment(5, text);
        let date = c.created_at.format("%Y-%m-%d %H:%M UTC");
        let expected = format!(
            "{label} ({date} by advisor) — binding; where it differs from the spec \
             description, the {noun} wins:\n{text}\n\n{body}"
        );
        assert_eq!(deliver(None, &[c], "", None, Claude), expected);
    }
}

/// Codex expands only a leading slash command: the brief must not cost the
/// lane its pickup workflow.
// trace:BUG-2918 | ai:claude
#[test]
fn bug_2918_codex_keeps_the_pickup_workflow_below_the_brief() {
    let _g = no_gate();
    let prompt = deliver(None, &[], "", Some("Do slice S2b."), HeadlessVendor::Codex);
    assert!(prompt.starts_with("PICKUP BRIEF — "), "{prompt}");
    let workflow = prompt.find("Pick Up Next Queued Item").expect("workflow");
    assert!(prompt.find("Do slice S2b.").unwrap() < workflow, "{prompt}");
}

fn task_home_2188_s2_format(
    description: &str,
    findings: Option<&str>,
    comments: &[aida_core::Comment],
) -> String {
    let mut spec = aida_core::Requirement::new("pickup fixture".into(), description.into());
    spec.spec_id = Some("TASK-2188".into());
    let (mut prompt, cuts) = assemble_pickup_prompt(&PickupInputs {
        plan: &item_plan(),
        role: "implementer",
        plan_only: false,
        guided: false,
        review_findings: findings.map_or(ReviewResult::Unavailable, ReviewResult::Available),
        selected_change: None,
        change_state: &|_| None,
        spec_comments: comments,
        spec: Some(&spec),
        conflict: None,
        ci_failures: None,
        brief_leads: false,
    });
    cuts.unwrap().finish(&mut prompt).unwrap();
    prompt
}

// trace:TASK-HOME-2188.AC1 | ai:codex
#[test]
fn task_home_2188_s2_description_and_direction_bounds() {
    let _env = no_gate();
    let description = "🧪".repeat(8000);
    let direction = format!(
        "ADVISOR RULING: {}",
        "é".repeat(4000 - "ADVISOR RULING: ".len())
    );
    for suffix in ["", "🧪beyond the inline limit"] {
        let prompt = task_home_2188_s2_format(
            &format!("{description}{suffix}"),
            None,
            &[
                comment(2, &format!("{direction}{suffix}")),
                comment(1, "ADVISOR BRIEF: keep the ruling as context"),
            ],
        );
        assert!(prompt.starts_with(&format!("SPEC DESCRIPTION\n{description}\n")));
        assert!(prompt.contains(&format!("\n{direction}\n")));
        assert!(!prompt.contains("beyond the inline limit"));
        for note in [
            "[description truncated; run aida show TASK-2188]",
            "[direction truncated]",
        ] {
            assert_eq!(prompt.contains(note), !suffix.is_empty(), "{note}");
        }
    }
    let prompt = task_home_2188_s2_format("Context with no direction", None, &[]);
    assert!(
        prompt.starts_with("/aida-pickup BUG-051\n\nSPEC DESCRIPTION\nContext with no direction")
    );
}

// trace:TASK-HOME-2188.AC1 | ai:codex
#[test]
fn task_home_2188_s2_disposition_keeps_verdict_relative_standing() {
    let _env = no_gate();
    let disposition = "ADVISOR DISPOSITION: retry the merge only";
    for (age, supersedes) in [(10, true), (90, false)] {
        let comments = [comment(age, disposition), comment(60, FINDINGS)];
        let prompt = task_home_2188_s2_format("Spec context", Some(FINDINGS), &comments);
        let at = |needle: &str| {
            prompt
                .find(needle)
                .unwrap_or_else(|| panic!("{needle}: {prompt}"))
        };
        assert!(at("Spec context") < at(disposition));
        assert_eq!(at(disposition) < at("run the bwrap tests"), supersedes);
        assert_eq!(prompt.contains("SUPERSEDED CONTEXT"), supersedes);
        assert_eq!(prompt.contains("OLDER CONTEXT"), !supersedes);
        assert_eq!(prompt.contains("AUTHORITATIVE TASK"), !supersedes);
    }
}

// trace:TASK-HOME-2188.AC1 | ai:codex
#[test]
fn task_home_2188_s2_rosterless_queue_delivers_stored_direction() {
    use aida_core::DatabaseBackend;

    let _env = no_gate();
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join(".aida-store");
    let backend = crate::test_env::home_fixture_backend(&root).unwrap();
    let storage = aida_core::Storage::new(&root);
    assert!(!dir.path().join("registry/team.toml").exists());
    assert!(!root.join("registry/team.toml").exists());

    let rulings = [
        "ADVISOR RULING: use the stored environment",
        "ADVISOR SIGNOFF: use the replacement environment",
    ];
    for (index, expected) in rulings.iter().enumerate() {
        let id = format!("TASK-{}", 2188 + index);
        let mut req =
            aida_core::Requirement::new("queue fixture".into(), "Stored spec text".into());
        req.spec_id = Some(id.clone());
        req.status = aida_core::RequirementStatus::Approved;
        // Newer first in storage to exercise timestamp selection.
        req.comments = (0..=index)
            .rev()
            .map(|i| comment(90 - 60 * i as i64, rulings[i]))
            .collect();
        let requirement_id = req.id;
        let mut store = aida_core::RequirementsStore::default();
        store.requirements.push(req);
        backend.save(&store).unwrap();
        storage
            .queue_add(aida_core::QueueEntry {
                user_id: "u".into(),
                requirement_id,
                position: 1,
                added_by: "u".into(),
                note: None,
                added_at: Utc::now(),
                for_role: Some("implementer".into()),
                for_scope: None,
                for_session: None,
                added_by_machine: None,
            })
            .unwrap();
        let plan = crate::queue_cmd::resolve_queue_work_plan(
            &storage,
            "u",
            Some(&id),
            None,
            true,
            true,
            false,
            Some("implementer"),
        )
        .unwrap();
        assert_eq!(plan.entries[0].queue.requirement_id, requirement_id);
        for (findings, brief_leads) in [
            (None, false),
            (Some(FINDINGS), false),
            (Some(FINDINGS), true),
        ] {
            let (mut prompt, cuts) = assemble_stored_pickup_prompt(
                &storage,
                PickupInputs {
                    plan: &plan,
                    role: "implementer",
                    plan_only: false,
                    guided: false,
                    review_findings: findings
                        .map_or(ReviewResult::Unavailable, ReviewResult::Available),
                    selected_change: None,
                    change_state: &|_| None,
                    spec_comments: &[],
                    spec: None,
                    conflict: None,
                    ci_failures: None,
                    brief_leads,
                },
            );
            cuts.unwrap().finish(&mut prompt).unwrap();
            let at = |needle: &str| {
                prompt
                    .find(needle)
                    .unwrap_or_else(|| panic!("{needle}: {prompt}"))
            };
            assert!(at("Stored spec text") < at(expected));
            assert_eq!(prompt.contains("OTHER DIRECTION ON THE SPEC"), brief_leads);
            assert_eq!(
                prompt.contains("AUTHORITATIVE TASK"),
                findings.is_some() && !brief_leads
            );
            assert_eq!(prompt.contains("— binding;"), !brief_leads);
            if index == 1 {
                assert!(!prompt.contains(rulings[0]), "{prompt}");
            }
        }
    }
}

// trace:TASK-4399 | ai:codex
#[test]
fn task_home_2188_s2_final_byte_budget_drops_description_then_history() {
    let _env = no_gate();
    let direction = [comment(1, "ADVISOR DISPOSITION: retry the merge only")];
    let findings = |body: &str| format!("{FINDINGS}\nRecorded: 2000-01-01T00:00:00Z\n{body}");
    let render = |description: &str, body: &str| {
        task_home_2188_s2_format(description, Some(&findings(body)), &direction)
    };
    let overhead = render("", "x").len() - 1;
    let bytes = PICKUP_PROMPT_BYTES - overhead;
    let at_limit = format!("{}{}", "🧪".repeat(bytes / 4), "x".repeat(bytes % 4));
    assert_eq!(render("", &at_limit).len(), PICKUP_PROMPT_BYTES);
    let prompt = render(&"🧪".repeat(8000), &at_limit);
    assert_eq!(prompt.len(), PICKUP_PROMPT_BYTES);
    assert!(prompt.contains(&at_limit));
    assert!(!prompt.contains("SPEC DESCRIPTION"));

    let prompt = render("short description", &format!("{at_limit}x"));
    assert!(prompt.len() <= PICKUP_PROMPT_BYTES);
    assert!(!prompt.contains("SPEC DESCRIPTION"));
    assert!(!prompt.contains("SUPERSEDED CONTEXT"));
    assert!(prompt.contains(&direction[0].content));
    assert!(prompt.contains("/aida-pickup BUG-051"));

    let ruling = [comment(1, "ADVISOR RULING: use the current environment")];
    let active = findings(&"🧪".repeat((106 * 1024) / 4));
    let prompt = task_home_2188_s2_format(&"🧪".repeat(8000), Some(&active), &ruling);
    assert!(prompt.len() <= PICKUP_PROMPT_BYTES);
    assert!(prompt.contains(&active));
    assert!(prompt.contains(&ruling[0].content));
    assert!(!prompt.contains("SPEC DESCRIPTION"));
}

// trace:TASK-4399 | ai:codex
#[test]
fn task_home_2188_s2_stored_nul_is_safe_in_argv() {
    let _env = no_gate();
    let comments = [comment(1, "ADVISOR RULING: before\0after")];
    let prompt = task_home_2188_s2_format("spec\0text", None, &comments);
    assert!(prompt.contains("spec?text"));
    assert!(prompt.contains("before?after"));
    assert!(std::ffi::CString::new(prompt).is_ok());
}

// trace:TASK-4399 | ai:codex
#[test]
fn task_home_2188_s2_long_binding_brief_and_disposition_are_whole() {
    let _env = no_gate();
    for heading in ["ADVISOR BRIEF", "ADVISOR DISPOSITION"] {
        let body = format!(
            "{heading}: {}\nFinal instruction: merge only.",
            "🧪".repeat(5000)
        );
        let findings = format!("{FINDINGS}\nRecorded: 2000-01-01T00:00:00Z");
        let prompt =
            task_home_2188_s2_format("Spec context", Some(&findings), &[comment(1, &body)]);
        assert!(prompt.contains(&body));
        assert!(prompt.contains("SUPERSEDED CONTEXT"));
        assert!(!prompt.contains("[direction truncated]"));
    }
}
