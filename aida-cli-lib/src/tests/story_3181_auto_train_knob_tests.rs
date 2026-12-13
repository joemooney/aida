// trace:STORY-3181 | ai:claude
use super::*;
use crate::gate::{mandate, mandate_ship::MandateCover};
use aida_core::{DatabaseBackend, ExecutionMode};

type CoverResult = std::result::Result<MandateCover, Option<MemberGateError>>;

struct Automatic(bool);
impl Automatic {
    fn enter() -> Self {
        Self(ADVISOR_LOOP.with(|v| v.replace(true)))
    }
}
impl Drop for Automatic {
    fn drop(&mut self) {
        ADVISOR_LOOP.with(|v| v.set(self.0));
    }
}

fn git(root: &Path, args: &[&str]) {
    let out = crate::test_git::git_command()
        .args(["-c", "user.name=t", "-c", "user.email=t@t"])
        .args(args)
        .current_dir(root)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

/// A main clone whose committed config is `committed`, with `worktree`
/// written over it uncommitted.
fn clone_with(committed: &str, worktree: Option<&str>) -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    let r = dir.path();
    git(r, &["init", "-q", "-b", "main"]);
    std::fs::create_dir_all(r.join(".aida")).unwrap();
    std::fs::write(r.join(".aida/config.toml"), committed).unwrap();
    git(r, &["add", "."]);
    git(r, &["commit", "-qm", "base"]);
    if let Some(body) = worktree {
        std::fs::write(r.join(".aida/config.toml"), body).unwrap();
    }
    dir
}

fn cover_at(root: &Path, read_only: bool, pr: u64, id: &str, head: (&str, &str)) -> CoverResult {
    LiveChecks {
        project_root: root,
        main_worktree: root,
        forge: &GitHubForge::new(root),
        base: "main",
        named: false,
        read_only,
        actor_probe: None,
        request_full: false,
        dry_run: false,
        released_member: None,
    }
    .mandate_cover(pr, &[id.into()], head.0, head.1)
}

fn cover(root: &Path) -> Option<MemberGateError> {
    cover_at(root, false, 7, "BUG-1", ("b", &"a".repeat(40))).unwrap_err()
}

fn refusal(error: Option<MemberGateError>) -> String {
    match error {
        Some(MemberGateError::Refused(why)) => why,
        other => panic!("expected a settled refusal naming the knob, got {other:?}"),
    }
}

#[test]
fn story3181_a_local_only_edit_does_not_turn_the_knob_on() {
    let _auto = Automatic::enter();
    let clone = clone_with(
        "[landing]\n",
        Some("[landing]\nauto_train_supervised_under_mandate = true\n"),
    );
    assert!(refusal(cover(clone.path())).contains("is off"));
}

/// The refusal reaches the member gate as a settled spec-policy refusal
/// that names the knob, so the member is ejected, not retained.
#[test]
fn story3181_the_knob_refusal_is_the_supervised_gate_reason() {
    let _auto = Automatic::enter();
    let clone = clone_with("[landing]\n", None);
    let why = refusal(Some(
        refusal_through_policy(cover(clone.path())).expect("refused"),
    ));
    assert!(
        why.contains("The mandate does not cover it") && why.contains("is off"),
        "{why}"
    );
}

fn refusal_through_policy(error: Option<MemberGateError>) -> Option<MemberGateError> {
    // Feed the cover's refusal through the supervised gate's composition
    // with one supervised record.
    let mode: crate::gate::unset_mode::EffectiveMode = Some(ExecutionMode::Drive).into();
    member_spec_policy_refusal(vec![("BUG-1".to_string(), Vec::new(), mode)], false, || {
        Err(error)
    })
}

// Reuse BUG-2406's exact-head approval and local forge transport, with a
// committed store and an advisor grant for STORY-1698's ship-held mandate.
fn drive_case(knob: bool, with_mandate: bool, check: impl FnOnce(&Fixture, Option<&str>)) {
    drive_case_at(knob, with_mandate, "car11", check);
}

// trace:STORY-3181 | ai:codex
fn drive_case_at(
    knob: bool,
    with_mandate: bool,
    member_path: &str,
    check: impl FnOnce(&Fixture, Option<&str>),
) {
    if crate::test_env::run_path_isolated_test() {
        return;
    }
    let mut fixture = Fixture::with_member_metadata(true, None, None, member_path);
    let root = fixture.root();
    if knob {
        fs::write(
            root.join(".aida/config.toml"),
            format!("{FIXTURE_CONFIG}\n[landing]\nauto_train_supervised_under_mandate = true\n"),
        )
        .unwrap();
        commit(root, "Enable automatic drive train");
        g(root, &["push", "-q", "origin", "main"]);
    }
    let store = root.join(".aida-store");
    g(&store, &["init", "-q", "-b", "aida-store"]);
    g(&store, &["config", "user.name", "Fixture"]);
    g(&store, &["config", "user.email", "store@example.invalid"]);
    let principal = mandate::operator_principal();
    let grant =
        crate::gate::seat_authority::test_support::mint_grant_for(root, &principal, "advisor", &[]);
    fixture.reenv(&[
        ("AIDA_SESSION_GRANT", Some(&grant)),
        ("AIDA_USER", Some(&principal)),
        ("AIDA_SESSION_ID", Some("fixture-independent-advisor")),
    ]);
    let root = fixture.root();
    set_mode(root, ExecutionMode::Drive);
    let mandate = with_mandate.then(|| {
        let id = plant_mandate_with_gate_paths(member_path != "car11").id;
        let path = mandate::mandate_dir().unwrap().join(format!("{id}.json"));
        let mut record: mandate::Mandate =
            serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        record.include_supervised = true;
        mandate::write_private(&path, &serde_json::to_vec(&record).unwrap()).unwrap();
        id
    });
    let _auto = Automatic::enter();
    check(&fixture, mandate.as_deref());
}

fn set_mode(root: &Path, mode: ExecutionMode) {
    let store_root = root.join(".aida-store");
    let backend = crate::test_env::home_fixture_backend(&store_root)
        .unwrap()
        .with_auto_commit(false);
    let mut store = backend.load().unwrap();
    store
        .get_requirement_by_spec_id_mut("BUG-2400")
        .unwrap()
        .execution_mode = Some(mode);
    backend.save(&store).unwrap();
    commit(&store_root, "Commit mandate evidence");
}

fn drive_cover(fixture: &Fixture, read_only: bool) -> CoverResult {
    let root = fixture.root();
    let branch = "source/BUG-2400";
    let head = g(root, &["rev-parse", branch]);
    cover_at(root, read_only, 11, "BUG-2400", (branch, &head))
}

#[test]
fn t1_knob_off_refuses_before_mandate_collection() {
    drive_case(false, true, |f, _| {
        for read_only in [false, true] {
            assert!(refusal(drive_cover(f, read_only).unwrap_err()).contains("is off"));
        }
        assert!(!f.root().join("transport-calls").exists());
    });
}

#[test]
fn t2_knob_on_still_requires_a_mandate() {
    drive_case(true, false, |f, _| {
        for read_only in [false, true] {
            let result = drive_cover(f, read_only);
            assert!(matches!(result, Err(None)), "{result:?}");
            let mode = Some(ExecutionMode::Drive).into();
            let why = member_spec_policy_refusal(
                vec![("BUG-2400".into(), Vec::new(), mode)],
                false,
                || result.map(|_| ()),
            );
            assert!(refusal(why).contains("BUG-2400 is marked drive: its merge needs a human at a terminal or an active mandate"));
        }
    });
}

#[test]
fn t7_live_mandate_covers_drive_in_both_paths() {
    drive_case(true, true, |f, mandate| {
        for read_only in [false, true] {
            let cover = drive_cover(f, read_only).unwrap();
            assert_eq!(Some(cover.id.as_str()), mandate);
        }
        prepare_scan(f);
        let prescan = AutomaticPrescan::load(f.root()).unwrap().unwrap();
        prescan.admits(11).unwrap();
    });
}

// trace:STORY-3181 | ai:codex
fn prepare_scan(f: &Fixture) {
    let root = f.root();
    let mut state = transport_state(f);
    let head = state["prs"]["11"]["headRefOid"].as_str().unwrap();
    g(f._origin.path(), &["update-ref", "refs/pull/11/head", head]);
    state["prs"]["11"]["author"] = json!({"login": "fixture-implementer"});
    save(root, &state);
}

// trace:STORY-3181 | ai:codex
fn transport_state(f: &Fixture) -> Value {
    serde_json::from_slice(&fs::read(f.root().join("transport.json")).unwrap()).unwrap()
}

#[test]
fn t8_rereads_modes_at_each_gate() {
    drive_case(true, true, |f, _| {
        drive_cover(f, false).unwrap();
        set_mode(f.root(), ExecutionMode::Guided);
        assert!(refusal(drive_cover(f, false).unwrap_err()).contains("BUG-2400 is guided"));
    });
}

// trace:STORY-3181 | ai:codex
#[test]
fn story_3181_human_clearance_requires_a_supervised_mandate() {
    drive_case(true, true, |f, id| {
        use crate::gate::merge_hold_core as hold;
        let root = f.root();
        let head = g(root, &["rev-parse", "source/BUG-2400"]);
        let record = hold_on(11, &head);
        hold::place_hold(root, &record).unwrap();
        hold::release_hold_by(root, &record, "human:joe", None).unwrap();
        crate::events::emit(
            &hold::hold_store_root(root),
            &crate::events::Event::new(
                None,
                "",
                crate::events::EventKind::MergeHoldChanged {
                    pr: 11,
                    placed: false,
                    reason: Some("fixture clearance".into()),
                    principal: Some("human:joe".into()),
                    human_attested: true,
                },
            ),
        );
        let path = mandate::mandate_dir()
            .unwrap()
            .join(format!("{}.json", id.unwrap()));
        let mut record: mandate::Mandate =
            serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        assert!(!drive_cover(f, false).unwrap().supervised_by_mode);
        record.include_supervised = false;
        mandate::write_private(&path, &serde_json::to_vec(&record).unwrap()).unwrap();
        assert!(matches!(drive_cover(f, false), Err(None)));
        fs::remove_file(path).unwrap();
        assert!(matches!(drive_cover(f, false), Err(None)));
    });
}

// trace:STORY-3181 | ai:codex
#[test]
fn story_3181_mode_flip_during_mandate_collection_refuses() {
    drive_case(true, true, |f, _| {
        let store = f.root().join(".aida-store");
        let drive = g(&store, &["rev-parse", "HEAD"]);
        set_mode(f.root(), ExecutionMode::Guided);
        let guided = g(&store, &["rev-parse", "HEAD"]);
        g(&store, &["reset", "--hard", &drive]);
        let mut state = transport_state(f);
        state["guided_head"] = json!(guided);
        save(f.root(), &state);
        let result = drive_cover(f, false);
        assert!(
            matches!(&result, Err(Some(MemberGateError::Unavailable(why))) if why.contains("changed during mandate collection")),
            "{result:?}"
        );
        assert_eq!(g(&store, &["rev-parse", "HEAD"]), guided);
    });
}

// trace:STORY-3181 | ai:codex
#[test]
fn story_3181_stopped_mandate_refuses_at_final_merge() {
    drive_case(true, true, |f, id| {
        prepare_scan(f);
        let forge = GitHubForge::new(f.root());
        let mut live = f.live(&forge);
        let member = live.gate(11).unwrap();
        let base = live.fetch_main().unwrap();
        let train = live.build(&base, &[member]).unwrap();
        let change = live.open(&train, "train/story3181").unwrap();
        let tombstone = mandate::mandate_dir()
            .unwrap()
            .join(format!("{}.stopped", id.unwrap()));
        let mut state = transport_state(f);
        state["final_base"] = json!("main");
        state["stop_mandate"] = json!(tombstone);
        save(f.root(), &state);
        let lease = live.lease(change.id).unwrap();
        let error = live
            .merge_verified(&change, &train, lease.as_ref())
            .unwrap_err();
        let why = format!("{error:#}");
        assert!(why.contains("automatic train mandate"), "{why}");
        assert!(tombstone.exists());
        assert!(calls(f.root()).is_empty());
    });
}

// trace:STORY-3181 | ai:codex
#[test]
fn story_3181_protected_path_refuses_in_prescan_and_live_gate() {
    let path = "aida-cli-lib/src/gate/fixture.rs";
    drive_case_at(true, true, path, |f, _| {
        prepare_scan(f);
        let forge = GitHubForge::new(f.root());
        let live = f.live(&forge).gate(11).unwrap_err();
        let prescan = AutomaticPrescan::load(f.root()).unwrap().unwrap();
        let preview = refusal(Some(prescan.admits(11).unwrap_err()));
        for why in [live, preview] {
            assert!(
                why.contains(&format!("it changes the protected path {path}")),
                "{why}"
            );
        }
    });
}
