// trace:STORY-3095 | ai:codex
use super::*;

#[test]
fn story_3095_stalled_review_cases() {
    use VerdictKind::{Approved, RequestChanges};
    let classify = |kind, head, queued, train, late| {
        stall(kind, Some("abc0123456"), head, queued, train, late)
    };
    assert!(classify(RequestChanges, "abc0123456", false, false, false).is_none());
    assert!(classify(RequestChanges, "abc0123456", true, false, true).is_none());
    assert!(classify(RequestChanges, "abc0123456ff", false, false, true).is_none());
    assert!(classify(RequestChanges, "def0123456", false, false, true).is_none());
    assert!(classify(Approved, "abc0123456", false, false, true).is_some());
    assert!(classify(Approved, "abc0123456", false, true, true).is_none());
    assert!(classify(Approved, "abc0123456", false, false, false).is_none());
    assert!(classify(RequestChanges, "abc0123456", false, false, true).is_some());
}

#[test]
fn story_3095_read_only_scan() {
    read_only_scan(&[60, 70]);
}

// trace:TASK-HOME-2090.AC1 | ai:codex
#[test]
fn story_3095_publication_receipt_sets_age() {
    read_only_scan(&[83]);
}

fn read_only_scan(publication_ages: &[i64]) {
    use aida_core::exec_context::{Clock, Environment, ExecContext, ToolPaths};
    use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
    use std::time::{Duration, SystemTime};
    struct FixedClock(AtomicU64);
    impl Clock for FixedClock {
        fn wall_now(&self) -> SystemTime {
            SystemTime::UNIX_EPOCH + Duration::from_secs(self.0.load(Relaxed))
        }
        fn monotonic_now(&self) -> Duration {
            Duration::ZERO
        }
    }
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let state = root.join(".aida");
    std::fs::create_dir(&state).unwrap();
    let store = root.join(".aida-store");
    let object = store.join("objects/STORY/000/STORY-1.yaml");
    std::fs::create_dir_all(object.parent().unwrap()).unwrap();
    std::fs::write(store.join("metadata.yaml"), "{}").unwrap();
    let published: DateTime<Utc> = "2020-01-01T12:00:00Z".parse().unwrap();
    let now = published + TimeDelta::hours(2);
    let clock = std::sync::Arc::new(FixedClock(AtomicU64::new(0)));
    let exec = ExecContext::new(
        Environment::default(),
        None,
        root.into(),
        root.into(),
        ToolPaths::default(),
        clock.clone(),
    );
    use crate::gate::ledger::{ledger_dir, store::ledger_file, EventBody, GateEvent};
    let head = aida_testkit::test_git::commit_fixture(root);
    let change = ChangeKey::pr(1);
    let ledger = ledger_file(root, change);
    std::fs::create_dir(ledger_dir(root)).unwrap();
    crate::gate::ledger::bindings::bootstrap(root).unwrap();
    let state_entries = std::fs::read_dir(&state).unwrap().count();
    let ledger_entries = std::fs::read_dir(ledger_dir(root)).unwrap().count();
    let scan_pr = |at: DateTime<Utc>, observed_head: &str, ci: serde_json::Value| {
        clock.0.store(at.timestamp() as u64, Relaxed);
        scan_open(&exec, TimeDelta::minutes(60), |_| {
            Ok(vec![serde_json::json!({
                "number":1, "headRefOid":observed_head, "headRefName":"fix",
                "title":"Fix review (STORY-1)", "statusCheckRollup":ci,
                "updatedAt": published - TimeDelta::minutes(30),
            })])
        })
        .unwrap()
    };
    let scan_at = |at| scan_pr(at, &head, serde_json::Value::Null);
    let scan = || scan_at(now);
    let write_verdict_for = |change, kind: &str, age| {
        let findings = if kind == "approved" {
            vec![]
        } else {
            vec!["one", "two"]
        };
        let record = serde_json::json!({
            "verdict": kind, "reviewed_sha": head, "findings": findings
        });
        let mut event = GateEvent::new(
            change,
            EventBody::Verdict {
                record: record.as_object().unwrap().clone(),
            },
        );
        event.at = (now - TimeDelta::minutes(age)).to_rfc3339();
        event.seq = 1;
        let contents = format!("{}\n", serde_json::to_string(&event).unwrap());
        std::fs::write(ledger_file(root, change), &contents).unwrap();
        contents
    };
    let write_verdict = |kind, age| write_verdict_for(change, kind, age);
    let mut spec = aida_core::models::Requirement::new("Fix review".into(), String::new());
    spec.spec_id = Some("STORY-1".into());
    std::fs::write(&object, serde_yaml::to_string(&spec).unwrap()).unwrap();
    for (age, expected) in [(59, 0), (60, 0), (61, 1)] {
        let contents = write_verdict("request-changes", age);
        assert_eq!(scan().len(), expected);
        assert_eq!(std::fs::read_to_string(&ledger).unwrap(), contents);
    }
    assert_eq!(std::fs::read_dir(&state).unwrap().count(), state_entries);
    assert_eq!(
        std::fs::read_dir(ledger_dir(root)).unwrap().count(),
        ledger_entries + 1
    );
    assert_eq!(std::fs::read_dir(store).unwrap().count(), 2);
    assert_eq!(
        scan()[0].summary,
        "PR-1 STORY-1: request-changes without rework, verdict age 61m, 2 findings"
    );
    let repushed = if head == "a".repeat(40) { "b" } else { "a" }.repeat(40);
    let findings = scan_pr(now, &repushed, serde_json::Value::Null);
    assert!(findings
        .iter()
        .all(|f| !f.summary.contains("request-changes")));

    let queue = root.join(".aida-store/registry/queues/tester.yaml");
    std::fs::create_dir_all(queue.parent().unwrap()).unwrap();
    std::fs::write(
        &queue,
        format!(
            "- user_id: tester\n  requirement_id: {}\n  position: 1\n  added_by: tester\n  added_at: {}\n  for_role: implementer\n",
            spec.id,
            published.to_rfc3339()
        ),
    )
    .unwrap();
    assert!(
        scan().is_empty(),
        "queued rework suppresses request-changes"
    );
    std::fs::remove_file(queue).unwrap();

    let sessions = crate::leases_dir(root);
    std::fs::create_dir(&sessions).unwrap();
    let lease = format!(
        r#"id = "running"
scope = "STORY-1"
slug = "fix"
owner = "tester"
branch = "fix"
worktree_path = "."
started_at = "{}"
hostname = "localhost"
role = "implementer"
active_pid = {}
"#,
        Utc::now().to_rfc3339(),
        std::process::id()
    );
    let path = sessions.join("running.toml");
    std::fs::write(&path, &lease).unwrap();
    assert!(scan().is_empty());
    write_verdict("approved", 61);
    for (ci, blocker) in [
        (serde_json::json!([]), "CI missing"),
        (
            serde_json::json!([{"name":"build","status":"QUEUED"}]),
            "CI pending",
        ),
        (
            serde_json::json!([{"name":"build","conclusion":"FAILURE"}]),
            "CI red: build",
        ),
    ] {
        let findings = scan_pr(now, &head, ci);
        assert_eq!(findings.len(), 1, "{blocker}");
        assert_eq!(
            findings[0].summary,
            format!(
                "PR-1 STORY-1: approved but not landing ({blocker}), verdict age 61m, 0 findings"
            )
        );
    }
    std::fs::remove_file(&path).unwrap();
    // trace:STORY-b6b1278890774ef993d2ebc327862470-826.AC1 | ai:codex
    let request_changes = ChangeKey::pr(2);
    write_verdict_for(request_changes, "request-changes", 61);
    let malformed = state.join("train/malformed.json");
    std::fs::create_dir(malformed.parent().unwrap()).unwrap();
    std::fs::write(&malformed, "{").unwrap();
    let findings = scan_open(&exec, TimeDelta::minutes(60), |_| {
        Ok(vec![
            serde_json::json!({
                "number": 1, "headRefOid": head, "headRefName": "fix",
                "title": "Fix review (STORY-1)",
                "statusCheckRollup": [{"name":"build","status":"QUEUED"}],
            }),
            serde_json::json!({
                "number": 2, "headRefOid": head, "headRefName": "rework",
                "title": "Fix review (STORY-1)",
            }),
        ])
    })
    .expect("a malformed train receipt must not discard the scan");
    assert_eq!(findings.len(), 2);
    assert!(findings[0]
        .summary
        .contains("approved but not landing (unknown: train pins: EOF"));
    assert_eq!(
        findings[1].summary,
        "PR-2 STORY-1: request-changes without rework, verdict age 61m, 2 findings"
    );
    std::fs::remove_file(malformed).unwrap();
    std::fs::remove_file(ledger_file(root, request_changes)).unwrap();
    std::fs::remove_file(ledger).unwrap();
    assert!(scan()[0].summary.contains("age unknown"));
    let reviewer = lease
        .replace("STORY-1", "PR-1")
        .replace("implementer", "reviewer");
    std::fs::write(&path, reviewer).unwrap();
    assert!(scan().is_empty());
    std::fs::remove_file(path).unwrap();

    let mut receipt = aida_core::models::Comment::new(
        "aida-publication-done".into(),
        format!(
            "Implementer push {} declared this spec complete for its scope; Done until it lands.",
            &head[..12]
        ),
    );
    receipt.created_at = published;
    receipt.modified_at = published;
    spec.add_comment(receipt);
    std::fs::write(object, serde_yaml::to_string(&spec).unwrap()).unwrap();
    for &minutes in publication_ages {
        let findings = scan_at(published + TimeDelta::minutes(minutes));
        assert_eq!(findings.len(), 1);
        assert!(findings[0].summary.ends_with(&format!(" {minutes}m")));
    }
    let ownership = OwnershipStore::for_project(root).unwrap().unwrap();
    std::fs::create_dir(ownership.dir()).unwrap();
    std::fs::write(ownership.dir().join(".lock"), "").unwrap();
    let release = serde_json::json!({
        "at": now - TimeDelta::minutes(61), "op":"review_finished",
        "key":crate::ownership::WorkKey::Review { change: crate::ownership::dual::change(1), head: head.clone() },
        "from_generation":1, "to_generation":2, "pid":1,
    });
    std::fs::write(ownership.journal_path(), format!("{release}\n")).unwrap();
    assert!(scan()[0].summary.ends_with("waiting 61m"));

    // trace:BUG-2923 | ai:claude
    for (branch, cross, listed) in [
        ("train/x", serde_json::json!(false), false),
        ("train/x", serde_json::json!(true), true),
        ("train/x", serde_json::Value::Null, true),
        ("train/x", serde_json::json!("false"), true),
        ("fix", serde_json::json!(false), true),
    ] {
        let mut pr = serde_json::json!({
            "number": 1, "headRefOid": head, "headRefName": branch,
            "title": "Fix review (STORY-1)",
        });
        if !cross.is_null() {
            pr["isCrossRepository"] = cross.clone();
        }
        let findings = scan_open(&exec, TimeDelta::minutes(60), |_| Ok(vec![pr])).unwrap();
        assert_eq!(
            findings.iter().any(|f| f.summary.ends_with("waiting 61m")),
            listed,
            "{branch} {cross}"
        );
    }
}

#[test]
fn story_3095_green_since_last_completion() {
    let first = "2026-11-24T09:00:00Z";
    let last = "2026-11-24T10:00:00Z";
    let mut rows = serde_json::json!([
        {"context":"legacy","state":"SUCCESS","createdAt": last},
        {"name":"build","conclusion":"SUCCESS","completedAt": first}
    ]);
    assert_eq!(
        crate::land::green_rollup_at(&rows),
        Some(DateTime::parse_from_rfc3339(last).unwrap())
    );
    rows[1]["completedAt"] = serde_json::Value::Null;
    assert!(crate::land::green_rollup_at(&rows).is_none());
}

// A rework lane covers a spec by queued work, or a retained implementer
// lease by scope (any ID spelling) or by the PR's branch.
// trace:STORY-3131 | ai:claude
#[test]
fn story_3131_rework_lanes_cover_queued_or_leased_work() {
    let req = |spec: &str| {
        let mut r = aida_core::models::Requirement::new(format!("Title {spec}"), String::new());
        r.spec_id = Some(spec.into());
        r
    };
    let mut store = aida_core::models::RequirementsStore::new();
    let queued = req("STORY-1");
    store.requirements.push(queued.clone());
    store.requirements.push(req("STORY-2"));
    let lease = |scope: &str, branch: &str| -> crate::leases::SessionLease {
        serde_json::from_value(serde_json::json!({
            "id": "abc123abc123", "scope": scope, "slug": scope, "owner": "t",
            "worktree_path": "/fixture", "branch": branch,
            "started_at": "2026-11-26T00:00:00Z", "hostname": "h",
        }))
        .unwrap()
    };
    let lanes = ReworkLanes {
        queued: [queued.id].into_iter().collect(),
        active: vec![
            lease("story-3", "story-3-work"),
            lease("TASK-9", "fix-branch"),
        ],
    };
    assert!(lanes.covers(&store, "STORY-1", "x"), "queued work");
    assert!(!lanes.covers(&store, "STORY-2", "x"), "known spec, no lane");
    assert!(
        lanes.covers(&store, "STORY-3", "x"),
        "lease scope, any case"
    );
    assert!(
        lanes.covers(&store, "STORY-4", "fix-branch"),
        "lease branch"
    );
    assert!(!lanes.covers(&store, "STORY-4", "other"));
    let none = ReworkLanes {
        queued: Default::default(),
        active: Vec::new(),
    };
    assert!(!none.covers(&store, "STORY-1", "story-3-work"));
}
