//! A fix-first ruling recorded with `aida review record` takes an approved PR
//! out of the train: the real recorder, then the production member gate.
// trace:TASK-3923 | ai:claude
use super::*;

const FINDING: &str = "the restart step prints the raw argv";

/// `aida review record PR-11 --verdict <verdict>` from a `seat` named for it.
fn record(f: &mut Fixture, seat: &str, verdict: &str, finding: &str) {
    use crate::gate::seat_authority::{test_support::mint_grant_for, GRANT_ENV};
    let principal = crate::gate::mandate::operator_principal();
    let grant = mint_grant_for(f.root(), &principal, seat, &[]);
    let store = f.root().join(".aida-store"); // a mandate covers from a clean store
    g(&store, &["init", "-q", "-b", "aida-store"]);
    commit(&store, "Grant the seat");
    let (root, name) = (f.root().to_path_buf(), format!("ruling-{seat}"));
    f.reenv(&[
        (GRANT_ENV, Some(&grant)),
        ("AIDA_USER", Some(&principal)),
        ("AIDA_SESSION_ID", Some(&name)),
        ("AIDA_AGENT_NAME", Some(&name)),
        ("AIDA_PROJECT_ROOT", root.to_str()),
    ]);
    let found = [finding.to_string()];
    crate::handle_review_record_at(root, "PR-11", verdict, None, None, None, &found, &[], None)
        .unwrap();
}

/// PR-11's row of `aida pr train --check`; the train's own gate must agree.
fn row(f: &Fixture) -> check::Row {
    let forge = GitHubForge::new(f.root());
    let mut checks = LiveChecks {
        project_root: f.root(),
        main_worktree: f.root(),
        forge: &forge,
        base: "main",
        named: true,
        read_only: true,
        actor_probe: None,
        request_full: false,
        dry_run: false,
        released_member: None,
    };
    let row = check::check_one(&mut checks, "main", 11, Ok(None));
    let train = f.live(&forge).gate(11);
    assert_eq!(train.is_ok(), row.eligible, "{train:?} {row:?}");
    row
}

#[test]
fn a_fix_first_ruling_takes_an_approved_pr_out_of_the_train() {
    if crate::test_env::run_path_isolated_test() {
        return;
    }
    let mut f = Fixture::new(false);
    assert!(row(&f).eligible);
    record(&mut f, "advisor", "request-changes", FINDING);
    let reason = row(&f).reason.expect("the ruled head is refused");
    assert!(reason.contains(FINDING), "no finding: {reason}");
    assert!(reason.contains("ruling-advisor"), "no recorder: {reason}");
}

#[test]
fn only_a_newer_approval_lifts_a_fix_first_ruling_under_a_mandate() {
    if crate::test_env::run_path_isolated_test() {
        return;
    }
    let mut f = Fixture::new(false);
    let mut state: Value =
        serde_json::from_slice(&fs::read(f.root().join("transport.json")).unwrap()).unwrap();
    state["land_for_real"] = json!(true); // the release writes labels
    save(f.root(), &state);
    plant_mandate();
    assert!(row(&f).eligible);
    record(&mut f, "advisor", "request-changes", FINDING);
    let ruled = row(&f);
    assert!(!ruled.eligible, "the mandate lifted the ruling: {ruled:?}");
    // The mandate defers the hold, so the refusal is the approval gate's.
    assert_eq!(ruled.gate, Some("approval"), "{ruled:?}");
    // Control: the approval from before the ruling does not release its hold.
    assert!(crate::gate::rework_hold_release::auto_release(f.root(), 11).is_err());
    assert!(!row(&f).eligible);
    // `--finding ""`: an approval must say the carried finding is answered.
    record(&mut f, "reviewer", "approved", "");
    let head = row(&f).head.expect("the newer approval lifts the ruling");
    assert_eq!(f.records[0]["reviewed_sha"], json!(head));
}
