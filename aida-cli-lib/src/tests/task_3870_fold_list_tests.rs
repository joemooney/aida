// trace:TASK-3870 | ai:claude
use super::*;
use crate::gate::seat_authority::GrantCheck;
use crate::queue_cmd::fold;
use aida_core::{Requirement, RequirementStatus as S, RequirementType as T, RequirementsStore};

fn lease_toml(id: &str, scope: &str, tree: &Path, extra: &str) -> String {
    format!(
        "id = \"{id}\"\nscope = \"{scope}\"\nslug = \"s\"\nowner = \"o\"\nworktree_path = {:?}\n\
         branch = \"b-{id}\"\nstarted_at = \"2026-12-10T00:00:00Z\"\nhostname = \"h\"\n\
         tree_kind = \"clone\"\n{extra}",
        tree.display().to_string()
    )
}

fn lease(id: &str, scope: &str, extra: &str) -> crate::SessionLease {
    toml::from_str(&lease_toml(id, scope, Path::new("/x"), extra)).unwrap()
}

/// The binding exactly as the pre-TASK-3870 reader declares it.
#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
#[allow(dead_code)]
struct OldBinding {
    version: u8,
    lease: String,
    spec: String,
    token: String,
}

#[test]
fn task_3870_fold_list_round_trips_through_lease_and_binding() {
    let tmp = tempfile::tempdir().unwrap();
    let (main, tree) = (tmp.path().join("main"), tmp.path().join("seat"));
    std::fs::create_dir_all(&tree).unwrap();
    std::fs::create_dir_all(crate::leases::leases_dir(&main)).unwrap();
    let body = lease_toml(
        "aaa",
        "TASK-1",
        &tree,
        "folded = [\"TASK-2\", \"TASK-3\"]\n",
    );
    let l: crate::SessionLease = toml::from_str(&body).unwrap();
    let again: crate::SessionLease = toml::from_str(&toml::to_string(&l).unwrap()).unwrap();
    assert_eq!(again.folded, ["TASK-2", "TASK-3"]);
    std::fs::write(crate::leases::lease_path(&main, "aaa"), body).unwrap();
    prepare(&main, &tree).unwrap();
    let b: Binding = read_json(&expected_path(&main, "aaa")).unwrap();
    assert_eq!(
        (b.version, b.folded),
        (1, vec!["TASK-2".into(), "TASK-3".into()])
    );
}

#[test]
fn task_3870_v1_records_read_as_an_empty_fold_list() {
    let v1 = r#"{"version":1,"lease":"aaa","spec":"TASK-1","token":"t"}"#;
    let b: Binding = serde_json::from_str(v1).unwrap();
    assert!(b.folded.is_empty());
    // An empty list writes the v1 bytes, which the old reader still parses.
    assert_eq!(serde_json::to_string(&b).unwrap(), v1);
    serde_json::from_str::<OldBinding>(v1).unwrap();
    let old = lease("aaa", "TASK-1", "");
    assert!(old.folded.is_empty());
    assert!(!toml::to_string(&old).unwrap().contains("folded"));
}

fn store() -> RequirementsStore {
    let mut s = RequirementsStore::new();
    for (id, ty, status) in [
        ("TASK-1", T::Task, S::Approved),
        ("TASK-2", T::Task, S::Approved),
        ("TASK-3", T::Task, S::InProgress),
        ("EPIC-4", T::Epic, S::Approved),
        ("TASK-5", T::Task, S::Draft),
        ("TASK-6", T::Task, S::Approved),
        ("TASK-7", T::Task, S::Approved),
        ("TASK-9", T::Task, S::Approved),
    ] {
        let mut r = Requirement::new(format!("t {id}"), String::new());
        (r.spec_id, r.req_type, r.status) = (Some(id.into()), ty, status);
        s.requirements.push(r);
    }
    s
}

fn check(fold: &[&str], forge_up: bool) -> Result<Vec<String>, String> {
    let held = [lease("bbb", "TASK-6", "folded = [\"TASK-9\"]\n")];
    let fold: Vec<String> = fold.iter().map(|s| s.to_string()).collect();
    let prs = |s: &str| match (forge_up, s) {
        (false, _) => Err("down".to_string()),
        (_, "TASK-7") => Ok(vec![42]),
        _ => Ok(vec![]),
    };
    fold::validate(&store(), "TASK-1", &fold, &held, |_| true, prs)
        .map(|(_, folded)| folded)
        .map_err(|e| e.to_string())
}

#[test]
fn task_3870_fold_refuses_each_unfit_spec_by_name() {
    assert_eq!(
        check(&["TASK-2", "TASK-3"], true).unwrap(),
        ["TASK-2", "TASK-3"]
    );
    for (fold, why) in [
        (&["EPIC-4"][..], "EPIC-4 is an epic"),
        (&["TASK-5"], "TASK-5 is Draft, not Approved or In Progress"),
        (&["TASK-6"], "TASK-6 is held by live session bbb"),
        (&["TASK-9"], "TASK-9 is held by live session bbb"),
        (&["TASK-7"], "TASK-7 already has open PR #42"),
        (&["TASK-1"], "TASK-1 is the lease spec itself"),
        (&["TASK-2", "task-2"], "TASK-2 is listed more than once"),
        (&["TASK-404"], "TASK-404 is not a known spec"),
    ] {
        let err = check(fold, true).unwrap_err();
        assert!(err.contains(why), "{fold:?}: {err}");
    }
    assert!(check(&["TASK-2"], false)
        .unwrap_err()
        .contains("cannot check open PRs"));
}

#[test]
fn task_3870_fold_needs_an_advisor_or_dispatch_grant() {
    let grant = |seat: &str| {
        GrantCheck::Valid(
            serde_json::from_value(serde_json::json!({
                "id": "g", "principal": "p", "subject": "s", "session_id": "x", "seat": seat,
                "tty_issued_at": "2026-12-10T00:00:00Z", "delegable_seats": [],
                "parent_grant_id": null, "issued_at": "2026-12-10T00:00:00Z",
                "expires_at": "2026-12-11T00:00:00Z", "revoked_at": null,
            }))
            .unwrap(),
        )
    };
    for seat in ["advisor", "dispatch"] {
        fold::require_fold_grant(grant(seat)).unwrap();
    }
    for seat in ["implementer", "reviewer", "lane"] {
        let err = fold::require_fold_grant(grant(seat))
            .unwrap_err()
            .to_string();
        assert!(err.contains(&format!("holds a {seat} grant")), "{err}");
    }
    let err = fold::require_fold_grant(GrantCheck::Absent).unwrap_err();
    assert!(err.to_string().contains("none is held"));
}

#[test]
fn task_3870_folded_specs_are_claimed_until_the_lease_ends() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    std::fs::create_dir_all(crate::leases::leases_dir(root)).unwrap();
    let body = lease_toml("ccc", "TASK-1", root, "folded = [\"TASK-2\"]\n");
    std::fs::write(crate::leases::lease_path(root, "ccc"), body).unwrap();
    let claimed = || {
        let leases = crate::list_leases(root);
        let pickup = crate::leases::live_spec_claim_by_other(&leases, None, &["task-2"], |_| true);
        let store = store();
        let two = &store.requirements[1];
        let edit = crate::leases::lease_owning_spec(&leases, None, two.id, None, &store, |_| true);
        assert_eq!(pickup.is_some(), edit.is_some());
        pickup.is_some()
    };
    assert!(claimed());
    assert!(crate::leases::remove_session_lease_record_only(root, "ccc"));
    assert!(!claimed());
}

#[test]
fn task_3870_pending_fold_applies_only_to_its_spec_while_installed() {
    {
        let _p = fold::Pending::install(vec!["TASK-1".into()], vec!["TASK-2".into()]);
        assert_eq!(fold::pending_for("task-1"), ["TASK-2"]);
        assert!(fold::pending_for("TASK-8").is_empty());
    }
    assert!(fold::pending_for("TASK-1").is_empty());
}
