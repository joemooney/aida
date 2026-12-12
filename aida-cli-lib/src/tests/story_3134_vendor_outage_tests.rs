//! STORY-3134: a usage limit, read from the run's terminal structured event,
//! is recorded with its reset time and refuses launches until then.
// trace:STORY-3134 | ai:claude
use crate::session::HeadlessVendor::{self, Claude, Codex};
use crate::standalone_implementer::Outcome;
use crate::vendor_outage::{self, Outage};
use crate::vendors::usage_limit::{codex_reset_time, detect_log, note_failed_run};
use chrono::{DateTime, Duration, Local, TimeZone, Timelike, Utc};

const REJECTED: &str = r#"{"type":"rate_limit_event","rate_limit_info":{"status":"rejected","resetsAt":1795356000,"rateLimitType":"seven_day"}}"#;
const CLAUDE_FAILED: &str = r#"{"type":"result","is_error":true,"result":"limit"}"#;

/// Codex's real `turn.failed` usage-limit event, resetting at `at`.
fn codex_limit(at: &str) -> String {
    let msg = format!("You’ve hit your usage limit. Visit https://chatgpt.com/settings/usage to purchase more credits or try again at {at}.");
    serde_json::json!({"type": "turn.failed", "error": {"message": msg}}).to_string()
}

/// A reset two days out, as codex spells it, and the instant it names.
fn soon() -> (String, DateTime<Utc>) {
    let at = (Local::now() + Duration::days(2)).with_second(0).unwrap();
    let spelled = at.format("%b %-dth %I:%M %p").to_string();
    (spelled, at.with_nanosecond(0).unwrap().to_utc())
}

/// A local wall-clock time as UTC.
fn local(y: i32, m: u32, d: u32, h: u32, min: u32) -> DateTime<Utc> {
    Local.with_ymd_and_hms(y, m, d, h, min, 0).unwrap().to_utc()
}

fn write_log(dir: &std::path::Path, lines: &[&str]) -> std::path::PathBuf {
    let log = dir.join("run.jsonl");
    std::fs::write(&log, lines.join("\n") + "\n").unwrap();
    log
}

fn detect(vendor: HeadlessVendor, lines: &[&str]) -> Option<Outage> {
    let tmp = tempfile::tempdir().unwrap();
    detect_log(vendor, &write_log(tmp.path(), lines))
}

fn outage(vendor: &str, hours: i64) -> Outage {
    let until = Utc::now() + Duration::hours(hours);
    Outage::new(vendor, Some(until), "limit".into())
}

#[test]
fn ac1_codex_reset_time_resolves_the_next_occurrence_within_two_weeks() {
    let now = local(2026, 11, 26, 9, 41);
    let parse = |at: &str| codex_reset_time(&format!("try again at {at}."), now);
    let reset = Some(local(2026, 11, 29, 10, 41));
    assert_eq!(parse("Nov 29th 10:41 AM"), reset, "the real string");
    assert_eq!(parse("Nov 29, 2026 10:41 AM"), reset);
    assert_eq!(
        parse("Nov 29th, 2026 10:41 PM"),
        Some(local(2026, 11, 29, 22, 41))
    );
    let utc = Utc.with_ymd_and_hms(2026, 11, 29, 10, 41, 0).unwrap();
    assert_eq!(parse("Nov 29th 10:41 AM UTC"), Some(utc), "the stated zone");
    // Garbage, in the past, or more than 14 days away: the default hold.
    for at in [
        "soon-ish",
        "Nov 29, 2025 10:41 AM",
        "Dec 31st 10:41 AM",
        "Nov 26th 8:00 AM",
    ] {
        assert_eq!(parse(at), None, "{at}");
    }
    let new_year = codex_reset_time("try again at Jan 2nd 10:41 AM", local(2026, 12, 30, 9, 0));
    assert_eq!(new_year, Some(local(2027, 1, 2, 10, 41)));
}

#[test]
fn ac1_codex_usage_limit_is_typed_with_its_reset_time() {
    let (at, reset) = soon();
    let found = detect(Codex, &[r#"{"type":"thread.started"}"#, &codex_limit(&at)]).unwrap();
    assert_eq!((found.vendor.as_str(), found.until), ("codex", reset));
    assert!(found.until_known);
    // No parseable reset time: the default one-hour hold.
    let later = r#"{"type":"error","message":"You've hit your usage limit. Try again later."}"#;
    let found = detect(Codex, &[later]).unwrap();
    assert!(!found.until_known && found.until > Utc::now() + Duration::minutes(59));
}

#[test]
fn ac1_claude_rejection_before_a_failed_result_carries_resets_at() {
    let found = detect(Claude, &[REJECTED, CLAUDE_FAILED]).unwrap();
    assert_eq!(found.until, Utc.timestamp_opt(1795356000, 0).unwrap());
    assert!(detect(Claude, &[REJECTED]).is_some(), "terminal rejection");
    let allowed = r#"{"type":"rate_limit_event","rate_limit_info":{"status":"allowed"}}"#;
    assert_eq!(detect(Claude, &[REJECTED, allowed, CLAUDE_FAILED]), None);
    assert_eq!(detect(Claude, &[REJECTED, r#"{"type":"result"}"#]), None);
}

#[test]
fn ac1_free_text_earlier_matches_and_other_failures_are_not_an_outage() {
    let text = r#"{"type":"item.completed","item":{"text":"You've hit your usage limit"}}"#;
    let other = r#"{"type":"turn.failed","error":{"message":"stream disconnected"}}"#;
    let limit = codex_limit(&soon().0);
    let not_json = "not json: usage limit";
    for lines in [&[text][..], &[other], &[not_json], &[limit.as_str(), other]] {
        assert_eq!(detect(Codex, lines), None, "{lines:?}");
    }
    assert_eq!(detect(Claude, &[&limit]), None, "another vendor's shape");
}

#[test]
fn ac2_an_active_outage_refuses_launches_until_its_reset() {
    let tmp = tempfile::tempdir().unwrap();
    let main = tmp.path();
    vendor_outage::record(main, &outage("codex", 2)).unwrap();
    // The gate `queue work --no-human` runs before any lease exists.
    let err = crate::lane_host::preflight(main, "codex", false).unwrap_err();
    assert!(format!("{err:#}").contains("`codex` is unavailable until"));
    vendor_outage::refuse_launch(main, "claude").expect("another vendor still launches");
    // Past the reset the same record no longer refuses anything.
    vendor_outage::record(main, &outage("codex", -1)).unwrap();
    vendor_outage::refuse_launch(main, "codex").expect("reset passed");
    std::fs::write(main.join(".aida/vendor-outages/claude.json"), "{").unwrap();
    vendor_outage::refuse_launch(main, "claude").expect("an unreadable record never blocks");
}

// trace:STORY-3134 | ai:codex
#[test]
fn ac2_ac4_lane_preflight_checks_same_record_on_both_sides_of_reset() {
    if crate::test_env::run_path_isolated_test() {
        return;
    }
    let _env = crate::test_env::EnvVarsGuard::set(&[("AIDA_CONTAINED", "1")]);
    let tmp = tempfile::tempdir().unwrap();
    let reset = local(2026, 12, 5, 12, 0);
    let vendor = Codex.as_str();
    vendor_outage::record(
        tmp.path(),
        &Outage::new(vendor, Some(reset), "limit".into()),
    )
    .unwrap();
    let preflight = |vendor, now| crate::lane_host::preflight_at(tmp.path(), vendor, false, now);
    let before = reset - Duration::seconds(1);
    let after = reset + Duration::seconds(1);
    let refusal = preflight(vendor, before).unwrap_err().to_string();
    let until = reset.with_timezone(&Local).format("%Y-%m-%d %H:%M");
    assert!(refusal.contains(&format!("`{vendor}` is unavailable until {until}")));
    preflight(vendor, after).unwrap();
    for now in [before, after] {
        preflight(Claude.as_str(), now).unwrap();
    }
}

#[test]
fn ac2_a_lane_that_fails_on_a_usage_limit_records_it_and_says_so() {
    let tmp = tempfile::tempdir().unwrap();
    let (at, reset) = soon();
    let log = write_log(tmp.path(), &[&codex_limit(&at)]);
    let note = |success, outcome| {
        note_failed_run(tmp.path(), Codex, &log, "lane-7", success, &outcome, false)
    };
    let held = Outcome::Held { branch: "b".into() };
    let punted = Outcome::Punted { reason: "r".into() };
    for (success, outcome) in [(true, Outcome::NoPr), (false, held), (false, punted)] {
        assert_eq!(note(success, outcome), None, "no outage");
        assert!(vendor_outage::refuse_launch(tmp.path(), "codex").is_ok());
    }
    let message = note(false, Outcome::NoPr).unwrap();
    let until = reset.with_timezone(&Local).format("%Y-%m-%d %H:%M");
    let note = format!("agent usage limit: codex until {until}");
    assert!(message.starts_with(&note), "{message}");
    assert!(vendor_outage::refuse_launch(tmp.path(), "codex").is_err());
    let recorded = vendor_outage::active(tmp.path());
    assert_eq!(
        recorded[0].lane.as_deref(),
        Some("lane-7"),
        "its source lane"
    );
}

#[test]
fn s1b_doctor_lists_active_outages_with_reset_and_lane() {
    let tmp = tempfile::tempdir().unwrap();
    assert!(
        vendor_outage::doctor_findings(tmp.path()).is_empty(),
        "none"
    );
    let mut active = outage("codex", 2);
    active.lane = Some("lane-9".into());
    vendor_outage::record(tmp.path(), &active).unwrap();
    vendor_outage::record(tmp.path(), &outage("claude", -1)).unwrap();
    let found = vendor_outage::doctor_findings(tmp.path());
    assert_eq!(found.len(), 1, "an expired outage is not listed");
    let until = active.until.with_timezone(&Local).format("%Y-%m-%d %H:%M");
    let f = &found[0];
    assert_eq!(
        (f.category.as_str(), f.id.as_str()),
        ("vendor-outage", "codex")
    );
    assert!(f.summary.contains("lane lane-9") && f.summary.contains(&until.to_string()));
    assert!(f.action.contains("clears on its own"), "{}", f.action);
    // Check that `aida doctor` also dispatches the `usage-limit` alias.
    let store = aida_core::models::RequirementsStore::default();
    let proc = tmp.path().join("proc");
    let all = crate::doctor_root::collect_doctor_findings_at(
        tmp.path(),
        &store,
        Some("usage-limit"),
        &proc,
        None,
    )
    .unwrap();
    assert_eq!(all.len(), 1, "{all:?}");
}

#[test]
fn s1b_usage_limit_stop_releases_its_lease_only_when_nothing_is_uncommitted() {
    let ended = std::cell::Cell::new(0);
    let end = || {
        ended.set(ended.get() + 1);
        Ok(())
    };
    assert_eq!(
        vendor_outage::end_lane(Some(0), &end),
        (true, "lease released".into())
    );
    let (kept, note) = vendor_outage::end_lane(Some(2), &end);
    assert!(!kept && note.contains("2 uncommitted"), "{note}");
    assert!(
        !vendor_outage::end_lane(None, &end).0,
        "an unreadable seat keeps it"
    );
    assert_eq!(ended.get(), 1, "only the clean seat ran session end");
    let refused = || anyhow::bail!("holds 1 commit(s) that no remote has");
    let (kept, note) = vendor_outage::end_lane(Some(0), &refused);
    assert!(
        !kept && note.starts_with("cleanup warning: holds 1 commit"),
        "{note}"
    );
}

#[test]
fn s1b_every_usage_limit_exit_names_itself() {
    // The retained-merge early return and the ordinary failure share this.
    let note = outage("codex", 2).exit_note();
    assert!(
        note.starts_with("agent usage limit: codex until "),
        "{note}"
    );
    let detail = "a merge is still pending in the seat".to_string();
    let message = vendor_outage::exit_message(Some(&note), detail.clone());
    assert_eq!(message, format!("{note}; {detail}"));
    assert_eq!(vendor_outage::exit_message(None, detail.clone()), detail);
}

// Slice 3: `[agents] fallback_vendor`. trace:STORY-3134 | ai:claude
use std::cell::RefCell;
use vendor_outage::Effective;

/// A project with a hermetic home and, when given, a configured fallback.
fn project(fallback: Option<&str>) -> (tempfile::TempDir, crate::test_env::EnvVarsGuard) {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path().join("home");
    std::fs::create_dir_all(home.join(".aida")).unwrap();
    std::fs::create_dir_all(tmp.path().join(".aida")).unwrap();
    if let Some(f) = fallback {
        let body = format!("[agents]\nfallback_vendor = \"{f}\" # while out\n");
        std::fs::write(tmp.path().join(".aida/config.toml"), body).unwrap();
    }
    let home = home.to_str().unwrap().to_owned();
    let env = crate::test_env::EnvVarsGuard::apply(&[
        ("HOME", Some(&home)),
        ("AIDA_HOME", Some(&home)),
        ("AIDA_HEADLESS_VENDOR", None),
    ]);
    (tmp, env)
}

/// Collects the notices a pass would send.
fn sent() -> RefCell<Vec<String>> {
    RefCell::new(Vec::new())
}

fn push(notices: &RefCell<Vec<String>>) -> impl Fn(String) -> anyhow::Result<()> + '_ {
    move |body| {
        notices.borrow_mut().push(body);
        Ok(())
    }
}

fn record_until(root: &std::path::Path, vendor: &str, until: DateTime<Utc>) {
    vendor_outage::record(root, &Outage::new(vendor, Some(until), "limit".into())).unwrap();
}

#[test]
fn s3_unset_fallback_refuses_as_today_and_sends_one_notice_per_outage() {
    if crate::test_env::run_path_isolated_test() {
        return;
    }
    let (tmp, _env) = project(None);
    let root = tmp.path();
    let until = Utc::now() + Duration::hours(2);
    record_until(root, "codex", until);
    let notices = sent();
    let send = push(&notices);
    let today = vendor_outage::refuse_launch(root, "codex")
        .unwrap_err()
        .to_string();
    for _pass in 0..2 {
        let lane = crate::vendors::usage_limit::lane_vendor(root, Codex, false, &send).unwrap();
        assert_eq!(
            lane, Codex,
            "the lane keeps its vendor and is refused as today"
        );
        let err = crate::lane_host::preflight_at(root, "codex", false, Utc::now()).unwrap_err();
        assert_eq!(err.to_string(), today);
        let review = vendor_outage::review_vendor(root, "codex", "HEAD", Utc::now(), &send);
        assert_eq!(
            review.unwrap(),
            Ok("codex".into()),
            "review-watch skips as today"
        );
    }
    assert_eq!(notices.borrow().len(), 1, "one notice per outage");
    let body = notices.borrow()[0].clone();
    let reset = until
        .with_timezone(&Local)
        .format("%Y-%m-%d %H:%M")
        .to_string();
    assert!(body.contains("`codex`") && body.contains(&reset), "{body}");
    assert!(body.contains("[agents]\nfallback_vendor = \""), "{body}");
    // A new outage (a new reset time) is noticed once more.
    record_until(root, "codex", until + Duration::hours(1));
    crate::vendors::usage_limit::lane_vendor(root, Codex, false, &send).unwrap();
    crate::vendors::usage_limit::lane_vendor(root, Codex, false, &send).unwrap();
    assert_eq!(notices.borrow().len(), 2);
    // A failed send is not marked, so a later pass sends it.
    record_until(root, "codex", until + Duration::hours(3));
    let failed = |_: String| -> anyhow::Result<()> { anyhow::bail!("no inbox") };
    crate::vendors::usage_limit::lane_vendor(root, Codex, false, &failed).unwrap();
    crate::vendors::usage_limit::lane_vendor(root, Codex, false, &send).unwrap();
    assert_eq!(notices.borrow().len(), 3);
}

#[test]
fn s3_fallback_runs_only_until_the_reset_then_the_primary_returns() {
    if crate::test_env::run_path_isolated_test() {
        return;
    }
    let reset = local(2026, 12, 12, 10, 41);
    let outages = [Outage::new("codex", Some(reset), "limit".into())];
    let at = |now| vendor_outage::effective_vendor("codex", Some("claude"), &outages, now);
    let fallback = Effective::Fallback {
        primary: "codex".into(),
        until: reset,
        vendor: "claude".into(),
    };
    assert_eq!(at(reset - Duration::seconds(1)), fallback);
    assert_eq!(
        at(reset + Duration::seconds(1)),
        Effective::Use("codex".into())
    );
    // No fallback, or a fallback that is itself out: today's refusal.
    let refused = Effective::Refused(outages[0].clone());
    let now = reset - Duration::seconds(1);
    assert_eq!(
        vendor_outage::effective_vendor("codex", None, &outages, now),
        refused
    );
    let both = [
        outages[0].clone(),
        Outage::new("claude", Some(reset), "l".into()),
    ];
    let out = vendor_outage::effective_vendor("codex", Some("claude"), &both, now);
    assert_eq!(out, refused);
    // The configured knob drives a lane, with no notice.
    let (tmp, _env) = project(Some("Claude"));
    record_until(tmp.path(), "codex", Utc::now() + Duration::hours(2));
    let notices = sent();
    let send = push(&notices);
    let lane = crate::vendors::usage_limit::lane_vendor(tmp.path(), Codex, false, &send).unwrap();
    assert_eq!((lane, notices.borrow().len()), (Claude, 0));
}

#[test]
fn s3_an_explicit_vendor_is_refused_while_out_and_never_replaced() {
    if crate::test_env::run_path_isolated_test() {
        return;
    }
    let (tmp, _env) = project(Some("claude"));
    let root = tmp.path();
    record_until(root, "codex", Utc::now() + Duration::hours(2));
    let notices = sent();
    let send = push(&notices);
    let lane = crate::vendors::usage_limit::lane_vendor(root, Codex, true, &send).unwrap();
    assert_eq!(lane, Codex, "named on the command line");
    assert!(crate::lane_host::preflight(root, lane.as_str(), false).is_err());
    // An unknown fallback name is an error naming the valid ones.
    std::fs::write(
        root.join(".aida/config.toml"),
        "[agents]\nfallback_vendor = \"gpt\"\n",
    )
    .unwrap();
    let err = crate::vendors::usage_limit::lane_vendor(root, Codex, false, &send).unwrap_err();
    assert!(
        format!("{err:#}").contains("`gpt` is not a vendor AIDA can launch"),
        "{err:#}"
    );
}

#[test]
fn s3_a_fallback_that_implemented_the_pr_does_not_review_it() {
    if crate::test_env::run_path_isolated_test() {
        return;
    }
    let (tmp, _env) = project(Some("claude"));
    let root = tmp.path();
    let git = |args: &[&str]| crate::test_git::submodule::git(root, args);
    git(&["init", "-q"]);
    git(&["config", "user.name", "t"]);
    git(&["config", "user.email", "t@example.test"]);
    let commit = |subject: &str| {
        git(&["commit", "-q", "--allow-empty", "-m", subject]);
        git(&["rev-parse", "HEAD"])
    };
    let by_fallback = commit("[AI:claude] feat(x): y (Refs STORY-1)");
    let by_other = commit("[AI:codex] feat(x): z (Refs STORY-1)");
    let until = Utc::now() + Duration::hours(2);
    record_until(root, "codex", until);
    let notices = sent();
    let send = push(&notices);
    let review = |head: &str| vendor_outage::review_vendor(root, "codex", head, Utc::now(), &send);
    assert_eq!(
        review(&by_other).unwrap(),
        Ok("claude".into()),
        "fallback dispatched"
    );
    let reason = review(&by_fallback).unwrap().unwrap_err();
    let reset = until
        .with_timezone(&Local)
        .format("%Y-%m-%d %H:%M")
        .to_string();
    assert!(
        reason.starts_with(
            "fallback vendor claude implemented this PR; review waits for codex after "
        ) && reason.contains(&reset),
        "{reason}"
    );
    assert!(
        review("0000000").unwrap().is_err(),
        "an unknown implementer is not dispatched"
    );
    assert_eq!(notices.borrow().len(), 1, "{:?}", notices.borrow());
    assert!(notices.borrow()[0].contains(&reason));
}

/// A fallback `[agents] enabled` disables is never chosen: the lane is
/// refused, review-watch skips, and one notice names the disabled fallback.
/// No env override for `[agents] enabled` exists to cover here.
#[test]
fn s3_a_fallback_the_operator_disabled_refuses_as_if_unset() {
    if crate::test_env::run_path_isolated_test() {
        return;
    }
    let (tmp, _env) = project(None);
    let root = tmp.path();
    let config = "[agents]\nenabled = [\"claude\"]\nvendor = \"claude\"\n";
    std::fs::write(root.join(".aida/config.toml"), config).unwrap();
    // The fallback comes from the global agents.toml, as the finding names.
    let global = root.join("home/.aida/agents.toml");
    std::fs::write(&global, "[agents]\nfallback_vendor = \"codex\"\n").unwrap();
    record_until(root, "claude", Utc::now() + Duration::hours(2));
    let notices = sent();
    let send = push(&notices);
    let today = vendor_outage::refuse_launch(root, "claude")
        .unwrap_err()
        .to_string();
    for _pass in 0..2 {
        let lane = crate::vendors::usage_limit::lane_vendor(root, Claude, false, &send).unwrap();
        assert_eq!(lane, Claude, "the disabled codex fallback is not chosen");
        let err = crate::lane_host::preflight_at(root, "claude", false, Utc::now()).unwrap_err();
        assert_eq!(err.to_string(), today, "the lane is refused");
        let review = vendor_outage::review_vendor(root, "claude", "HEAD", Utc::now(), &send);
        let vendor = review.unwrap().expect("no skip reason before the refusal");
        assert_eq!(vendor, "claude", "review-watch pins no fallback");
        assert!(
            vendor_outage::refuse_launch_at(root, &vendor, Utc::now()).is_err(),
            "review-watch skips: it reserves and dispatches nothing"
        );
    }
    assert_eq!(notices.borrow().len(), 1, "{:?}", notices.borrow());
    let body = notices.borrow()[0].clone();
    assert!(
        body.contains("`claude`") && body.contains("codex"),
        "{body}"
    );
    assert!(body.contains("[agents] enabled"), "{body}");
    // With codex enabled, the same fallback runs the lane.
    let enabled = config.replace("[\"claude\"]", "[\"claude\", \"codex\"]");
    std::fs::write(root.join(".aida/config.toml"), enabled).unwrap();
    let lane = crate::vendors::usage_limit::lane_vendor(root, Claude, false, &send).unwrap();
    assert_eq!(lane, Codex);
}
