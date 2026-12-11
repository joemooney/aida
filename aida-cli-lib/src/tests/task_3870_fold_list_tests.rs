//! TASK-3870 S1a: `aida queue work SPEC --fold A,B` records the folded specs'
//! store keys on the fresh lease it writes, and reserves nothing yet.
// trace:TASK-3870 | ai:claude
use super::orphan_reentry_tests::queued_scope;
use super::tests::fixture;
use crate::queue_cmd::fold;
use aida_core::{Requirement, RequirementStatus as S, RequirementType as T};
use std::cell::RefCell;
use std::path::Path;
use std::rc::Rc;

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
        err.contains(&format!(
            "--fold needs a fresh lease for {LEAD}; a resumed session keeps its existing lease"
        )),
        "{err}"
    );
    assert!(lead_lease(&p.fx.main).is_none());
}

/// A seat grant exported through an env guard this test owns, so a hook can
/// present a different grant mid-pickup (the env lock is not reentrant).
struct Seat {
    env: Rc<RefCell<crate::test_env::EnvVarsGuard>>,
    prev: Option<crate::test_ambient::Ambient>,
}

impl Drop for Seat {
    fn drop(&mut self) {
        // An unrun hook would hold the env guard (and its lock) past the test.
        fold::BEFORE_WRITE.with(|h| h.borrow_mut().take());
        crate::test_ambient::replace(self.prev.take());
    }
}

fn mint(main: &Path, seat: &str) -> String {
    let user = crate::test_env::HERMETIC_TEST_USER;
    crate::gate::seat_authority::test_support::mint_grant_for(main, user, seat, &["implementer"])
}

fn seat(main: &Path, seat: &str) -> Seat {
    let grant = mint(main, seat);
    let env = crate::test_env::EnvVarsGuard::apply(&[
        ("AIDA_SESSION_ROLE", Some(seat)),
        (crate::gate::seat_authority::GRANT_ENV, Some(grant.as_str())),
        ("AIDA_USER", Some(crate::test_env::HERMETIC_TEST_USER)),
        ("AIDA_ROLE_INSTANCE", None),
        ("AIDA_AUTO_COMPLETE", None),
        ("AIDA_AUTO_COMPLETE_TOKEN", None),
    ]);
    let prev = crate::test_ambient::replace(Some(crate::test_ambient::Ambient {
        project_root: main.to_path_buf(),
        stdin_is_terminal: false,
        stdout_is_terminal: false,
        stderr_is_terminal: false,
    }));
    Seat {
        env: Rc::new(RefCell::new(env)),
        prev,
    }
}

fn before_write(hook: impl FnOnce() + 'static) {
    fold::BEFORE_WRITE.with(|h| *h.borrow_mut() = Some(Box::new(hook)));
}

/// No staged lease is left behind in the lease directory.
fn assert_no_staging(main: &Path) {
    let staged: Vec<_> = std::fs::read_dir(crate::leases::leases_dir(main))
        .into_iter()
        .flatten()
        .flatten()
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .filter(|n| n.contains(".fold."))
        .collect();
    assert!(staged.is_empty(), "{staged:?}");
}

#[test]
fn task_3870_fold_needs_the_same_advisor_grant_at_the_lease_write() {
    let p = project();
    {
        let _seat = seat(&p.fx.main, "implementer");
        let err = refused(&p, "--fold TASK-938702");
        assert!(
            err.contains("this session holds a implementer grant"),
            "{err}"
        );
    }
    // Revoked after the lease is staged, before the locked rename: only the
    // check under the grant-record lock sees it.
    let _ambient = advisor(&p.fx.main);
    before_write(|| assert!(crate::gate::seat_authority::revoke_current().unwrap()));
    let err = refused(&p, "--fold TASK-938702");
    assert!(err.contains("no longer holds at the lease write"), "{err}");
    assert!(err.contains("revoked"), "{err}");
    assert!(lead_lease(&p.fx.main).is_none());
    assert_no_staging(&p.fx.main);
}

/// The same grant, still unrevoked and unexpired, loses its process binding
/// before the lease write. The locked check reads only lifetime and seat, so
/// the presented-grant check must refuse this one.
#[test]
fn task_3870_fold_refuses_a_grant_unbound_before_the_lease_write() {
    use crate::gate::seat_authority::{current_grant, test_support::rewrite_grant};
    let p = project();
    let _ambient = advisor(&p.fx.main);
    let main = p.fx.main.clone();
    before_write(move || {
        let id = current_grant(&main).expect("valid until here").id;
        let grant = rewrite_grant(&id, |g| g.binding.clear());
        assert!(grant.revoked_at.is_none() && grant.expires_at > chrono::Utc::now());
    });
    let err = refused(&p, "--fold TASK-938702");
    assert!(err.contains("no longer holds at the lease write"), "{err}");
    assert!(err.contains("is refused: Unbound"), "{err}");
    let lower = err.to_lowercase();
    assert!(
        !lower.contains("revoked") && !lower.contains("expired"),
        "{err}"
    );
    assert!(lead_lease(&p.fx.main).is_none());
    assert_no_staging(&p.fx.main);
}

#[test]
fn task_3870_fold_refuses_a_grant_replaced_before_the_lease_write() {
    let p = project();
    // A different, valid advisor grant presented before final admission.
    let s = seat(&p.fx.main, "advisor");
    let (env, main) = (s.env.clone(), p.fx.main.clone());
    before_write(move || {
        let other = mint(&main, "advisor");
        env.borrow_mut()
            .set_key(crate::gate::seat_authority::GRANT_ENV, other);
    });
    let err = refused(&p, "--fold TASK-938702");
    assert!(err.contains("was replaced by"), "{err}");
    assert!(lead_lease(&p.fx.main).is_none());
    assert_no_staging(&p.fx.main);
}

#[test]
fn task_3870_fold_records_under_a_dispatch_grant() {
    let p = project();
    let _seat = seat(&p.fx.main, "dispatch");
    queue_work(&p, "--fold TASK-938702").unwrap();
    assert_eq!(lead_lease(&p.fx.main).unwrap().folded, p.keys[1..2]);
}

/// Session start finds a live lease on the scope (here one that appears
/// between admission and the start) and re-enters it: the fold refuses and
/// the held lease is left as it was.
#[test]
fn task_3870_fold_refuses_existing_session_reentry() {
    let p = project();
    let _ambient = advisor(&p.fx.main);
    let main = p.fx.main.clone();
    let tree = main.with_file_name("fold-reentry");
    fold::AFTER_ADMIT.with(|h| {
        *h.borrow_mut() = Some(Box::new(move || {
            let tree_arg = tree.to_str().unwrap();
            let out = std::process::Command::new("git")
                .current_dir(&main)
                .args(["worktree", "add", "-q", "-b", "fold-reentry", tree_arg])
                .output()
                .unwrap();
            assert!(out.status.success(), "{out:?}");
            let mut held: crate::SessionLease = toml::from_str(&format!(
                "id = \"reentry00001\"\nscope = \"{LEAD}\"\nslug = \"s\"\nowner = \"o\"\n\
                 worktree_path = {tree_arg:?}\nbranch = \"fold-reentry\"\n\
                 started_at = \"2026-12-10T00:00:00Z\"\nhostname = \"h\"\n"
            ))
            .unwrap();
            held.creator_pid = Some(std::process::id());
            let path = crate::leases::lease_path(&main, &held.id);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, toml::to_string(&held).unwrap()).unwrap();
        }))
    });
    let err = format!("{:#}", queue_work(&p, "--fold TASK-938702").unwrap_err());
    assert!(
        err.contains(&format!(
            "--fold needs a fresh lease for {LEAD}; session reentry0 already holds the scope"
        )),
        "{err}"
    );
    let leases: Vec<_> = crate::list_leases(&p.fx.main)
        .into_iter()
        .filter(|l| l.scope == LEAD)
        .collect();
    assert_eq!(leases.len(), 1, "{leases:?}");
    assert_eq!(leases[0].id, "reentry00001");
    assert!(leases[0].folded.is_empty());
}

/// A queued lead whose entry routes to another scope: the fold binds to the
/// lead, so the start for the other scope refuses and writes no lease.
#[test]
fn task_3870_fold_refuses_a_route_to_another_scope() {
    let p = project();
    let _ambient = advisor(&p.fx.main);
    let other_lead = "TASK-938790";
    let mut r = Requirement::new("routed".into(), String::new());
    r.spec_id = Some(other_lead.into());
    r.status = S::Approved;
    let id = p.storage.add_prepared(r).unwrap().id;
    p.storage
        .queue_add(aida_core::QueueEntry {
            user_id: crate::test_env::HERMETIC_TEST_USER.to_string(),
            requirement_id: id,
            position: 0,
            added_by: crate::test_env::HERMETIC_TEST_USER.to_string(),
            note: None,
            added_at: chrono::Utc::now(),
            for_role: None,
            for_scope: Some("TASK-938703".into()),
            for_session: None,
            added_by_machine: None,
        })
        .unwrap();
    let line = format!(
        "aida queue work {other_lead} --no-launch --no-pull --role implementer --fold TASK-938702"
    );
    let cli = crate::TEST_CLI
        .try_parse_from(line.split_whitespace())
        .unwrap();
    let args = cli.command.registered::<crate::queue_cmd::QueueArgs>();
    let store = p.fx.main.join(".aida-store");
    let err = crate::queue_cmd::handle_queue_command(&args.inner, &p.storage, &store);
    let err = format!("{:#}", err.unwrap_err());
    assert!(
        err.contains(&format!(
            "--fold needs a fresh lease for {other_lead}; this lease is for TASK-938703"
        )),
        "{err}"
    );
    let leases = crate::list_leases(&p.fx.main);
    assert!(
        !leases
            .iter()
            .any(|l| l.scope.eq_ignore_ascii_case("TASK-938703")),
        "{leases:?}"
    );
}

/// The resume the interactive picker chose (stood in for by its hook) never
/// writes a fresh lease, so the fold refuses before any lease work.
#[test]
fn task_3870_fold_refuses_a_picked_resume() {
    let p = project();
    let _ambient = advisor(&p.fx.main);
    fold::PICKED_RESUME
        .with(|r| *r.borrow_mut() = Some("019e45cf-acea-73c1-9476-000000000000".into()));
    let err = refused(&p, "--fold TASK-938702");
    fold::PICKED_RESUME.with(|r| r.borrow_mut().take());
    assert!(
        err.contains(&format!(
            "--fold needs a fresh lease for {LEAD}; a resumed session keeps its existing lease"
        )),
        "{err}"
    );
    assert!(lead_lease(&p.fx.main).is_none());
}

#[test]
fn task_3870_a_pending_fold_refuses_a_lease_for_another_scope() {
    let p = project();
    let _ambient = advisor(&p.fx.main);
    // No lease is written here, so the grant is never rechecked.
    let _p = fold::Pending::install(
        LEAD,
        &["TASK-938702".into()],
        ("g".into(), "advisor".into()),
    )
    .unwrap();
    fold::admit(|| p.storage.load()).unwrap();
    let store = p.storage.load().unwrap();
    let err = fold::take_for(Some(&store), "TASK-938703")
        .unwrap_err()
        .to_string();
    assert!(err.contains("needs a fresh lease for TASK-938700"), "{err}");
    assert_eq!(fold::take_for(Some(&store), LEAD).unwrap(), p.keys[1..2]);
}

/// The lease schema as it stood before the fold list (pinned copy of the old
/// `SessionLease`: same fields, same Serde attributes, no `folded`).
#[derive(serde::Serialize, serde::Deserialize)]
struct OldSessionLease {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    holder_record: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pid_namespace: Option<u64>,
    id: String,
    scope: String,
    slug: String,
    owner: String,
    worktree_path: std::path::PathBuf,
    branch: String,
    started_at: chrono::DateTime<chrono::Utc>,
    hostname: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    role: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    creator_pid: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    creator_pid_start_time: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    active_pid: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    active_pid_start_time: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    creator_pid_ns: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    active_pid_ns: Option<String>,
    #[serde(default)]
    cargo_target_dir: Option<std::path::PathBuf>,
    #[serde(default)]
    parent_project_root: Option<std::path::PathBuf>,
    #[serde(default)]
    pr_head_sha: Option<String>,
    #[serde(default)]
    pr_base_sha: Option<String>,
    #[serde(default)]
    pr_base_ref: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    zen_intent_token: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    escalated_to_human: Option<chrono::DateTime<chrono::Utc>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    parent_branch: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    parent_branch_sha: Option<String>,
    #[serde(default)]
    review_verb: bool,
    #[serde(default)]
    claim_verb: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    manual_enter_at: Option<chrono::DateTime<chrono::Utc>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    interrupted_at: Option<chrono::DateTime<chrono::Utc>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    interrupted_reason: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    ending_retained_at: Option<chrono::DateTime<chrono::Utc>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    ending_retained_reason: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    driver: Option<String>,
    #[serde(
        default,
        skip_serializing_if = "crate::seat_clone::TreeKind::is_worktree"
    )]
    tree_kind: crate::seat_clone::TreeKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    child_grant_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    vendor_session_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    lane_jobs: Option<crate::lane_job::RunnerRecord>,
}

/// A real lease emitted with a fold list, read by the pre-change schema: every
/// ordinary field survives, and the old reader's typed rewrite drops only the
/// fold list.
#[test]
fn task_3870_an_old_reader_keeps_every_field_but_the_fold_list() {
    let p = project();
    let _ambient = advisor(&p.fx.main);
    queue_work(&p, "--fold TASK-938702,TASK-938703").unwrap();
    let lease = lead_lease(&p.fx.main).expect("a fresh lease");
    let emitted =
        std::fs::read_to_string(crate::leases::lease_path(&p.fx.main, &lease.id)).unwrap();
    assert!(emitted.contains("folded"), "{emitted}");
    let old: OldSessionLease = toml::from_str(&emitted).expect("the old reader takes it");
    assert_eq!(
        (old.id.as_str(), old.scope.as_str()),
        (lease.id.as_str(), LEAD)
    );
    let rewritten: crate::SessionLease = toml::from_str(&toml::to_string(&old).unwrap()).unwrap();
    let mut expected = lease.clone();
    expected.folded.clear();
    assert_eq!(rewritten, expected);
    assert_eq!(lease.folded, p.keys[1..3]);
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
