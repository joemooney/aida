//! TASK-3870 S1a: `aida queue work SPEC --fold A,B` records the folded specs'
//! store keys on the fresh lease it writes; `[lanes] fold_ownership` reserves them.
// trace:TASK-3870 | ai:claude
use super::orphan_reentry_tests::{
    adopt_as, dead_pid, orphaned_worktree, queued_scope, start, write_lease,
};
use super::tests::{fixture, git_ok};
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

/// STORY-4458: revoked, then put away, before the lease write. To the
/// presented check `PutAway` is a missing record, not a revocation to pass
/// on to the locked check: it refuses there, as for `Unreadable`, and no
/// lease is written.
// trace:STORY-4458 | ai:claude
#[test]
fn story_4458_fold_writes_no_lease_for_an_archived_grant() {
    use crate::gate::seat_authority::{current_grant, grant_archive_dir, grant_dir};
    let p = project();
    let _ambient = advisor(&p.fx.main);
    let main = p.fx.main.clone();
    before_write(move || {
        let id = current_grant(&main).expect("valid until here").id;
        assert!(crate::gate::seat_authority::revoke_current().unwrap());
        let to = grant_archive_dir().unwrap().join(&id[..2]);
        std::fs::create_dir_all(&to).unwrap();
        let name = format!("{id}.json");
        std::fs::rename(grant_dir().unwrap().join(&name), to.join(&name)).unwrap();
    });
    let err = refused(&p, "--fold TASK-938702");
    assert!(err.contains("no lease was written"), "{err}");
    assert!(err.contains("is refused: PutAway(Some(Revoked"), "{err}");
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
            advisor_scope_stamp: None,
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

/// Writes the project's config with `value` in its `[lanes]` table.
fn lanes(main: &Path, value: &str) {
    let config = format!("store_path = \".aida-store\"\n[lanes]\n{value}\n");
    crate::test_env::write_project_config_fixture(main, &config);
}

/// Ownership switched on in the project's config; clears the hooks on drop.
struct Owned;

impl Owned {
    fn on(main: &Path) -> Self {
        lanes(main, "fold_ownership = true");
        Owned
    }
}

impl Drop for Owned {
    fn drop(&mut self) {
        fold::BEFORE_LOCK.take();
        fold::WARNED.take();
    }
}

/// Another lane's lease on `scope`, its recorded owner alive or long gone.
/// Returns the lease file.
fn rival(main: &Path, scope: &str, folded: &[String], alive: bool) -> std::path::PathBuf {
    let mut lease: crate::SessionLease = toml::from_str(&format!(
        "id = \"rival0000001\"\nscope = \"{scope}\"\nslug = \"s\"\nowner = \"o\"\n\
         worktree_path = \"\"\nbranch = \"\"\nstarted_at = \"2026-12-01T00:00:00Z\"\n\
         hostname = \"h\"\nfolded = {folded:?}\n"
    ))
    .unwrap();
    let pid = if alive {
        std::process::id()
    } else {
        dead_pid()
    };
    lease.active_pid = Some(pid);
    lease.active_pid_start_time = crate::process_probe::process_start_identity(pid);
    let path = crate::leases::lease_path(main, &lease.id);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(&path, toml::to_string(&lease).unwrap()).unwrap();
    path
}

/// The real session start for `owns`, by that spelling.
fn begin(owns: &str, force: bool) -> Result<(), String> {
    start(owns, None, None, force, false).map_err(|e| format!("{e:#}"))
}

fn lead_key(p: &Project) -> String {
    let store = p.storage.load().unwrap();
    let lead = store.get_requirement_unambiguous(LEAD).unwrap().unwrap();
    lead.id.to_string()
}

/// The rival lease lands after the early check passed, so only the check in
/// `fold::publish`, under the admission lock, can see it.
#[test]
fn task_3870_ownership_is_decided_at_the_lease_write() {
    for (fold, held) in [("--fold TASK-938702", "TASK-938702"), ("", LEAD)] {
        let p = project();
        let _ambient = advisor(&p.fx.main);
        let _on = Owned::on(&p.fx.main);
        let (main, lead) = (p.fx.main.clone(), lead_key(&p));
        let key = if held == LEAD {
            lead
        } else {
            p.keys[1].clone()
        };
        fold::BEFORE_LOCK.set(Some(Box::new(move || {
            rival(&main, "TASK-938703", &[key], true);
        })));
        let err = refused(&p, fold);
        assert!(
            err.contains(&format!(
                "{held} is folded into TASK-938703's lane (session rival000); end that session to free it"
            )),
            "{err}"
        );
        assert!(lead_lease(&p.fx.main).is_none());
        assert_no_staging(&p.fx.main);
    }
}

/// Both spellings of a folded spec, `--force-claim` and `aida claim` refuse,
/// leave no tree or branch behind, and never touch the owner's lease.
#[test]
fn task_3870_ownership_refuses_a_folded_spec_by_every_spelling() {
    let p = project();
    let main = &p.fx.main;
    let _ambient = advisor(main);
    let _on = Owned::on(main);
    let path = rival(main, "TASK-938703", &p.keys[..1], true);
    let before = (std::fs::read(&path).unwrap(), git_ok(main, &["branch"]));
    let why = "TASK-77 is folded into TASK-938703's lane (session rival000)";
    for spelling in ["TASK-938701", "TASK-77"] {
        for force in [false, true] {
            let err = begin(spelling, force).unwrap_err();
            assert!(err.contains(why), "{spelling} {force}: {err}");
        }
        let err = crate::claim::handle_claim(spelling, None).unwrap_err();
        assert!(
            format!("{err:#}").contains(why),
            "claim {spelling}: {err:#}"
        );
    }
    assert_eq!(crate::list_leases(main).len(), 1);
    let after = (std::fs::read(&path).unwrap(), git_ok(main, &["branch"]));
    assert_eq!(after, before);
    // The other way round: this pickup folds the spec that lane leads.
    rival(main, "TASK-77", &[], true);
    let err = refused(&p, "--fold TASK-938701");
    assert!(
        err.contains("--fold: TASK-77 is already held by session rival000"),
        "{err}"
    );
}

#[test]
fn task_3870_ownership_ends_with_the_lane() {
    let p = project();
    let main = &p.fx.main;
    let _ambient = advisor(main);
    let _on = Owned::on(main);
    rival(main, "TASK-938703", &p.keys[..1], false);
    begin("TASK-938701", false).unwrap();

    // An orphan that folded a spec is re-entered by its own lane, which folds
    // the same spec again.
    let mut orphan = orphaned_worktree(main, LEAD);
    orphan.folded = p.keys[1..2].to_vec();
    write_lease(main, &orphan);
    let grant = crate::gate::seat_authority::current_grant(main).unwrap().id;
    let folds = ["TASK-938702".to_string()];
    let _p = fold::Pending::install(LEAD, &folds, (grant, "advisor".into())).unwrap();
    fold::admit(|| p.storage.load()).unwrap();
    adopt_as(LEAD, &orphan.branch, &orphan.worktree_path, false).unwrap();
    let lease = lead_lease(main).unwrap();
    assert_ne!(lease.id, orphan.id);
    assert_eq!(lease.folded, orphan.folded);
    // That exemption holds even while the orphan still reads as retained.
    let (leases, wanted) = ([orphan.clone()], ("lead", &orphan.folded[..]));
    let owner = |own| fold::owner_of(&leases, wanted, str::to_string, own, |_, _| true);
    assert!(owner(None).is_some() && owner(Some(&orphan.id)).is_none());
}

/// With nothing folded, today's gate alone decides: the same outcome on and off.
#[test]
fn task_3870_ownership_leaves_lead_against_lead_alone() {
    let outcome = |on: bool| {
        let p = project();
        let _ambient = advisor(&p.fx.main);
        let _on = on.then(|| Owned::on(&p.fx.main));
        rival(&p.fx.main, "TASK-938701", &[], true);
        let plain = begin("TASK-938701", false);
        (plain, begin("TASK-77", false), begin("TASK-938701", true))
    };
    let off = outcome(false);
    assert!(off.0.as_ref().unwrap_err().contains("already claimed"));
    assert!(off.2.is_ok(), "{off:?}");
    assert_eq!(outcome(true), off);
}

/// Evidence that cannot be read, or no lock to decide under: a fold refuses,
/// an ordinary pickup goes on with one warning.
#[test]
fn task_3870_ownership_with_weak_evidence() {
    use crate::agent_launch::codex_bg_receipt::runtime_dir;
    for (unlocked, why) in [(false, "torn"), (true, "no runtime directory")] {
        let p = project();
        let _ambient = advisor(&p.fx.main);
        let _on = Owned::on(&p.fx.main);
        if unlocked {
            let dir = runtime_dir(&p.fx.main).unwrap();
            std::fs::remove_dir_all(&dir).unwrap();
            std::fs::write(&dir, "").unwrap();
        } else {
            let torn = crate::leases::lease_path(&p.fx.main, "torn");
            std::fs::create_dir_all(torn.parent().unwrap()).unwrap();
            // It names another scope: one that names none stops a launch anyway.
            std::fs::write(torn, "scope = \"X\"\nid = ").unwrap();
        }
        let err = refused(&p, "--fold TASK-938702");
        assert!(err.contains("folds cannot be fully checked"), "{err}");
        assert!(err.contains(why), "{err}");
        begin(LEAD, false).unwrap();
        assert!(lead_lease(&p.fx.main).is_some());
        let warned = fold::WARNED.take();
        assert!(warned.len() == 1 && warned[0].contains(why), "{warned:?}");
        // The MCP claim says it in its result text, never through `warn`.
        let text = crate::mcp::claim_task(&p.fx.main, "TASK-938704").unwrap();
        assert!(text.starts_with("claimed: lease_id="), "{text}");
        assert!(text.contains("\nwarning: ") && text.contains(why), "{text}");
        assert!(fold::WARNED.take().is_empty());
        // A review and a direct launch go on too, with one warning in all.
        let (main, mode) = (&p.fx.main, crate::ReviewLeaseConflictMode::AutoReleaseStale);
        drop(crate::acquire_review_lease_with_mode(main, "TASK-938705", "b", mode).unwrap());
        assert_eq!(fold::WARNED.with_borrow(Vec::len), 1);
        let (role, spec) = (Some("implementer"), Some("TASK-938705"));
        let launch = || crate::agent_launch::preflight_agent_launch_lease(main, role, spec, None);
        assert!(launch().unwrap().is_none());
        let warned = fold::WARNED.take();
        assert!(warned.len() == 1 && warned[0].contains(why), "{warned:?}");
        launch().unwrap();
        assert_eq!(fold::WARNED.take(), warned);
    }
    // The store as session start and `--fold` see it when it cannot be loaded.
    let p = project();
    let _on = Owned::on(&p.fx.main);
    let run = |folded| {
        let check = fold::Check::new(&p.fx.main, (LEAD, folded), None, || None);
        check.unwrap().unwrap().run()
    };
    let why = "the requirement store cannot be read";
    let err = run(&p.keys[1..2]).unwrap_err().to_string();
    assert!(err.starts_with("--fold") && err.contains(why), "{err}");
    assert!(run(&[]).unwrap().unwrap().contains(why));
}

/// The project's config alone switches ownership: what a real `--fold` pickup
/// prints, and whether the folded spec can still be picked up.
#[test]
fn task_3870_ownership_is_switched_by_the_project_config() {
    for (value, on) in [
        ("", false),
        ("fold_ownership = false", false),
        ("fold_ownership = true", true),
    ] {
        let p = project();
        let _ambient = advisor(&p.fx.main);
        lanes(&p.fx.main, value);
        queue_work(&p, "--fold TASK-938702").unwrap();
        let means = match on {
            true => {
                "reserved in this clone for up to 30 minutes until the agent starts, \
                 then while it runs"
            }
            false => fold::RESERVES_NOTHING,
        };
        let said = format!("folded TASK-938702 into this lane's lease: {means}");
        assert_eq!(fold::SAID.take(), said, "{value}");
        let other = begin("TASK-938702", true);
        assert_eq!(other.is_err(), on, "{value}: {other:?}");
        let why = format!("TASK-938702 is folded into {LEAD}'s lane");
        assert!(other.err().is_none_or(|e| e.contains(&why)));
    }
}

/// A switch that cannot be read refuses `--fold` by name; an ordinary pickup of
/// a folded spec starts as with ownership off.
#[test]
fn task_3870_ownership_refuses_a_broken_switch_by_name() {
    let p = project();
    let main = &p.fx.main;
    let _ambient = advisor(main);
    rival(main, "TASK-938702", &p.keys, true);
    for (value, spec) in [
        ("", "TASK-938701"),
        ("fold_ownership = false", "TASK-938703"),
    ] {
        lanes(main, value);
        begin(spec, false).unwrap_or_else(|e| panic!("{value}: {e}"));
    }
    lanes(main, "fold_ownership = \"yes\"");
    let err = refused(&p, "--fold TASK-938704");
    let why = "[lanes] fold_ownership = \"yes\" is neither true nor false";
    assert!(err.contains(why), "{err}");
    begin("TASK-938707", false).unwrap();
    // A config that cannot be used refuses `--fold` too, and nothing else.
    let path = main.join(".aida/config.toml");
    for (body, spec, why) in [
        ("lanes = 3\n", "TASK-938706", "`lanes` is not a table"),
        ("[lanes", "TASK-938708", "cannot be read"),
        ("", "TASK-938709", "directory"),
    ] {
        std::fs::remove_file(&path).unwrap();
        match body {
            "" => std::fs::create_dir(&path).unwrap(),
            body => std::fs::write(&path, body).unwrap(),
        }
        // The broken config already costs the pickup its grant, so the check is
        // also asked directly.
        refused(&p, "--fold TASK-938704");
        let check = fold::Check::new(main, (LEAD, &p.keys[3..4]), None, || None);
        let err = check.err().expect(body).to_string();
        assert!(err.contains("[lanes] fold_ownership"), "{body}: {err}");
        assert!(err.contains(why), "{body}: {err}");
        begin(spec, true).unwrap_or_else(|e| panic!("{body}: {e}"));
    }
    assert!(lead_lease(main).is_none());
}

const AWAY: &str = "TASK-77 is folded into TASK-938703's lane (session rival000)";

/// A review of a folded spec is refused in every conflict mode, also when the
/// fold lands after the conflict sweep, by a lane that holds the admission lock
/// meanwhile: the review waits for it. A review of the lane's lead is not.
#[test]
fn task_3870_ownership_refuses_a_review_of_a_folded_spec() {
    use crate::ReviewLeaseConflictMode as Mode;
    let modes = [
        Mode::AutoReleaseStale,
        Mode::PromptBeforeRelease,
        Mode::RefuseStaleNonInteractive,
    ];
    for (mode, race) in modes.into_iter().flat_map(|m| [(m, false), (m, true)]) {
        let p = project();
        let (main, keys) = (p.fx.main.clone(), p.keys[..1].to_vec());
        let _ambient = advisor(&main);
        let _on = Owned::on(&main);
        let plant = move || drop(rival(&main, "TASK-938703", &keys, true));
        match race {
            true => {
                use crate::agent_launch::codex_bg_receipt::{runtime_dir, with_admission_lock};
                let dir = runtime_dir(&p.fx.main).unwrap();
                let (held, locked) = std::sync::mpsc::channel();
                let slow = move || {
                    held.send(()).unwrap();
                    std::thread::sleep(std::time::Duration::from_millis(500));
                    plant();
                    Ok(())
                };
                fold::BEFORE_LOCK.set(Some(Box::new(move || {
                    std::thread::spawn(move || with_admission_lock(&dir, slow).unwrap());
                    locked.recv().unwrap();
                })));
            }
            false => plant(),
        }
        let review =
            |spec: &str| crate::acquire_review_lease_with_mode(&p.fx.main, spec, "b", mode);
        let err = format!("{:#}", review("TASK-938701").err().expect("refused"));
        assert!(err.contains(AWAY), "{err}");
        assert!(
            err.ends_with("review TASK-938703 or its pull request instead"),
            "{err}"
        );
        // Only the owner's lease is there, its bytes as they were written.
        let path = crate::leases::lease_path(&p.fx.main, "rival0000001");
        let after = std::fs::read(&path).unwrap();
        rival(&p.fx.main, "TASK-938703", &p.keys[..1], true);
        assert_eq!(after, std::fs::read(&path).unwrap());
        assert_eq!(crate::list_leases(&p.fx.main).len(), 1);
        let lead = || review("TASK-938703").err().map(|e| format!("{e:#}"));
        let on = lead();
        lanes(&p.fx.main, "");
        assert_eq!(on, lead());
    }
}

#[test]
fn task_3870_ownership_refuses_a_direct_launch_of_a_folded_spec() {
    let p = project();
    let main = &p.fx.main;
    let _ambient = advisor(main);
    let path = rival(main, "TASK-938703", &p.keys[..1], true);
    let tree = main.with_file_name("a-tree");
    std::fs::create_dir(&tree).unwrap();
    let lease = std::fs::read_to_string(&path).unwrap();
    let lease = lease.replace("worktree_path = \"\"", &format!("worktree_path = {tree:?}"));
    std::fs::write(&path, lease).unwrap();
    let launch = |role, spec, cwd| {
        crate::agent_launch::preflight_agent_launch_lease(main, Some(role), Some(spec), cwd)
            .map(|lease| lease.map(|l| l.id))
            .map_err(|e| format!("{e:#}"))
    };
    let off = launch("implementer", "TASK-938703", None);
    assert_eq!(launch("implementer", "TASK-938701", None), Ok(None));
    let _on = Owned::on(main);
    for cwd in [None, Some(tree.as_path())] {
        let err = launch("implementer", "TASK-938701", cwd).unwrap_err();
        assert!(err.contains(AWAY), "{err}");
    }
    assert_eq!(launch("implementer", "TASK-938703", None), off);
    assert_eq!(launch("requester", "TASK-938701", None), Ok(None));
}

/// `claim_task` and `aida claim`: refused for a folded spec, also when the
/// fold lands right before the lock.
#[test]
fn task_3870_ownership_covers_claims() {
    let p = project();
    let main = &p.fx.main;
    let _ambient = advisor(main);
    let _on = Owned::on(main);
    let cli = || crate::claim::handle_claim("TASK-938701", None).map_err(|e| format!("{e:#}"));
    let mcp = |root: &Path| crate::mcp::claim_task(root, "TASK-77");
    let plant = || {
        let (main, keys) = (main.clone(), p.keys[..1].to_vec());
        let hook = move || drop(rival(&main, "TASK-938703", &keys, true));
        fold::BEFORE_LOCK.set(Some(Box::new(hook)));
    };
    plant();
    assert!(cli().unwrap_err().contains(AWAY));
    assert_eq!(crate::list_leases(main).len(), 1);
    std::fs::remove_dir_all(crate::leases_dir(main)).unwrap();
    plant();
    assert_eq!(
        mcp(main).unwrap(),
        "already_claimed by o (lease rival0000001 since 2026-12-01T00:00:00Z); \
         folded into TASK-938703's lane"
    );
    assert_eq!(crate::list_leases(main).len(), 1);
}

/// Claims and reviews from a linked worktree: refused where its lease folder is
/// its own or missing, and decided as anywhere else where that folder links to
/// the main checkout's. With ownership off nothing is refused.
#[test]
fn task_3870_ownership_in_a_linked_worktree() {
    let p = project();
    let main = &p.fx.main;
    let _ambient = advisor(main);
    let _on = Owned::on(main);
    let tree = main.with_file_name("claim-tree");
    let add = ["worktree", "add", "-q", "-b", "claim-tree"];
    git_ok(main, &[&add[..], &[tree.to_str().unwrap()]].concat());
    std::os::unix::fs::symlink(main.join(".aida-store"), tree.join(".aida-store")).unwrap();
    crate::test_env::write_project_config_fixture(&tree, "store_path = \".aida-store\"\n");
    let here = crate::test_ambient::Ambient {
        project_root: tree.clone(),
        stdin_is_terminal: false,
        stdout_is_terminal: false,
        stderr_is_terminal: false,
    };
    // Each route's outcome for `spec`; a review keeps its lease.
    let run = |route: usize, spec: &str| {
        let before = crate::test_ambient::replace(Some(here.clone()));
        let mode = crate::ReviewLeaseConflictMode::AutoReleaseStale;
        let out = match route {
            0 => crate::claim::handle_claim(spec, None).map_err(|e| format!("{e:#}")),
            1 => crate::mcp::claim_task(&tree, spec).and_then(|text| {
                let claimed = text.starts_with("claimed: lease_id=");
                claimed.then_some(()).ok_or(text)
            }),
            _ => crate::acquire_review_lease_with_mode(&tree, spec, "b", mode)
                .map(std::mem::forget)
                .map_err(|e| format!("{e:#}")),
        };
        crate::test_ambient::replace(before);
        out
    };
    let own = crate::leases_dir(&tree);
    for exists in [false, true] {
        if exists {
            std::fs::create_dir_all(&own).unwrap();
        }
        for (route, what) in ["claim", "claim", "review"].into_iter().enumerate() {
            let err = run(route, "TASK-77").expect_err(what);
            let why = format!(
                "fold ownership is on: a {what} made in this worktree would not be seen by \
                 other lanes; run it in {}",
                main.display()
            );
            assert_eq!(err, why);
            let written = std::fs::read_dir(&own).map_or(0, Iterator::count);
            assert_eq!((own.exists(), written), (exists, 0), "{route}");
        }
    }
    let specs = ["TASK-938704", "TASK-938705", "TASK-938706"];
    lanes(main, "");
    for (route, spec) in specs.into_iter().enumerate() {
        run(route, spec).unwrap();
        assert_eq!(crate::list_leases(&tree).len(), route + 1);
    }
    assert!(crate::list_leases(main).is_empty());

    // The link AIDA gives a lane worktree.
    lanes(main, "fold_ownership = true");
    std::fs::remove_dir_all(&own).unwrap();
    rival(main, "TASK-938703", &p.keys[..1], true);
    crate::link_worktree_runtime_state(main, &tree).unwrap();
    assert!(own.is_symlink());
    for (route, spec) in specs.into_iter().enumerate() {
        run(route, spec).unwrap();
        assert_eq!(crate::list_leases(main).len(), route + 2);
        let err = run(route, "TASK-77").unwrap_err();
        assert!(err.contains("folded into TASK-938703's lane"), "{err}");
    }
    assert_eq!(crate::list_leases(main).len(), 4);
}

/// Changes the one lease on `scope`, started `secs` ago, in its file.
fn edit(main: &Path, scope: &str, secs: i64, change: impl FnOnce(&mut crate::SessionLease)) {
    let mut leases = crate::list_leases(main).into_iter();
    let mut lease = leases.find(|l| l.scope == scope).expect(scope);
    lease.started_at = chrono::Utc::now() - chrono::Duration::seconds(secs);
    change(&mut lease);
    write_lease(main, &lease);
}

fn review(main: &Path, spec: &str) -> anyhow::Result<()> {
    let mode = crate::ReviewLeaseConflictMode::AutoReleaseStale;
    crate::acquire_review_lease_with_mode(main, spec, "b", mode).map(std::mem::forget)
}

/// A folded and has no agent yet: each route to a folded spec is refused, until
/// the 30 minutes are over.
#[test]
fn task_3870_ownership_holds_until_the_agent_starts() {
    for (secs, held) in [(10, true), (1801, false)] {
        let p = project();
        let main = &p.fx.main;
        let _ambient = advisor(main);
        let _on = Owned::on(main);
        queue_work(&p, "--fold TASK-77,TASK-938703,TASK-938704,TASK-938705").unwrap();
        edit(main, LEAD, secs, |_| {});
        let mcp = crate::mcp::claim_task(main, "TASK-938704").unwrap();
        for (route, out) in [
            begin("TASK-77", false),
            crate::claim::handle_claim("TASK-938703", None).map_err(|e| format!("{e:#}")),
            mcp.starts_with("claimed: ").then_some(()).ok_or(mcp),
            review(main, "TASK-938705").map_err(|e| format!("{e:#}")),
        ]
        .into_iter()
        .enumerate()
        {
            assert_eq!(out.is_err(), held, "{secs} {route}: {out:?}");
            let why = format!("folded into {LEAD}'s lane");
            assert!(out.err().is_none_or(|e| e.contains(&why)), "{route}");
        }
    }
}

/// The other side: `--fold B` meets B's lease. Only a pickup that waits for its
/// agent holds B; a dead claim, review or agent and a wrong clock do not.
#[test]
fn task_3870_ownership_meets_a_lane_that_waits_for_its_agent() {
    const B: &str = "TASK-938703";
    for (row, secs, held) in [
        ("pickup", 10, true),
        ("pickup", 1801, false),
        ("claim", 10, false),
        ("review", 10, false),
        ("dead agent", 10, false),
        ("future", -86400, false),
        ("interrupted", 10, false),
        ("retained ending", 10, false),
    ] {
        let p = project();
        let main = &p.fx.main;
        let _ambient = advisor(main);
        let _on = Owned::on(main);
        match row {
            "claim" => crate::claim::handle_claim(B, None).unwrap(),
            "review" => review(main, B).unwrap(),
            _ => begin(B, false).unwrap(),
        }
        edit(main, B, secs, |lease| match row {
            // As an older binary writes a review: no `active_pid`, no holder.
            "claim" | "review" => {
                (lease.active_pid, lease.holder_record) = (None, None);
                lease.creator_pid = Some(dead_pid());
            }
            "dead agent" => lease.active_pid = Some(dead_pid()),
            "interrupted" => lease.interrupted_at = Some(chrono::Utc::now()),
            "retained ending" => lease.ending_retained_at = Some(chrono::Utc::now()),
            _ => {}
        });
        let out = queue_work(&p, "--fold TASK-938703").map_err(|e| format!("{e:#}"));
        assert_eq!(out.is_err(), held, "{row} {secs}: {out:?}");
        let why = "--fold: TASK-938703 is already held by session";
        assert!(out.err().is_none_or(|e| e.contains(why)), "{row}");
    }
}

const ENDED: &str = "the reservation of TASK-77, TASK-938702 ended before this lane's agent \
                     started; work on TASK-938700 only, or pick up again with --fold";

/// A lane that folded two specs `secs` ago and has no agent.
fn waiting(p: &Project, secs: i64) -> crate::SessionLease {
    queue_work(p, "--fold TASK-77,TASK-938702").unwrap();
    edit(&p.fx.main, LEAD, secs, |l| {
        l.child_grant_id = Some("g".into())
    });
    fold::SAID.take();
    lead_lease(&p.fx.main).unwrap()
}

/// The agent recorded on a lease: `pid`, with no holder record.
fn stamped(lease: &mut crate::SessionLease, pid: Option<u32>) {
    let start = pid.and_then(crate::process_probe::process_start_identity);
    (lease.active_pid, lease.active_pid_start_time) = (pid, start);
    lease.holder_record = None;
}

/// The lease on `scope` is kept by a live session that nothing stamped.
fn unstamped(main: &Path, scope: &str, key: &str, secs: i64, pid: Option<u32>, entered: bool) {
    edit(main, scope, secs, |l| {
        stamped(l, pid);
        l.manual_enter_at = entered.then(chrono::Utc::now);
    });
    let lease = crate::list_leases(main)
        .into_iter()
        .find(|l| l.scope == scope);
    let spec = crate::gate::canon::SpecKey(key.parse().unwrap());
    let key = crate::ownership::WorkKey::Spec { spec };
    crate::ownership::reader::seed_lease_heartbeat(main, &lease.unwrap(), key, true);
}

/// A live session nothing stamped keeps a lane's own spec, never its fold list.
#[test]
fn task_3870_a_fold_list_holds_only_for_the_stamped_agent() {
    let p = project();
    let main = &p.fx.main;
    let _ambient = advisor(main);
    let _on = Owned::on(main);
    begin("TASK-938707", false).unwrap();
    unstamped(main, "TASK-938707", &p.keys[6], 1801, None, false);
    let err = refused(&p, "--fold TASK-938707");
    let why = "--fold: TASK-938707 is already held by session";
    assert!(err.contains(why), "{err}");
    queue_work(&p, "--fold TASK-938703,TASK-938705,TASK-938709").unwrap();
    let lead = lead_key(&p);
    for (spec, entered) in [("TASK-938703", false), ("TASK-938705", true)] {
        unstamped(main, LEAD, &lead, 1801, None, entered);
        begin(spec, false).unwrap();
    }
    // Its stamped agent died: the list ends at the next stamp too.
    unstamped(main, LEAD, &lead, 10, Some(dead_pid()), false);
    begin("TASK-938709", false).unwrap();
    let id = lead_lease(main).unwrap().id;
    crate::session::stamp_lease_active_pid_at(main, &id, std::process::id()).unwrap();
    assert_eq!(lead_lease(main).unwrap().folded, Vec::<String>::new());
}

/// Each way an agent is stamped: the list ends when it did not hold just before.
#[test]
fn task_3870_a_late_agent_stamp_ends_the_fold_list() {
    let p = project();
    let main = &p.fx.main;
    let _ambient = advisor(main);
    let _on = Owned::on(main);
    let lease = waiting(&p, 10);
    let me = std::process::id();
    let start = crate::process_probe::process_start_identity(me).unwrap();
    let rows = [
        (1750, None, true, true),
        (1000, None, true, false),
        (1750, None, false, false),
        (10, Some(dead_pid()), true, true),
        (10, Some(me), true, false),
    ];
    for (way, (secs, pid, on, gone)) in (0..3).flat_map(|w| rows.map(|r| (w, r))) {
        lanes(main, &format!("fold_ownership = {on}"));
        edit(main, LEAD, secs, |l| {
            stamped(l, pid);
            l.folded = lease.folded.clone();
        });
        let stamp = || match way {
            0 => crate::session::stamp_lease_active_pid_at(main, &lease.id, me),
            1 => crate::session::stamp_lease_detached_worker_at(main, &lease.id, "g", me, &start),
            _ => {
                crate::leases::adopt_spec_lease_for_subagent(main, &lease.worktree_path, Some(me));
                Ok(())
            }
        };
        stamp().unwrap();
        let after = lead_lease(main).unwrap();
        let kept = if gone { vec![] } else { lease.folded.clone() };
        let row = format!("{way} {secs} {pid:?} {on}");
        assert_eq!((after.active_pid, after.folded), (Some(me), kept), "{row}");
        assert_eq!(fold::SAID.take(), if gone { ENDED } else { "" }, "{row}");
        stamp().unwrap();
        assert_eq!(fold::SAID.take(), "", "{row}");
    }
}

/// A worktree entry waits at most 2 s for the lease lock, and never writes back
/// a lease it read before a stamp made while it waited.
#[test]
fn task_3870_a_worktree_entry_cannot_undo_a_stamp() {
    for row in ["stamp", "busy"] {
        let p = project();
        let main = p.fx.main.clone();
        let _ambient = advisor(&main);
        let _on = Owned::on(&main);
        let lease = waiting(&p, 10);
        // Held by another thread until the entry is back, at most a minute; or
        // half a second, while it stamps the lease without its list.
        let ((held, locked), (done, wait)) =
            (std::sync::mpsc::channel(), std::sync::mpsc::channel());
        let (busy, root) = (row == "busy", main.clone());
        let hold = move || {
            held.send(()).unwrap();
            if !busy {
                std::thread::sleep(std::time::Duration::from_millis(500));
                let mut stamp = lead_lease(&root).unwrap();
                (stamp.active_pid, stamp.folded) = (Some(std::process::id()), vec![]);
                write_lease(&root, &stamp);
                return Ok(true);
            }
            Ok(wait
                .recv_timeout(std::time::Duration::from_secs(60))
                .is_ok())
        };
        let main_ = main.clone();
        let holder =
            std::thread::spawn(move || crate::session::with_lease_write_lock(&main_, hold));
        locked.recv().unwrap();
        crate::worktree_gc::handle_worktree_enter(LEAD, None, None).unwrap();
        done.send(()).ok();
        assert!(holder.join().unwrap().unwrap(), "the entry waited");
        if busy {
            assert_eq!(lead_lease(&main).unwrap(), lease);
            continue;
        }
        let after = lead_lease(&main).unwrap();
        assert!(after.manual_enter_at.is_some() && after.folded.is_empty());
        assert_eq!(after.active_pid, Some(std::process::id()));
    }
}
