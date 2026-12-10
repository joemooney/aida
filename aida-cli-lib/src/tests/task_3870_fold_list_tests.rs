//! TASK-3870 S1a: `aida queue work SPEC --fold A,B` records the folded specs'
//! store keys on the fresh lease it writes, and reserves nothing yet.
// trace:TASK-3870 | ai:claude
use super::orphan_reentry_tests::queued_scope;
use super::tests::fixture;
use crate::queue_cmd::fold;
use aida_core::{Requirement, RequirementStatus as S, RequirementType as T};
use std::path::Path;

const LEAD: &str = "TASK-938700";

struct Project {
    fx: super::tests::Fixture,
    storage: crate::Storage,
    /// Keys of TASK-938701..=TASK-938709 (TASK-938701 is agreed as TASK-77).
    keys: Vec<String>,
}

fn project() -> Project {
    let fx = fixture();
    let store = fx.main.join(".aida-store");
    aida_core::git_ops::init(&store).unwrap();
    aida_core::git_ops::configure_user(&store, "Test", "test@example.com").unwrap();
    crate::test_env::enroll_synthetic_home(&store).unwrap();
    let (storage, _) = queued_scope(&fx.main, LEAD);
    let mut keys = Vec::new();
    for n in 1..=12 {
        let mut r = Requirement::new(format!("fold {n}"), String::new());
        r.spec_id = Some(format!("TASK-9387{n:02}"));
        r.status = match n {
            11 => S::Draft,
            _ if n % 2 == 0 => S::InProgress,
            _ => S::Approved,
        };
        r.req_type = if n == 10 { T::Epic } else { T::Task };
        r.agreed_id = (n == 1).then(|| "TASK-77".to_string());
        keys.push(storage.add_prepared(r).unwrap().id.to_string());
    }
    Project { fx, storage, keys }
}

/// The real `aida queue work LEAD --no-launch ...` pickup.
fn queue_work(p: &Project, extra: &str) -> anyhow::Result<()> {
    let line = format!("aida queue work {LEAD} --no-launch --no-pull --role implementer {extra}");
    let cli = crate::TEST_CLI.try_parse_from(line.split_whitespace())?;
    let args = cli.command.registered::<crate::queue_cmd::QueueArgs>();
    let store = p.fx.main.join(".aida-store");
    crate::queue_cmd::handle_queue_command(&args.inner, &p.storage, &store)
}

/// The pickup's refusal message; no lease for the lead may exist after it.
fn refused(p: &Project, extra: &str) -> String {
    let err = format!("{:#}", queue_work(p, extra).unwrap_err());
    assert!(
        lead_lease(&p.fx.main).is_none_or(|l| l.folded.len() == 8),
        "{extra}"
    );
    err
}

fn lead_lease(main: &Path) -> Option<crate::SessionLease> {
    crate::list_leases(main)
        .into_iter()
        .find(|l| l.scope == LEAD)
}

fn advisor(main: &Path) -> crate::test_env::AmbientGuard {
    crate::test_env::AmbientGuard::hermetic_with_seat(main, "advisor", &["implementer"])
}

#[test]
fn task_3870_fold_records_store_keys_on_the_fresh_lease() {
    let p = project();
    let _ambient = advisor(&p.fx.main);
    // Eight specs (the bound), the agreed one by its agreed spelling.
    let fold = "TASK-77,TASK-938702,TASK-938703,TASK-938704,TASK-938705,TASK-938706,\
                TASK-938707,TASK-938708";
    queue_work(&p, &format!("--fold {fold}")).unwrap();
    let lease = lead_lease(&p.fx.main).expect("a fresh lease");
    assert_eq!(lease.folded, p.keys[..8]);
    // A pickup onto the existing lease refuses (queue work's reclaim check
    // or the fold's) and never rewrites its list.
    refused(&p, "--fold TASK-938709");
    assert_eq!(lead_lease(&p.fx.main).unwrap().folded, p.keys[..8]);
}

#[test]
fn task_3870_fold_refuses_each_unfit_list_by_name_before_any_lease() {
    let p = project();
    let _ambient = advisor(&p.fx.main);
    let nine: Vec<String> = (1..=9).map(|n| format!("TASK-9387{n:02}")).collect();
    let nine = nine.join(",");
    for (fold, why) in [
        ("TASK-938710", "TASK-938710 is an epic".to_string()),
        (
            "TASK-938711",
            "TASK-938711 is Draft, not Approved or In Progress".into(),
        ),
        (nine.as_str(), "at most 8 specs; 9 were given".into()),
        (
            "TASK-938701,TASK-77",
            "TASK-77 is listed more than once".into(),
        ),
        (LEAD, format!("{LEAD} is the lease spec itself")),
        ("TASK-404", "TASK-404 is not a known spec".into()),
    ] {
        let err = refused(&p, &format!("--fold {fold}"));
        assert!(err.contains(&why), "{fold}: {err}");
    }
    let err = refused(&p, "--fold TASK-938702 --resume");
    assert!(
        err.contains(&format!("--fold needs a fresh lease for {LEAD}")),
        "{err}"
    );
    assert!(lead_lease(&p.fx.main).is_none());
}

#[test]
fn task_3870_fold_needs_the_same_advisor_grant_at_the_lease_write() {
    let p = project();
    {
        let _seat = crate::test_env::AmbientGuard::hermetic_with_seat(
            &p.fx.main,
            "implementer",
            &["implementer"],
        );
        let err = refused(&p, "--fold TASK-938702");
        assert!(
            err.contains("this session holds a implementer grant"),
            "{err}"
        );
    }
    let _ambient = advisor(&p.fx.main);
    fold::BEFORE_WRITE.with(|h| {
        *h.borrow_mut() = Some(Box::new(|| {
            assert!(crate::gate::seat_authority::revoke_current().unwrap());
        }))
    });
    let err = refused(&p, "--fold TASK-938702");
    assert!(err.contains("no longer holds at the lease write"), "{err}");
    assert!(lead_lease(&p.fx.main).is_none());
}

#[test]
fn task_3870_a_pending_fold_refuses_a_lease_for_another_scope() {
    let p = project();
    let _ambient = advisor(&p.fx.main);
    // No lease is written here, so the grant is never rechecked.
    let _p = fold::Pending::install(LEAD, &["TASK-938702".into()], "g".into()).unwrap();
    fold::admit(|| p.storage.load()).unwrap();
    let store = p.storage.load().unwrap();
    let err = fold::take_for(Some(&store), "TASK-938703")
        .unwrap_err()
        .to_string();
    assert!(err.contains("needs a fresh lease for TASK-938700"), "{err}");
    assert_eq!(fold::take_for(Some(&store), LEAD).unwrap(), p.keys[1..2]);
}

#[test]
fn task_3870_fold_list_reads_back_and_stays_small() {
    let lease = |extra: &str| -> crate::SessionLease {
        toml::from_str(&format!(
            "id = \"a\"\nscope = \"TASK-1\"\nslug = \"s\"\nowner = \"o\"\nworktree_path = \"/x\"\n\
             branch = \"b\"\nstarted_at = \"2026-12-10T00:00:00Z\"\nhostname = \"h\"\n{extra}"
        ))
        .unwrap()
    };
    // Today's reader takes a lease with keys it does not know, as an older
    // binary takes `folded`; a lease without the list writes no `folded`.
    assert!(lease("future_field = 1\n").folded.is_empty());
    assert!(!toml::to_string(&lease("")).unwrap().contains("folded"));
    let keys: Vec<String> = (0..8).map(|_| uuid::Uuid::new_v4().to_string()).collect();
    let full = lease(&format!("folded = {keys:?}\n"));
    assert_eq!(full.folded, keys);
    let ids = vec!["STORY-B6B1278890774EF993D2EBC327862470-99999999"; fold::MAX_FOLD];
    let binding = serde_json::json!({"version": 1, "lease": keys[0], "spec": ids[0],
        "token": keys[1], "folded": keys, "folded_ids": ids});
    let declaration = serde_json::json!({"version": 1, "lease": keys[0], "subject":
        "x".repeat(512), "body": "y".repeat(4096), "folded": keys, "folded_ids": ids});
    for bytes in [
        toml::to_string(&full).unwrap().len(),
        binding.to_string().len(),
        declaration.to_string().len(),
    ] {
        assert!(bytes < 16384, "{bytes}");
    }
}
