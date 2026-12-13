//! A refused train dry run writes no mandate `ship` row; a real train does.
// trace:BUG-2948 | ai:claude
use super::*;
use std::fs;

/// An active mandate in a private `AIDA_HOME`; returns its id.
fn plant_mandate() -> String {
    use crate::gate::mandate;
    let m = mandate::Mandate {
        id: uuid::Uuid::new_v4().to_string(),
        principal: mandate::operator_principal(),
        seat: mandate::MANDATE_SEAT.into(),
        scope: mandate::SCOPE_SHIP_HELD.into(),
        include_supervised: false,
        include_gate_paths: false,
        reason: Some("fixture fire".into()),
        issued_at: chrono::Utc::now() - chrono::Duration::minutes(1),
        expires_at: chrono::Utc::now() + chrono::Duration::hours(1),
        revoked_at: None,
        revoked_by: None,
        scopes: Default::default(),
        kind: None,
        renewals: Vec::new(),
        relay_parent: None,
        revived: None,
    };
    let dir = mandate::mandate_dir().unwrap();
    fs::create_dir_all(&dir).unwrap();
    let bytes = serde_json::to_vec(&m).unwrap();
    mandate::write_private(&dir.join(format!("{}.json", m.id)), &bytes).unwrap();
    assert!(crate::gate::mandate_ship::mandate_still_active(&m.id));
    m.id
}

/// The mandate log's ship rows after one refused cover, dry run or not.
fn ship_rows_after_refusal(dry_run: bool) -> usize {
    let home = tempfile::tempdir().unwrap();
    let root = tempfile::tempdir().unwrap();
    fs::create_dir_all(root.path().join(".aida")).unwrap();
    let _env = crate::test_env::EnvVarsGuard::apply(&[("AIDA_HOME", home.path().to_str())]);
    let id = plant_mandate();
    let forge = crate::forge::GitHubForge::new(root.path());
    let checks = LiveChecks {
        project_root: root.path(),
        main_worktree: root.path(),
        forge: &forge,
        base: "main",
        named: true,
        read_only: false,
        actor_probe: None,
        request_full: !dry_run,
        dry_run,
        released_member: None,
    };
    checks.record_ship_refused(7, "the mandate does not cover PR #7");
    crate::mandate_drive::ledger_rows(root.path(), &id)
        .into_iter()
        .filter(|(_, _, row)| row.action == "ship" && row.subject == "PR #7")
        .count()
}

#[test]
fn bug_2948_a_dry_run_writes_no_ship_attempt_row() {
    assert_eq!(ship_rows_after_refusal(true), 0, "a dry run is not a ship");
}

#[test]
fn bug_2948_a_real_train_still_writes_its_ship_row() {
    assert_eq!(ship_rows_after_refusal(false), 1);
}

/// BUG-2952 (B): the member checks a check runs (the deputy's readiness
/// read included) refuse a cover under an active mandate N times and record
/// nothing: no mandate-log row and no held-gate event.
// trace:BUG-2952 | ai:claude
#[test]
fn bug_2952_a_check_probing_a_refusing_cover_records_nothing() {
    let home = tempfile::tempdir().unwrap();
    let root = tempfile::tempdir().unwrap();
    fs::create_dir_all(root.path().join(".aida")).unwrap();
    let _env = crate::test_env::EnvVarsGuard::apply(&[("AIDA_HOME", home.path().to_str())]);
    let id = plant_mandate();
    let forge = crate::forge::GitHubForge::new(root.path());
    let mut checks =
        crate::pr_train::read_only_checks(root.path(), root.path(), &forge, "main", true, false);
    let head = "0123456789abcdef0123456789abcdef01234567";
    for _ in 0..3 {
        let ids = ["BUG-1".to_string()];
        assert!(checks.mandate_cover(7, &ids, "b", head).is_err());
        checks.record_ship_refused(7, "the mandate does not cover PR #7");
    }
    assert_eq!(crate::mandate_drive::ledger_rows(root.path(), &id).len(), 0);
    assert!(crate::events::read_all(root.path()).is_empty());
}
