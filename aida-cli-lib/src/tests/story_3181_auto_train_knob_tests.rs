// trace:STORY-3181 | ai:claude
use super::*;
use crate::gate::{mandate, mandate_ship::MandateCover};
use crate::pr_train::verified::{judge_transport_cover, TransportCover};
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
    drive_case_env(knob, with_mandate, member_path, &[], check);
}

// trace:STORY-3181 | ai:codex
fn drive_case_env(
    knob: bool,
    with_mandate: bool,
    member_path: &str,
    env: &[(&'static str, Option<&str>)],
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
    let mut pairs = env.to_vec();
    pairs.extend([
        ("AIDA_SESSION_GRANT", Some(grant.as_str())),
        ("AIDA_USER", Some(&principal)),
        ("AIDA_SESSION_ID", Some("fixture-independent-advisor")),
    ]);
    fixture.reenv(&pairs);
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
thread_local! {
    /// The expiry [`soon`] gave out; "late hold reads done" waits for it.
    static SOON: std::cell::Cell<Option<chrono::DateTime<chrono::Utc>>> = const { std::cell::Cell::new(None) };
}

fn soon() -> chrono::DateTime<chrono::Utc> {
    let end = chrono::Utc::now() + chrono::Duration::seconds(6);
    SOON.set(Some(end));
    end
}

// trace:STORY-3181 | ai:codex
struct MergeCheckpoint;

impl MergeCheckpoint {
    fn install(mut on_attempt: impl FnMut(usize) + 'static) -> Self {
        let mut attempts = 0;
        journal::AFTER_CHECKPOINT.set(Some(Box::new(move |label| {
            if label == "GitHub merge attempt" {
                attempts += 1;
                on_attempt(attempts);
            } else if label == "late hold reads done" {
                while let Some(left) = SOON
                    .get()
                    .and_then(|end| (end - chrono::Utc::now()).to_std().ok())
                {
                    std::thread::sleep(left);
                }
                SOON.set(None);
            }
        })));
        Self
    }

    fn stop_on(id: &str, attempt: usize) -> Self {
        let tombstone = mandate::mandate_dir()
            .unwrap()
            .join(format!("{id}.stopped"));
        Self::install(move |count| {
            if count == attempt {
                mandate::write_private(&tombstone, b"").unwrap();
            }
        })
    }
}

impl Drop for MergeCheckpoint {
    fn drop(&mut self) {
        journal::AFTER_CHECKPOINT.set(None);
    }
}

fn late_cover_merge(
    f: &Fixture,
    release: Option<MandateCover>,
    before_merge: impl FnOnce(&Built),
) -> Result<()> {
    if ADVISOR_LOOP.get() {
        prepare_scan(f);
    }
    let root = f.root();
    let forge = GitHubForge::new(root);
    let mut live = f.live(&forge);
    let member = live.gate(11).unwrap();
    let base = live.fetch_main().unwrap();
    let mut train = live.build(&base, &[member]).unwrap();
    let change = live.open(&train, "train/story3181-late").unwrap();
    if let Some(cover) = release {
        use crate::gate::merge_hold_core as hold;
        let member = &mut train.cars[0].member;
        assert!(member.cover.is_none());
        let record = hold_on(11, &member.head);
        hold::place_hold(root, &record).unwrap();
        hold::release_hold_under_mandate(root, &record, &cover.principal, &cover.id, None).unwrap();
        member.release = Some(cover);
    }
    let lease = live.lease(change.id).unwrap();
    before_merge(&train);
    live.merge_verified(&change, &train, lease.as_ref())
}

fn late_cover_refusal(result: Result<()>, reason: &str) {
    let error = result.expect_err("expected late mandate refusal");
    let why = format!("{error:#}");
    assert!(
        why.contains("car #11") && why.contains(reason) && why.contains("before the merge call"),
        "{why}"
    );
}

#[test]
fn story_3181_late_cover_stops_an_automatic_train() {
    drive_case(true, true, |f, id| {
        let mut state = transport_state(f);
        state["final_base"] = json!("main");
        save(f.root(), &state);
        let _hook = MergeCheckpoint::stop_on(id.unwrap(), 1);
        late_cover_refusal(late_cover_merge(f, None, |_| {}), "expired, was revoked");
        assert!(calls(f.root()).is_empty());
    });
}

#[test]
fn story_3181_late_cover_stops_a_manual_train() {
    if crate::test_env::run_path_isolated_test() {
        return;
    }
    let f = Fixture::new(true);
    let cover = plant_mandate();
    let _hook = MergeCheckpoint::stop_on(&cover.id, 1);
    late_cover_refusal(
        late_cover_merge(&f, Some(cover), |_| {}),
        "expired, was revoked",
    );
    assert!(calls(f.root()).is_empty());
}

#[test]
fn story_3181_late_cover_reads_again_on_a_retry() {
    drive_case(true, true, |f, id| {
        let gh = GH.replace("s['prs']['11']['headRefOid']='f'*40", "pass");
        assert_ne!(gh, GH);
        crate::test_exec::write_executable(&f.root().join("bin/gh"), gh);
        let mut state = transport_state(f);
        state["retry"] = json!(true);
        save(f.root(), &state);
        let _hook = MergeCheckpoint::stop_on(id.unwrap(), 2);
        late_cover_refusal(late_cover_merge(f, None, |_| {}), "expired, was revoked");
        assert_eq!(calls(f.root()).len(), 1);
    });
}

// trace:STORY-3181 | ai:codex
#[test]
fn story_3181_late_cover_reads_holds_last() {
    use crate::gate::merge_hold_core as hold;
    for pr in [11, 77] {
        drive_case(true, true, |f, _| {
            let root = f.root().to_owned();
            let mut hook = None;
            let result = late_cover_merge(f, None, |train| {
                let head = if pr == 11 {
                    &train.cars[0].member.head
                } else {
                    &train.tip
                };
                let record = hold_on(pr, head);
                hook = Some(MergeCheckpoint::install(move |_| {
                    hold::place_hold(&root, &record).unwrap();
                }));
            });
            let why = format!("{:#}", result.expect_err("late canonical hold must refuse"));
            assert!(
                why.contains(&format!("refusing to merge PR-{pr}: supervised merge-hold")),
                "{why}"
            );
            assert!(calls(f.root()).is_empty());
        });
    }
}

// trace:STORY-3181 | ai:codex
#[test]
fn story_3181_late_cover_expires_during_the_hold_reads() {
    drive_case(true, true, |f, id| {
        let path = mandate::mandate_dir()
            .unwrap()
            .join(format!("{}.json", id.unwrap()));
        let _hook = MergeCheckpoint::install(move |_| {
            let mut record: mandate::Mandate =
                serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
            record.expires_at = soon();
            mandate::write_private(&path, &serde_json::to_vec(&record).unwrap()).unwrap();
        });
        let result = late_cover_merge(f, None, |_| {});
        assert_eq!(SOON.take(), None, "the late hold reads must finish");
        assert!(calls(f.root()).is_empty(), "gh merge started after expiry");
        late_cover_refusal(result, "expired, was revoked");
    });
}

// trace:STORY-3181 | ai:codex
#[test]
fn story_3181_late_cover_judges_expiry_after_the_read() {
    use TransportCover::{Active, Ended};
    if crate::test_env::run_path_isolated_test() {
        return;
    }
    let _fixture = Fixture::new(true);
    let cover = plant_mandate();
    let dir = mandate::mandate_dir().unwrap();
    let (records, _) =
        mandate::load_valid(&dir, &mandate::operator_principal(), chrono::Utc::now());
    let expiry = records
        .iter()
        .find(|r| r.id == cover.id)
        .unwrap()
        .expires_at;
    let before = expiry - chrono::Duration::seconds(1);
    assert_eq!(judge_transport_cover(&cover, &records, before), Active);
    assert_eq!(judge_transport_cover(&cover, &records, expiry), Ended);
}

// trace:STORY-3181 | ai:codex
#[test]
fn story_3181_late_cover_judges_one_read() {
    use TransportCover::{Active, Ended, Unreadable};
    if crate::test_env::run_path_isolated_test() {
        return;
    }
    let _fixture = Fixture::new(true);
    let mut cover = plant_mandate();
    cover.issued_supervised = true;
    let dir = mandate::mandate_dir().unwrap();
    let path = dir.join(format!("{}.json", cover.id));
    let record: mandate::Mandate = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    let judge = |record: &mandate::Mandate| {
        mandate::write_private(&path, &serde_json::to_vec(record).unwrap()).unwrap();
        let (records, warnings) =
            mandate::load_valid(&dir, &mandate::operator_principal(), chrono::Utc::now());
        assert!(records.iter().any(|r| r.id == cover.id), "{warnings:?}");
        judge_transport_cover(&cover, &records, chrono::Utc::now())
    };
    let narrowed = judge(&record);
    let mut record = record;
    record.include_supervised = true;
    assert_eq!(judge(&record), Active, "unchanged");
    record.scopes.insert(mandate::Scope::Dispatch);
    let without_ship_scope = judge(&record);
    record.scopes.clear();
    mandate::write_private(&dir.join(format!("{}.stopped", cover.id)), b"").unwrap();
    assert_eq!(
        (judge(&record), narrowed),
        (Ended, Ended),
        "(stopped, flag removed)"
    );
    assert_eq!(without_ship_scope, Ended, "ship-held scope removed");
    assert_eq!(
        judge_transport_cover(&cover, &[], chrono::Utc::now()),
        Unreadable
    );
}

#[test]
fn story_3181_late_cover_names_an_unreadable_record() {
    use std::os::unix::fs::PermissionsExt;
    for bad_mode in [false, true] {
        drive_case(true, true, |f, id| {
            let path = mandate::mandate_dir()
                .unwrap()
                .join(format!("{}.json", id.unwrap()));
            let _hook = MergeCheckpoint::install(move |_| {
                if bad_mode {
                    fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();
                } else {
                    mandate::write_private(&path, b"{").unwrap();
                }
            });
            let result = late_cover_merge(f, None, |_| {});
            if bad_mode {
                let why = format!("{:#}", result.as_ref().unwrap_err());
                assert!(why.contains("mode"), "{why}");
            }
            late_cover_refusal(result, "could not be read");
            assert!(calls(f.root()).is_empty());
        });
    }
}

// trace:STORY-3181 | ai:codex
#[test]
fn story_3181_late_cover_refusal_rearms_the_hold() {
    use crate::gate::merge_hold_core as hold;
    drive_case(true, true, |f, id| {
        ADVISOR_LOOP.set(false);
        let root = f.root();
        let mut state = transport_state(f);
        state["land_for_real"] = json!(true);
        state["prs"]["11"]["labels"] = json!([
            {"name": "aida:merge-hold"}, {"name": "aida:merge-hold-recorded"}
        ]);
        save(root, &state);
        let record = hold_on(11, state["prs"]["11"]["headRefOid"].as_str().unwrap());
        hold::place_hold(root, &record).unwrap();
        let forge = GitHubForge::new(root);
        let mut live = f.live(&forge);
        let member = live.gate(11).unwrap();
        assert!(member.release.is_some());
        let dir = tempfile::tempdir().unwrap();
        let mut rails =
            ForgeRails::new(&mut live, "story3181-rearm".into()).with_journal(dir.path());
        let _hook = MergeCheckpoint::stop_on(id.unwrap(), 1);
        let outcome = drive(&mut rails, vec![member]).unwrap();
        let why = outcome.error.expect("expected late mandate refusal");
        assert!(
            why.contains("resume from journal") && why.contains("before the merge call"),
            "{why}"
        );
        assert!(calls(root).is_empty());
        assert!(hold::read_hold_record(root, 11).is_some());
        let entries = journal::entries(dir.path()).unwrap();
        assert_eq!(entries.len(), 1);
        assert!(matches!(entries[0].step, journal::Step::Merge));
    });
}

#[test]
fn story_3181_late_cover_control_lands_with_the_merge_intent_saved() {
    drive_case(true, true, |f, _| {
        struct ClearJournal;
        impl Drop for ClearJournal {
            fn drop(&mut self) {
                journal::clear();
            }
        }
        let dir = tempfile::tempdir().unwrap();
        let gh = GH.replace(
            "if a[:2]==['pr','merge']:",
            "if a[:2]==['pr','merge']:\n    (r/'journal-at-merge').write_bytes(pathlib.Path(s['journal']).read_bytes())",
        );
        assert_ne!(gh, GH);
        crate::test_exec::write_executable(&f.root().join("bin/gh"), gh);
        let _clear = ClearJournal;
        let attempts = std::rc::Rc::new(std::cell::Cell::new(0));
        let count = attempts.clone();
        let _hook = MergeCheckpoint::install(move |attempt| count.set(attempt));
        late_cover_merge(f, None, |train| {
            let entry = journal::Entry::new(train.clone(), "train/story3181-late".into());
            let mut state = transport_state(f);
            state["journal"] = json!(entry.path(dir.path()));
            save(f.root(), &state);
            journal::activate(dir.path(), entry).unwrap();
        })
        .unwrap();
        assert_eq!(calls(f.root()).len(), 1);
        assert_eq!(attempts.get(), 1, "merge checkpoint hook count");
        let entries = journal::entries(dir.path()).unwrap();
        assert_eq!(entries[0].call, "GitHub merge attempt");
        let at_merge: journal::Entry =
            serde_json::from_slice(&fs::read(f.root().join("journal-at-merge")).unwrap()).unwrap();
        assert_eq!(at_merge.call, "GitHub merge attempt");
    });
}

/// One automatic car whose `change` happens right after the merge checkpoint.
// trace:STORY-3181 | ai:codex
fn late_change(
    config: &str,
    change: impl Fn(&Path) + 'static,
    check: impl FnOnce(&Fixture, Result<()>),
) {
    late_change_at("car11", config, change, check);
}

fn late_change_at(
    path: &str,
    config: &str,
    change: impl Fn(&Path) + 'static,
    check: impl FnOnce(&Fixture, Result<()>),
) {
    drive_case_at(true, true, path, |f, _| {
        let root = f.root().to_owned();
        if path != "car11" {
            set_mode(&root, ExecutionMode::Drain); // A mandate refuses protected paths.
        }
        if !config.is_empty() {
            let path = root.join(".aida/config.toml");
            let body = fs::read_to_string(&path).unwrap();
            fs::write(path, format!("{body}{config}\n")).unwrap();
            commit(&root, "Late policy fixture config");
            g(&root, &["push", "-q", "origin", "main"]);
            fs::write(root.join(".aida/review-authorship.jsonl"), "").unwrap();
        }
        let _hook = MergeCheckpoint::install(move |_| change(&root));
        let result = late_cover_merge(f, None, |_| {});
        check(f, result);
    });
}

fn late_refusal(config: &str, change: impl Fn(&Path) + 'static, reasons: &[&str]) {
    late_change(config, change, |f, result| {
        let why = format!("{:#}", result.expect_err("expected a late refusal"));
        for reason in reasons {
            assert!(why.contains(reason), "{reason}: {why}");
        }
        assert!(calls(f.root()).is_empty(), "{why}");
    });
}

/// A pending [`soon`] means the hold reads did not finish.
fn late_expiry(config: &str, expire: impl Fn(&Path) + 'static) {
    late_refusal(config, expire, &["expired before the merge call"]);
    assert_eq!(SOON.take(), None, "the late hold reads must finish");
}

fn edit_state(root: &Path, edit: impl FnOnce(&mut Value)) {
    let path = root.join("transport.json");
    let mut state = serde_json::from_slice(&fs::read(path).unwrap()).unwrap();
    edit(&mut state);
    save(root, &state);
}

fn edit_spec(root: &Path, edit: impl FnOnce(&mut aida_core::Requirement)) {
    edit_store(root, |store| {
        edit(store.get_requirement_by_spec_id_mut("BUG-2400").unwrap())
    });
}

fn edit_store(root: &Path, edit: impl FnOnce(&mut aida_core::RequirementsStore)) {
    let store_root = root.join(".aida-store");
    let backend = crate::test_env::home_fixture_backend(&store_root)
        .unwrap()
        .with_auto_commit(false);
    let mut store = backend.load().unwrap();
    edit(&mut store);
    backend.save(&store).unwrap();
}

// trace:STORY-3181 | ai:codex
fn late_label_hold(pr: &'static str) {
    late_refusal(
        "",
        move |root| {
            edit_state(root, |state| {
                state["prs"][pr]["labels"] = json!([{"name": "aida:merge-hold"}]);
            })
        },
        &[&format!("#{pr} is not merged"), "aida:merge-hold label"],
    );
}

#[test]
fn story_3181_late_policy_refuses_a_label_hold_on_a_car() {
    late_label_hold("11");
}

#[test]
fn story_3181_late_policy_refuses_a_label_hold_on_the_train() {
    late_label_hold("77");
}

#[test]
fn story_3181_late_policy_refuses_a_changed_mode() {
    let guided = |spec: &mut aida_core::Requirement| {
        spec.execution_mode = Some(ExecutionMode::Guided);
    };
    late_refusal(
        "",
        move |root| edit_spec(root, guided),
        &["car #11 is not merged", "is guided"],
    );
}

#[test]
fn story_3181_late_policy_refuses_a_draft_only_tag() {
    let tag = |spec: &mut aida_core::Requirement| {
        spec.tags.insert("review:draft-only".into());
    };
    late_refusal(
        "",
        move |root| edit_spec(root, tag),
        &["car #11 is not merged", "tagged `review:draft-only`"],
    );
}

fn late_store_loss(lost: &'static str, reason: &str) {
    late_refusal(
        "",
        move |root| fs::rename(root.join(lost), root.join("transport-gone")).unwrap(),
        &["the specs of car #11 could not be read", reason],
    );
}

#[test]
fn story_3181_late_policy_refuses_an_unreadable_store() {
    late_store_loss(".aida-store", "no readable spec store");
}

#[test]
fn story_3181_late_policy_refuses_a_spec_missing_from_the_store() {
    late_store_loss(".aida-store/objects", "is not in the spec store");
}

#[test]
fn story_3181_late_policy_refuses_a_lost_seat() {
    late_refusal(
        "merger = \"advisor\"",
        |_| fs::remove_dir_all(crate::gate::seat_authority::grant_dir().unwrap()).unwrap(),
        &["has the advisor perform"],
    );
}

/// The advisor's grant, or the parent that issued it, ends during the hold reads.
// trace:STORY-3181 | ai:codex
fn late_grant_expiry(parent: bool) {
    late_expiry("merger = \"advisor\"", move |_| {
        use crate::gate::seat_authority as seat;
        let path = |id: &str| seat::grant_dir().unwrap().join(format!("{id}.json"));
        let write = |id: &str, grant: &Value| fs::write(path(id), grant.to_string()).unwrap();
        let id = seat::current_grant_id().unwrap();
        let mut grant: Value = serde_json::from_slice(&fs::read(path(&id)).unwrap()).unwrap();
        if parent {
            let issuer = uuid::Uuid::new_v4().to_string();
            grant["parent_grant_id"] = json!(issuer);
            write(&id, &grant);
            grant["id"] = json!(issuer);
            grant["delegable_seats"] = json!(["advisor"]);
            grant["parent_grant_id"] = Value::Null;
        }
        grant["expires_at"] = json!(soon());
        write(grant["id"].as_str().unwrap(), &grant);
    });
}

#[test]
fn story_3181_late_policy_refuses_a_grant_that_expires_during_the_hold_reads() {
    late_grant_expiry(false);
}

#[test]
fn story_3181_late_policy_refuses_a_parent_grant_that_expires_during_the_hold_reads() {
    late_grant_expiry(true);
}

fn terminal(root: &Path, yes: bool) -> Option<crate::test_ambient::Ambient> {
    crate::test_ambient::replace(Some(crate::test_ambient::Ambient {
        project_root: root.into(),
        stdin_is_terminal: yes,
        stdout_is_terminal: yes,
        stderr_is_terminal: yes,
    }))
}

// trace:STORY-3181 | ai:codex
#[test]
fn story_3181_late_policy_refuses_a_deputy_job_that_expires_during_the_hold_reads() {
    use crate::gate::kernel_deps as deputy;
    use std::os::unix::fs::DirBuilderExt;
    let temp = tempfile::tempdir().unwrap();
    let spool = temp.path().join("spool");
    let job = uuid::Uuid::new_v4().to_string();
    let running = deputy::deputy_running_job_path(&spool, &job);
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(running.parent().unwrap())
        .unwrap();
    mandate::write_private(&running, b"{}").unwrap();
    let (job_dev, job_ino) = deputy::deputy_file_identity(&fs::metadata(&running).unwrap());
    let path = deputy::deputy_tty_marker_path(&spool, &job);
    let env = [
        (deputy::DEPUTY_JOB_ENV, Some(job.as_str())),
        (deputy::DEPUTY_SPOOL_ENV, spool.to_str()),
    ];
    let marked = job.clone();
    drive_case_env(true, true, "car11", &env, |f, _| {
        let mark = move |expires_at| {
            let marker = deputy::DeputyTtyMarker {
                job: marked.clone(),
                entry: "fixture".into(),
                expires_at,
                job_dev,
                job_ino,
            };
            mandate::write_private(&path, &serde_json::to_vec(&marker).unwrap()).unwrap();
        };
        mark(chrono::Utc::now() + chrono::Duration::hours(1));
        terminal(f.root(), true);
        assert!(crate::gate::role_authority::has_integrity_floor_authority());
        let _hook = MergeCheckpoint::install(move |_| mark(soon()));
        let result = late_cover_merge(f, None, |_| {});
        crate::test_ambient::replace(None);
        let why = format!("{:#}", result.expect_err("expected a late refusal"));
        assert!(why.contains("expired before the merge call"), "{why}");
        assert_eq!(SOON.take(), None, "the late hold reads must finish");
        assert!(calls(f.root()).is_empty());
    });
}

/// BUG-2400 loses its mode at the merge checkpoint, under a drain default for
/// bugs. `origin/main` then holds the car, so a diff against it is empty.
// trace:STORY-3181 | ai:codex
fn late_unset_mode(path: &str, break_diff: bool, check: impl FnOnce(&Fixture, Result<()>)) {
    let config = "[gate.unset_mode]\ndefault = \"drain\"\ndrain_types = [\"bug\"]";
    late_change_at(
        path,
        config,
        move |root| {
            edit_spec(root, |spec| spec.execution_mode = None);
            let merge = [
                "commit-tree",
                "origin/main^{tree}",
                "-p",
                "origin/main",
                "-p",
                "source/BUG-2400",
                "-m",
                "x",
            ];
            let moved = g(root, &merge);
            g(root, &["update-ref", "refs/remotes/origin/main", &moved]);
            if break_diff {
                let git = g(root, &["--exec-path"]);
                let body = format!("#!/bin/sh\ncase \" $* \" in *' --name-only '*) exit 1;; esac\nexec '{git}/git' \"$@\"\n");
                crate::test_exec::write_executable(&root.join("bin/git"), body);
            }
        },
        check,
    );
}

#[test]
fn story_3181_late_policy_unset_mode_lands_a_safe_change() {
    late_unset_mode("car11", false, |f, result| {
        result.unwrap();
        assert_eq!(calls(f.root()).len(), 1);
    });
}

#[test]
fn story_3181_late_policy_unset_mode_refuses_a_protected_change() {
    late_unset_mode("aida-cli-lib/src/gate/fixture.rs", false, |f, result| {
        let why = format!("{:#}", result.expect_err("expected a late refusal"));
        assert!(why.contains("car #11 is not merged"), "{why}");
        assert!(calls(f.root()).is_empty());
    });
}

#[test]
fn story_3181_late_policy_unset_mode_refuses_unreadable_paths() {
    late_unset_mode("car11", true, |f, result| {
        let why = format!("{:#}", result.expect_err("expected a late refusal"));
        assert!(why.contains("the changed paths could not be read"), "{why}");
        assert!(calls(f.root()).is_empty());
    });
}

/// `BUG-HOME-173` is the friendly alias of the car's spec in the proof, and
/// the literal ID of a guided spec that the car does not cover.
// trace:STORY-3181 | ai:codex
#[test]
fn story_3181_late_policy_ignores_a_spec_that_only_shares_an_alias() {
    drive_case(true, true, |f, _| {
        let root = f.root().to_owned();
        bind_home_label(f);
        edit_spec(&root, |spec| {
            std::mem::swap(&mut spec.spec_id, &mut spec.agreed_id)
        });
        commit(&root.join(".aida-store"), "A node-local agreed ID");
        let _hook = MergeCheckpoint::install(move |_| {
            edit_store(&root, |store| {
                let mut other = aida_core::Requirement::new("Other".into(), String::new());
                other.spec_id = Some("BUG-HOME-173".into());
                other.execution_mode = Some(ExecutionMode::Guided);
                store.requirements.push(other);
            });
        });
        late_cover_merge(f, None, |train| {
            let car = &train.cars[0].member;
            let ids = merge_step_spec_ids(f.root(), 11, "source/BUG-2400", "", &car.subject, "");
            assert!(ids.unwrap().contains(&"BUG-HOME-173".into()));
        })
        .unwrap();
        assert_eq!(calls(f.root()).len(), 1);
    });
}

#[test]
fn story_3181_late_policy_refuses_a_lost_floor() {
    drive_case(true, true, |f, _| {
        let root = f.root().to_owned();
        terminal(&root, true);
        let _hook = MergeCheckpoint::install(move |_| drop(terminal(&root, false)));
        let result = late_cover_merge(f, None, |_| {});
        crate::test_ambient::replace(None);
        let why = format!("{:#}", result.expect_err("expected a late refusal"));
        assert!(why.contains("has lapsed while it waited"), "{why}");
        assert!(calls(f.root()).is_empty());
    });
}

// trace:STORY-3181 | ai:codex
#[test]
fn story_3181_late_policy_reads_holds_without_a_cover() {
    use crate::gate::merge_hold_core as hold;
    drive_case(true, false, |f, _| {
        let root = f.root().to_owned();
        set_mode(&root, ExecutionMode::Drain);
        let mut hook = None;
        let result = late_cover_merge(f, None, |train| {
            let member = &train.cars[0].member;
            assert!(member.live_cover().is_none());
            let record = hold_on(11, &member.head);
            hook = Some(MergeCheckpoint::install(move |_| {
                hold::place_hold(&root, &record).unwrap();
            }));
        });
        let why = format!("{:#}", result.expect_err("expected a late hold refusal"));
        assert!(why.contains("refusing to merge PR-11"), "{why}");
        assert!(calls(f.root()).is_empty());
    });
}

/// The first `failures` label reads at the transport hang past their deadline.
// trace:STORY-3181 | ai:codex
fn hang_label_reads(failures: usize) -> impl Fn(&Path) {
    move |root: &Path| {
        let gh = GH.replace(
                "def meta(n):",
                &format!(
                    "if 'url,state,headRefOid,labels' in a:\n    t=r/'transport-late'; k=len(t.read_text()) if t.exists() else 0; t.write_text('x'*(k+1))\n    if k<{failures}:\n        import time; time.sleep(12)\ndef meta(n):"
                ),
            );
        assert_ne!(gh, GH);
        crate::test_exec::write_executable(&root.join("bin/gh"), gh);
    }
}

#[test]
fn story_3181_late_policy_label_read_retries_once() {
    late_change("", hang_label_reads(1), |f, result| {
        result.unwrap();
        assert_eq!(calls(f.root()).len(), 1);
    });
}

#[test]
fn story_3181_late_policy_refuses_a_label_read_that_hangs_twice() {
    late_refusal(
        "",
        hang_label_reads(2),
        &["the labels of #77 could not be read before the merge call"],
    );
}

// trace:STORY-3181 | ai:codex
fn during_final_hold_history(f: &Fixture, change: impl FnOnce(u64, &str) + Send) -> String {
    use crate::gate::merge_hold_core as hold;
    use std::os::unix::fs::OpenOptionsExt;
    use std::time::{Duration, Instant};

    prepare_scan(f);
    let root = f.root();
    let forge = GitHubForge::new(root);
    let mut live = f.live(&forge);
    let member = live.gate(11).unwrap();
    let base = live.fetch_main().unwrap();
    let train = live.build(&base, &[member]).unwrap();
    let target = live.open(&train, "train/story3181-history").unwrap();
    let archive = crate::events::events_archive_path(&hold::hold_store_root(root));
    assert!(!archive.exists());
    let mut state = transport_state(f);
    state["final_base"] = json!("main");
    state["hold_history_fifo"] = json!(archive);
    save(root, &state);
    let lease = live.lease(target.id).unwrap();
    let result = std::thread::scope(|scope| {
        let worker = scope.spawn(|| {
            let deadline = Instant::now() + Duration::from_secs(30);
            // Only the final metadata read installs the FIFO. Opening its
            // writer succeeds once the real archive reader enters the scan.
            let writer = loop {
                match fs::OpenOptions::new()
                    .write(true)
                    .custom_flags(libc::O_NONBLOCK)
                    .open(&archive)
                {
                    Ok(writer) => break writer,
                    Err(error)
                        if matches!(error.raw_os_error(), Some(libc::ENOENT | libc::ENXIO))
                            && Instant::now() < deadline =>
                    {
                        std::thread::sleep(Duration::from_millis(5));
                    }
                    Err(error) => {
                        eprintln!("final hold history reader did not open the FIFO: {error}");
                        std::process::exit(1); // Bound the isolated child even if open is blocked.
                    }
                }
            };
            fs::remove_file(&archive).unwrap();
            change(target.id, &train.tip);
            drop(writer);
        });
        let result = live.merge_verified(&target, &train, lease.as_ref());
        worker.join().unwrap();
        result
    });
    assert!(
        calls(root).is_empty(),
        "forge merge issued during final hold gate"
    );
    format!("{:#}", result.unwrap_err())
}

// trace:STORY-3181 | ai:codex
#[test]
fn story_3181_mandate_expires_during_final_hold_history() {
    drive_case(true, true, |f, id| {
        let id = id.unwrap();
        let path = mandate::mandate_dir().unwrap().join(format!("{id}.json"));
        let why = during_final_hold_history(f, |_, _| {
            assert!(crate::gate::mandate_ship::mandate_still_active(id));
            let mut record: mandate::Mandate =
                serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
            let remaining = std::time::Duration::from_millis(200);
            record.expires_at = chrono::Utc::now() + remaining;
            mandate::write_private(&path, &serde_json::to_vec(&record).unwrap()).unwrap();
            std::thread::sleep(remaining);
            assert!(
                matches!(mandate::current_state(), mandate::MandateState::Expired(m) if m.id == id)
            );
        });
        assert!(why.contains("automatic train mandate expired"), "{why}");
    });
}

// trace:STORY-3181 | ai:codex
#[test]
fn story_3181_ledger_hold_placed_during_final_hold_history_refuses() {
    drive_case(true, true, |f, _| {
        use crate::gate::merge_hold_core as hold;
        let root = f.root().to_owned();
        let why = during_final_hold_history(f, move |pr, head| {
            let record = hold_on(pr, head);
            assert!(hold::read_hold_record(&root, pr).is_none());
            hold::place_hold(&root, &record).unwrap();
            assert!(!hold::hold_path(&root, pr).exists());
        });
        assert!(why.contains("fixture supervision hold on PR-77"), "{why}");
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
