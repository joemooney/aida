// trace:BUG-2727 | ai:codex
use super::bug_2702_promotion_cover_tests::{active_mandate, git, plant, Fixture, MANDATE_ID};
use super::preview_ship_cover;
use std::path::Path;

const BRANCH: &str = "promote/integration-23";
const REMOTE_TITLE: &str = "ship (TASK-3841)";
const NODE_ID: &str = "TASK-dba5aefa4a8f4b11ae8f4609ac7dd19a-1217";

fn fixture(run: impl FnOnce(&Fixture, &Path)) {
    if crate::test_env::run_path_isolated_test() {
        return;
    }
    let _transport = crate::review_pr_transport_fixture();
    let fx = Fixture::new();
    let gh = fx.root.join("gh-stub");
    let _ambient = crate::test_env::AmbientGuard::hermetic_with_seat_and(
        &fx.root,
        "advisor",
        &[],
        &[
            ("USER", Some(crate::test_env::HERMETIC_TEST_USER)),
            ("AIDA_TEST_GH_BINARY", gh.to_str()),
            ("AIDA_CONTAINED", None),
            ("AIDA_SESSION_ID", Some("advisor-2727")),
        ],
    );
    plant(&active_mandate());
    fx.approve();
    use crate::gate::merge_hold_core as hold;
    hold::place_hold(
        &fx.root,
        &hold::typed_hold(42, hold::HoldReasonKind::Supervision, "review", None),
    )
    .unwrap();
    let store = fx.root.join(".aida-store");
    commit(&store);
    git(&store, &["branch", "-M", "main"]);
    let origin = fx.root.join("origin.git");
    git(&fx.root, &["init", "--bare", origin.to_str().unwrap()]);
    git(
        &store,
        &["remote", "add", "origin", origin.to_str().unwrap()],
    );
    run(&fx, &store);
}

fn commit(store: &Path) -> String {
    git(store, &["add", "-A"]);
    git(
        store,
        &[
            "-c",
            "maintenance.auto=false",
            "-c",
            "gc.auto=0",
            "commit",
            "--allow-empty",
            "-qm",
            "store fixture",
        ],
    );
    git(store, &["rev-parse", "HEAD"])
}

fn push(store: &Path) {
    git(
        store,
        &[
            "-c",
            "maintenance.auto=false",
            "-c",
            "gc.auto=0",
            "push",
            "origin",
            "HEAD",
        ],
    );
}

fn object(store: &Path, id: &str, agreed_id: Option<&str>) {
    let path = store.join(aida_core::object_store::relative_object_path(id).unwrap());
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    let mut req = aida_core::Requirement::new(id.into(), "fixture".into());
    req.req_type = aida_core::RequirementType::Task;
    req.execution_mode = Some(aida_core::ExecutionMode::Drive);
    req.spec_id = Some(id.into());
    req.agreed_id = agreed_id.map(str::to_owned);
    std::fs::write(path, serde_yaml::to_string(&req).unwrap()).unwrap();
}

fn remote_only(store: &Path) -> String {
    object(store, "TASK-3841", None);
    let remote = commit(store);
    push(store);
    git(store, &["reset", "--hard", "HEAD^"]);
    git(store, &["update-ref", "-d", "refs/remotes/origin/main"]);
    remote
}

#[test]
fn bug_2727_agreed_id_and_padded_trailer_resolve() {
    fixture(|fx, store| {
        object(store, NODE_ID, Some("TASK-3835"));
        commit(store);
        for title in ["ship (TASK-3835)", "ship (TASK-03835)"] {
            assert_eq!(fx.ship_cover(BRANCH, title).unwrap().id, MANDATE_ID);
        }
    });
}

#[test]
fn bug_2727_ship_pulls_origin_only_spec() {
    fixture(|fx, store| {
        let remote = remote_only(store);
        assert_eq!(fx.ship_cover(BRANCH, REMOTE_TITLE).unwrap().id, MANDATE_ID);
        assert_eq!(git(store, &["rev-parse", "HEAD"]), remote);
    });
}

#[test]
fn bug_2727_preview_never_pulls() {
    fixture(|fx, store| {
        remote_only(store);
        let before = git(store, &["rev-parse", "HEAD"]);
        let status = git(store, &["status", "--porcelain"]);
        fx.forge(BRANCH, REMOTE_TITLE);
        let root = &fx.root;
        let ids = ["TASK-3841".into()];
        let why = preview_ship_cover(root, root, root, 42, &ids, BRANCH, &fx.head)
            .unwrap_err()
            .message(42);
        assert!(
            why.contains("TASK-3841") && why.contains("aida db sync --pull"),
            "{why}"
        );
        assert_eq!(git(store, &["rev-parse", "HEAD"]), before);
        assert_eq!(git(store, &["status", "--porcelain"]), status);
    });
}

#[test]
fn bug_2727_refusal_names_every_missing_id_and_both_heads() {
    fixture(|fx, store| {
        object(store, NODE_ID, Some("TASK-3835"));
        let remote = commit(store);
        push(store);
        let local = commit(store);
        let why = fx
            .ship_cover(BRANCH, "ship (TASK-3835 STORY-998 STORY-999)")
            .unwrap_err()
            .message(42);
        for part in [
            "STORY-998",
            "STORY-999",
            &local[..12],
            &remote[..12],
            "aida db sync --pull",
        ] {
            assert!(why.contains(part), "missing {part} in {why}");
        }
    });
}

#[test]
fn bug_2727_pull_failure_refuses() {
    for diverged in [false, true] {
        fixture(|fx, store| {
            remote_only(store);
            let local = commit(store);
            if !diverged {
                git(store, &["remote", "set-url", "origin", "../missing"]);
            }
            let why = fx.ship_cover(BRANCH, REMOTE_TITLE).unwrap_err().message(42);
            assert!(
                why.contains("TASK-3841") && why.contains("store pull failed"),
                "{why}"
            );
            assert_eq!(git(store, &["rev-parse", "HEAD"]), local);
        });
    }
}

#[test]
fn bug_2727_ambiguous_agreed_id_refuses() {
    fixture(|fx, store| {
        for id in [NODE_ID, "TASK-1218"] {
            object(store, id, Some("TASK-3835"));
        }
        commit(store);
        push(store);
        let why = fx
            .ship_cover(BRANCH, "ship (TASK-3835)")
            .unwrap_err()
            .message(42);
        assert!(why.contains("Unresolved spec IDs TASK-3835"), "{why}");
    });
}

#[test]
fn bug_2727_local_specs_skip_fetch_on_diverged_store() {
    fixture(|fx, store| {
        remote_only(store);
        object(store, "TASK-3835", None);
        let local = commit(store);
        assert_eq!(
            fx.ship_cover(BRANCH, "ship (TASK-3835)").unwrap().id,
            MANDATE_ID
        );
        assert_eq!(git(store, &["rev-parse", "HEAD"]), local);
        assert_eq!(git(store, &["for-each-ref", "refs/remotes/origin"]), "");
    });
}
