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

fn set_mode(root: &Path, mode: impl Into<Option<ExecutionMode>>) {
    let store_root = root.join(".aida-store");
    let backend = crate::test_env::home_fixture_backend(&store_root)
        .unwrap()
        .with_auto_commit(false);
    let mut store = backend.load().unwrap();
    store
        .get_requirement_by_spec_id_mut("BUG-2400")
        .unwrap()
        .execution_mode = mode.into();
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
    for pr in ["11", "12"] {
        let head = state["prs"][pr]["headRefOid"].as_str().unwrap();
        g(
            f._origin.path(),
            &["update-ref", &format!("refs/pull/{pr}/head"), head],
        );
        state["prs"][pr]["author"] = json!({"login": "fixture-implementer"});
    }
    save(root, &state);
}

// trace:STORY-3181 | ai:codex
fn transport_state(f: &Fixture) -> Value {
    read_transport_state(f.root())
}

fn read_transport_state(root: &Path) -> Value {
    serde_json::from_slice(&fs::read(root.join("transport.json")).unwrap()).unwrap()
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
struct MergeCheckpoint;

impl MergeCheckpoint {
    fn install(mut on_attempt: impl FnMut(usize) + 'static) -> Self {
        let mut attempts = 0;
        journal::AFTER_CHECKPOINT.set(Some(Box::new(move |label| {
            if label == "GitHub merge attempt" {
                attempts += 1;
                on_attempt(attempts);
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

    fn during_attempt(step: &'static str, on_step: impl FnOnce() + 'static) -> Self {
        let mut on_step = Some(on_step);
        journal::AFTER_CHECKPOINT.set(Some(Box::new(move |label| {
            if label == step && crate::forge_lookup::forge_lookup_deadline().is_some() {
                on_step.take().expect("one transport check")();
            }
        })));
        Self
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
    before_merge: impl FnOnce(&mut Built),
) -> Result<()> {
    late_merge(f, &[11], release, before_merge)
}

fn late_merge(
    f: &Fixture,
    prs: &[u64],
    release: Option<MandateCover>,
    before_merge: impl FnOnce(&mut Built),
) -> Result<()> {
    if ADVISOR_LOOP.get() {
        prepare_scan(f);
    }
    let root = f.root();
    let forge = GitHubForge::new(root);
    let mut live = f.live(&forge);
    let members: Vec<_> = prs.iter().map(|pr| live.gate(*pr).unwrap()).collect();
    let base = live.fetch_main().unwrap();
    let mut train = live.build(&base, &members).unwrap();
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
    before_merge(&mut train);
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
        let result = late_cover_merge(f, None, |_| {});
        assert!(is_forge_merge_call_error(result.as_ref().unwrap_err()));
        late_cover_refusal(result, "expired, was revoked");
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
    use chrono::{Duration, Utc};
    use std::{cell::Cell, rc::Rc};

    drive_case(true, true, |f, id| {
        let path = mandate::mandate_dir()
            .unwrap()
            .join(format!("{}.json", id.unwrap()));
        let reached = Rc::new(Cell::new(false));
        let reached_in_hook = reached.clone();
        let mut expiry = None;
        journal::AFTER_CHECKPOINT.set(Some(Box::new(move |label| match label {
            "GitHub merge attempt" => {
                let mut record: mandate::Mandate =
                    serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
                record.expires_at = Utc::now() + Duration::seconds(2);
                mandate::write_private(&path, &serde_json::to_vec(&record).unwrap()).unwrap();
                expiry = Some(record.expires_at);
            }
            "late hold reads done" => {
                reached_in_hook.set(true);
                let expiry = expiry.expect("merge checkpoint set the expiry");
                while let Ok(remaining) = (expiry - Utc::now()).to_std() {
                    std::thread::sleep(remaining);
                }
            }
            _ => {}
        })));
        let _hook = MergeCheckpoint;
        let result = late_cover_merge(f, None, |_| {});
        assert!(reached.get(), "the late hold reads must finish");
        assert!(calls(f.root()).is_empty(), "gh merge started after expiry");
        late_cover_refusal(result, "expired, was revoked");
    });
}

// trace:STORY-3181 | ai:codex
#[test]
fn story_3181_late_cover_expires_during_the_journal_write() {
    use chrono::{Duration, Utc};
    use std::{cell::Cell, rc::Rc};

    drive_case(true, true, |f, id| {
        let dir = tempfile::tempdir().unwrap();
        let path = mandate::mandate_dir()
            .unwrap()
            .join(format!("{}.json", id.unwrap()));
        let reached = Rc::new(Cell::new(false));
        let reached_in_hook = reached.clone();
        let mut expiry = None;
        journal::AFTER_CHECKPOINT.set(Some(Box::new(move |label| match label {
            "late target reads done" => {
                let mut record: mandate::Mandate =
                    serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
                record.expires_at = Utc::now() + Duration::seconds(2);
                mandate::write_private(&path, &serde_json::to_vec(&record).unwrap()).unwrap();
                expiry = Some(record.expires_at);
            }
            "GitHub merge call" => {
                reached_in_hook.set(true);
                let expiry = expiry.expect("merge checkpoint set the expiry");
                while let Ok(remaining) = (expiry - Utc::now()).to_std() {
                    std::thread::sleep(remaining);
                }
            }
            _ => {}
        })));
        let _hook = MergeCheckpoint;
        let result = late_cover_merge(f, None, |train| {
            let entry = journal::Entry::new(train.clone(), "train/story3181-late".into());
            journal::activate(dir.path(), entry).unwrap();
        });
        assert!(reached.get(), "the merge checkpoint must finish");
        journal::clear();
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
            !why.contains("resume from journal") && why.contains("before the merge call"),
            "{why}"
        );
        assert!(calls(root).is_empty());
        assert!(hold::read_hold_record(root, 11).is_some());
        assert!(journal::entries(dir.path()).unwrap().is_empty());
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
        install_train_read_hook(
            f.root(),
            PINNED_TRAIN_LABEL_QUERY,
            "    if 'journal' in s: (r/'journal-at-label').write_bytes(pathlib.Path(s['journal']).read_bytes())",
        );
        let original = fs::read_to_string(f.root().join("bin/gh")).unwrap();
        let gh = original.replace(
            "if a[:2]==['pr','merge']:",
            "if a[:2]==['pr','merge']:\n    (r/'journal-at-merge').write_bytes(pathlib.Path(s['journal']).read_bytes())",
        );
        assert_ne!(gh, original);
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
        assert_eq!(entries[0].call, "GitHub merge call");
        let at_label: journal::Entry =
            serde_json::from_slice(&fs::read(f.root().join("journal-at-label")).unwrap()).unwrap();
        assert_eq!(at_label.call, "GitHub merge attempt");
        let at_merge: journal::Entry =
            serde_json::from_slice(&fs::read(f.root().join("journal-at-merge")).unwrap()).unwrap();
        assert_eq!(at_merge.call, "GitHub merge call");
    });
}

fn late_fixture_config(root: &Path, config: &str) {
    let path = root.join(".aida/config.toml");
    let body = fs::read_to_string(&path).unwrap();
    fs::write(path, format!("{body}{config}\n")).unwrap();
    commit(root, "Late policy fixture config");
    g(root, &["push", "-q", "origin", "main"]);
    fs::write(root.join(".aida/review-authorship.jsonl"), "").unwrap();
}

/// One automatic car; `change` runs at the selected transport checkpoint.
// trace:STORY-3181 | ai:codex
fn late_change(
    config: &str,
    env: &[(&'static str, Option<&str>)],
    step: Option<&'static str>,
    change: impl Fn(&Path, &Path) + 'static,
    check: impl FnOnce(&Fixture, Result<()>),
) {
    drive_case_env(true, true, "car11", env, |f, _| {
        let root = f.root();
        if !config.is_empty() {
            late_fixture_config(root, config);
        }
        let (root, origin) = (root.to_owned(), f._origin.path().to_owned());
        let _hook = match step {
            Some(step) => MergeCheckpoint::during_attempt(step, move || change(&root, &origin)),
            None => MergeCheckpoint::install(move |_| change(&root, &origin)),
        };
        check(f, late_cover_merge(f, None, |_| {}));
    });
}

fn late_refusal(config: &str, change: impl Fn(&Path, &Path) + 'static, reason: &str) {
    late_change(config, &[], None, change, |f, result| {
        let why = format!("{:#}", result.expect_err("expected a late refusal"));
        assert!(why.contains(reason), "{why}");
        assert!(calls(f.root()).is_empty(), "{why}");
    });
}

fn late_landing(f: &Fixture, result: Result<()>) {
    result.unwrap();
    assert_eq!(calls(f.root()).len(), 1);
}

// trace:STORY-3181 | ai:codex
fn advance_main(root: &Path) {
    let tree = g(root, &["rev-parse", "origin/main^{tree}"]);
    let next = g(root, &["commit-tree", &tree, "-porigin/main", "-mx"]);
    let to = format!("{next}:refs/heads/main");
    g(root, &["push", "-q", "origin", &to]);
}

fn edit_train_metadata(root: &Path, field: &str, value: impl Into<Value>) {
    let mut state = read_transport_state(root);
    state["prs"]["77"][field] = value.into();
    save(root, &state);
}

// trace:STORY-3181 | ai:codex
#[test]
fn story_3181_transport_refuses_main_advanced_after_authority_fetch() {
    late_change(
        "",
        &[],
        Some("git ls-remote --symref origin HEAD"),
        |root, _| advance_main(root),
        |f, result| {
            let why = format!(
                "{:#}",
                result.expect_err("expected transport base-tip refusal")
            );
            assert!(why.ends_with("main moved since its stacked proof"), "{why}");
            assert!(calls(f.root()).is_empty(), "{why}");
        },
    );
}

// trace:STORY-3181 | ai:codex
#[test]
fn story_3181_late_target_refuses_a_changed_head_or_destination_directly() {
    let check = |f: &Fixture, field: &'static str, value: String| {
        let root = f.root().to_owned();
        let _hook = MergeCheckpoint::during_attempt("recheck: train merge authority", move || {
            edit_train_metadata(&root, field, value);
        });
        let result = late_cover_merge(f, None, |_| {});
        let error = result.expect_err("expected transport refusal");
        let why = format!("{error:#}");
        assert!(why.contains("the train's head or base changed"), "{why}");
        assert!(
            !is_forge_merge_call_error(&error),
            "refusal entered merge recovery: {why}"
        );
        assert!(calls(f.root()).is_empty());
    };
    drive_case(true, true, |f, _| check(f, "baseRefName", "release".into()));
    drive_case(true, true, |f, _| check(f, "headRefOid", "f".repeat(40)));
}

// trace:STORY-3181 | ai:codex
#[test]
fn story_3181_late_target_refuses_an_exhausted_budget() {
    use std::time::{Duration, Instant};

    drive_case(true, true, |f, _| {
        let budget = Duration::from_secs(3);
        let reached = std::rc::Rc::new(std::cell::Cell::new(None));
        let observed = reached.clone();
        let _hook = MergeCheckpoint::during_attempt("late target reads done", move || {
            let deadline = crate::forge_lookup::forge_lookup_deadline().unwrap();
            observed.set(Some(deadline));
            std::thread::sleep(deadline.saturating_duration_since(Instant::now()));
        });
        verified::TRANSPORT_BUDGET.set(Some(budget));
        let result = late_cover_merge(f, None, |_| {});
        verified::TRANSPORT_BUDGET.set(None);
        let why = format!("{:#}", result.expect_err("expected a late budget refusal"));
        assert!(
            why.contains("the checks before the merge call ran out of time"),
            "{why}"
        );
        assert!(
            reached.get().unwrap().elapsed() < Duration::from_secs(1),
            "{why}"
        );
        assert!(calls(f.root()).is_empty());
    });
}

/// The train's own base and its tip stay as they were proved.
#[test]
fn story_3181_late_target_refuses_a_changed_protected_base() {
    let change = |_: &Path, origin: &Path| {
        g(origin, &["branch", "release", "main"]);
        g(origin, &["symbolic-ref", "HEAD", "refs/heads/release"]);
    };
    late_refusal("", change, "the protected base changed");
}

/// The session's grant, or the issuer it depends on, ends.
// trace:STORY-3181 | ai:codex
fn end_grant(issuer: bool) {
    use crate::gate::seat_authority as seat;
    let write = |grant: &Value| {
        let name = format!("{}.json", grant["id"].as_str().unwrap());
        fs::write(seat::grant_dir().unwrap().join(name), grant.to_string()).unwrap();
    };
    let id = seat::current_grant_id().unwrap();
    let mut grant = json!(seat::read_grant(&id).unwrap());
    if issuer {
        let parent = uuid::Uuid::new_v4().to_string();
        grant["parent_grant_id"] = json!(parent);
        write(&grant);
        grant["id"] = json!(parent);
        grant["delegable_seats"] = json!(["advisor"]);
        grant["parent_grant_id"] = Value::Null;
    }
    grant["expires_at"] = json!(chrono::Utc::now());
    write(&grant);
}

const ADVISOR_MERGES: &str = "merger = \"advisor\"";

#[test]
fn story_3181_late_authority_refuses_an_ended_grant() {
    let why = "has the advisor perform";
    late_refusal(ADVISOR_MERGES, |_, _| end_grant(false), why);
}

// trace:STORY-3181 | ai:codex
#[test]
fn story_3181_transport_refuses_grant_ended_during_target_read() {
    late_change(
        ADVISOR_MERGES,
        &[],
        Some("git ls-remote --symref origin HEAD"),
        |_, _| end_grant(false),
        |f, result| {
            let why = format!("{:#}", result.expect_err("expected transport seat refusal"));
            assert!(
                why.contains("this session's seat is not a granted seat"),
                "{why}"
            );
            assert!(calls(f.root()).is_empty(), "{why}");
        },
    );
}

#[test]
fn story_3181_late_authority_refuses_an_ended_issuer() {
    let why = "has the advisor perform";
    late_refusal(ADVISOR_MERGES, |_, _| end_grant(true), why);
}

#[test]
fn story_3181_late_authority_ignores_a_grant_that_the_policy_does_not_need() {
    late_change("", &[], None, |_, _| end_grant(false), late_landing);
}

/// A process without a terminal never holds the floor, so its marker does not count.
// trace:STORY-3181 | ai:codex
#[test]
fn story_3181_late_authority_ignores_an_unreadable_marker_without_a_terminal() {
    use crate::gate::kernel_deps as deputy;
    let spool = tempfile::tempdir().unwrap();
    let job = uuid::Uuid::new_v4().to_string();
    let marker = deputy::deputy_tty_marker_path(spool.path(), &job);
    let env = [
        (deputy::DEPUTY_JOB_ENV, Some(job.as_str())),
        (deputy::DEPUTY_SPOOL_ENV, spool.path().to_str()),
    ];
    let spoil = move |_: &Path, _: &Path| {
        fs::create_dir_all(marker.parent().unwrap()).unwrap();
        fs::write(&marker, "not JSON").unwrap();
    };
    late_change(ADVISOR_MERGES, &env, None, spoil, late_landing);
}

#[test]
fn story_3181_late_authority_refuses_a_lost_floor() {
    let terminal = |root: &Path, yes| {
        crate::test_ambient::replace(Some(crate::test_ambient::Ambient {
            project_root: root.into(),
            stdin_is_terminal: yes,
            stdout_is_terminal: yes,
            stderr_is_terminal: yes,
        }))
    };
    drive_case(true, true, |f, _| {
        let root = f.root().to_owned();
        terminal(&root, true);
        let _hook =
            MergeCheckpoint::during_attempt("git ls-remote --symref origin HEAD", move || {
                let seat = crate::gate::seat_authority::current_seat(&root);
                assert_eq!(seat.as_deref(), Some("advisor"));
                terminal(&root, false);
            });
        let result = late_cover_merge(f, None, |_| {});
        crate::test_ambient::replace(None);
        let why = format!("{:#}", result.expect_err("expected a late refusal"));
        assert!(why.contains("has lapsed while it waited"), "{why}");
        assert!(calls(f.root()).is_empty());
    });
}

// trace:STORY-3181 | ai:codex
const PINNED_TRAIN_LABEL_QUERY: &str =
    "'-R' in a and '--json' in a and a[a.index('--json')+1]=='url,state,headRefOid,labels'";

fn install_train_read_hook(root: &Path, selector: &str, hook: &str) {
    let gh = GH.replace(
        "def meta(n):",
        &format!("if a[:3]==['pr','view','77'] and ({selector}):\n{hook}\ndef meta(n):"),
    );
    assert_ne!(gh, GH);
    crate::test_exec::write_executable(&root.join("bin/gh"), gh);
}

fn during_train_read(selector: &'static str, edit: fn(&Path)) -> impl Fn(&Path, &Path) {
    move |root, _| {
        install_train_read_hook(
            root,
            selector,
            "    import time\n    (r/'reading').touch(); end=time.monotonic()+4\n    while not (r/'go').exists():\n        assert time.monotonic()<end, 'fixture edit did not finish'\n        time.sleep(.02)",
        );
        let root = root.to_owned();
        std::thread::spawn(move || {
            let end = std::time::Instant::now() + std::time::Duration::from_secs(20);
            while !root.join("reading").exists() {
                assert!(std::time::Instant::now() < end, "no matching train read");
                std::thread::sleep(std::time::Duration::from_millis(20));
            }
            edit(&root);
            fs::write(root.join("go"), "").unwrap();
        });
    }
}

#[test]
fn story_3181_late_target_refuses_a_base_that_moved_during_the_label_reads() {
    late_refusal(
        "",
        during_train_read(PINNED_TRAIN_LABEL_QUERY, advance_main),
        "main moved since its stacked proof",
    );
}

#[test]
fn story_3181_late_target_refuses_a_train_that_got_another_base_during_the_label_reads() {
    late_refusal(
        "",
        during_train_read(PINNED_TRAIN_LABEL_QUERY, |root| {
            edit_train_metadata(root, "baseRefName", "release");
        }),
        "the train's head or base changed before the merge call",
    );
}

#[test]
fn story_3181_late_holds_are_read_after_the_target() {
    late_refusal(
        "",
        during_train_read(
            "any('baseRefName,headRefName,headRefOid' in arg for arg in a)",
            |root| {
                let record = hold_on(11, &g(root, &["rev-parse", "source/BUG-2400"]));
                crate::gate::merge_hold_core::place_hold(root, &record).unwrap();
            },
        ),
        "refusing to merge PR-11",
    );
}

fn set_label_hold(root: &Path, pr: &str) {
    let mut state = read_transport_state(root);
    state["prs"][pr]["labels"] = json!([{"name": "aida:merge-hold"}]);
    save(root, &state);
}

fn late_label_hold(pr: &'static str) {
    late_refusal(
        "",
        move |root, _| set_label_hold(root, pr),
        &format!("#{pr} is not merged: it carries an active aida:merge-hold label"),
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

fn hang_train_labels(failures: usize) -> impl Fn(&Path, &Path) {
    move |root, _| {
        install_train_read_hook(
            root,
            PINNED_TRAIN_LABEL_QUERY,
            &format!(
                "    t=r/'label-reads'; k=len(t.read_text()) if t.exists() else 0\n    t.write_text('x'*(k+1))\n    if k<{failures}:\n        import time; time.sleep(12)"
            ),
        );
    }
}

// trace:STORY-3181 | ai:codex
fn stall_first_train_origin(root: &Path) {
    let git = root.join("bin/git");
    let original = fs::read_to_string(&git).unwrap();
    let hook = r#"#!/bin/sh
reads="$2/transport-origin"
if [ "$1:$3:$4:$5" = "-C:remote:get-url:origin" ] && [ -f "$reads" ]; then
    if [ ! -s "$reads" ]; then printf x >> "$reads"; sleep 8
    else printf x >> "$reads"; fi
fi"#;
    crate::test_exec::write_executable(&git, original.replacen("#!/bin/sh", hook, 1));
    fs::write(root.join("transport-origin"), "").unwrap();
    install_train_read_hook(
        root,
        PINNED_TRAIN_LABEL_QUERY,
        "    (r/'transport-origin').rename(r/'transport-77')",
    );
}

#[test]
fn story_3181_late_label_origin_retries_within_the_outer_deadline() {
    use crate::forge_lookup::{set_forge_lookup_deadline_for_test, with_forge_lookup_deadline_at};
    use std::time::{Duration, Instant};
    use std::{cell::Cell, rc::Rc};

    for outer_deadline in [true, false] {
        drive_case(true, true, |f, _| {
            let root = f.root().to_owned();
            let start = Rc::new(Cell::new(None));
            let checkpoint = start.clone();
            let _hook = MergeCheckpoint::install(move |_| {
                stall_first_train_origin(&root);
                if outer_deadline {
                    let now = Instant::now();
                    checkpoint.set(Some(now));
                    set_forge_lookup_deadline_for_test(now + Duration::from_secs(1));
                }
            });
            let result = with_forge_lookup_deadline_at(None, || late_cover_merge(f, None, |_| {}));
            if outer_deadline {
                assert!(start.get().unwrap().elapsed() < Duration::from_secs(4));
                let why = format!("{:#}", result.unwrap_err());
                assert!(why.contains("the labels of #77 could not be read"), "{why}");
                assert!(calls(f.root()).is_empty(), "{why}");
            } else {
                late_landing(f, result);
                assert_eq!(fs::read(f.root().join("transport-77")).unwrap(), b"xx");
            }
        });
    }
}

#[test]
fn story_3181_late_policy_label_read_retries_once() {
    late_change("", &[], None, hang_train_labels(1), |f, result| {
        late_landing(f, result);
        assert_eq!(fs::read(f.root().join("label-reads")).unwrap(), b"xx");
    });
}

#[test]
fn story_3181_late_policy_refuses_a_label_read_that_hangs_twice() {
    late_change("", &[], None, hang_train_labels(2), |f, result| {
        let why = format!(
            "{:#}",
            result.expect_err("expected a late label-read refusal")
        );
        assert!(why.contains("the labels of #77 could not be read"), "{why}");
        assert!(why.contains("read deadline expired"), "{why}");
        assert!(calls(f.root()).is_empty(), "{why}");
        assert_eq!(fs::read(f.root().join("label-reads")).unwrap(), b"xx");
    });
}

#[test]
fn story_3181_late_policy_reads_the_labels_of_every_car_on_a_retry() {
    drive_case(true, true, |f, _| {
        let gh = GH.replace("s['prs']['11']['headRefOid']='f'*40", "pass");
        assert_ne!(gh, GH);
        crate::test_exec::write_executable(&f.root().join("bin/gh"), gh);
        let mut state = transport_state(f);
        state["retry"] = json!(true);
        save(f.root(), &state);
        let root = f.root().to_owned();
        let _hook = MergeCheckpoint::install(move |attempt| {
            if attempt == 2 {
                set_label_hold(&root, "12");
            }
        });
        let result = late_merge(f, &[11, 12], None, |train| assert_eq!(train.cars.len(), 2));
        let error = result.expect_err("expected a late refusal");
        let why = format!("{error:#}");
        assert!(
            why.contains("#12 is not merged: it carries an active aida:merge-hold label"),
            "{why}"
        );
        assert!(is_forge_merge_call_error(&error), "{why}");
        assert_eq!(calls(f.root()).len(), 1, "{why}");
    });
}

// trace:STORY-3181 | ai:codex
#[test]
fn story_3181_late_holds_are_read_without_a_cover() {
    late_uncovered_hold(11);
}

#[test]
fn story_3181_late_holds_refuse_the_train_without_a_cover() {
    late_uncovered_hold(77);
}

#[test]
fn story_3181_late_holds_refuse_a_later_car_without_a_cover() {
    late_uncovered_hold(12);
}

fn late_uncovered_hold(pr: u64) {
    use crate::gate::merge_hold_core as hold;
    drive_case(true, false, |f, _| {
        let root = f.root().to_owned();
        set_mode(&root, ExecutionMode::Drain);
        let mut hook = None;
        let result = late_merge(f, &[11, 12], None, |train| {
            assert_eq!(train.cars.len(), 2);
            for car in &train.cars {
                assert!(car.member.cover.is_none() && car.member.release.is_none());
            }
            let state = transport_state(f);
            let head = state["prs"][pr.to_string()]["headRefOid"].as_str().unwrap();
            let record = hold_on(pr, head);
            hook = Some(MergeCheckpoint::install(move |_| {
                hold::place_hold(&root, &record).unwrap();
            }));
        });
        let why = format!("{:#}", result.expect_err("expected a late hold refusal"));
        assert!(why.contains(&format!("refusing to merge PR-{pr}")), "{why}");
        assert!(calls(f.root()).is_empty());
    });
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

fn coverage_claim(root: &Path, scope: &str) {
    let dir = crate::leases::leases_dir(root);
    fs::create_dir_all(&dir).unwrap();
    fs::write(
        dir.join("coverage.toml"),
        format!(
            r#"id = "coverage"
scope = {scope:?}
slug = "coverage"
owner = "fixture"
worktree_path = {:?}
branch = "source/BUG-2400"
started_at = "2026-11-05T00:00:00Z"
hostname = "fixture"
"#,
            root.to_str().unwrap()
        ),
    )
    .unwrap();
}

fn claim_fixture(f: &Fixture) {
    let mut state = transport_state(f);
    state["prs"]["11"]["title"] = json!("fixture (BUG-2400) (Refs STORY-2220)");
    save(f.root(), &state);
}

#[test]
fn story_3181_build_captures_the_covered_records() {
    drive_case(true, false, |f, _| {
        set_mode(f.root(), ExecutionMode::Drain);
        claim_fixture(f);
        prepare_scan(f);
        let member = f.live(&GitHubForge::new(f.root())).gate(11).unwrap();
        assert_eq!(member.coverage_baseline.unwrap().specs.len(), 1);
        coverage_claim(f.root(), "STORY-2220");
        let result = late_cover_merge(f, None, |train| {
            let member = &train.cars[0].member;
            let store = crate::pr_lookup::load_review_story_inventory(f.root()).unwrap();
            let bug = store
                .get_requirement_unambiguous("BUG-2400")
                .unwrap()
                .unwrap();
            let baseline = member
                .coverage_baseline
                .as_ref()
                .expect("build must capture coverage");
            let story = store
                .get_requirement_unambiguous("STORY-2220")
                .unwrap()
                .unwrap();
            assert_eq!(
                baseline.specs,
                [(bug.id, bug.friendly_id()), (story.id, story.friendly_id())]
            );
            let json = serde_json::to_value(member).unwrap();
            assert!(serde_json::from_value::<Member>(json)
                .unwrap()
                .coverage_baseline
                .is_none());
        });
        late_landing(f, result);
    });
}

#[test]
fn story_3181_late_policy_setting_off_keeps_drain_landing() {
    drive_case(false, false, |f, _| {
        set_mode(f.root(), ExecutionMode::Drain);
        let result = late_cover_merge(f, None, |train| {
            assert!(train.cars[0].member.coverage_baseline.is_none());
        });
        late_landing(f, result);
    });
}

// trace:STORY-3181 | ai:codex
#[test]
fn story_3181_live_gate_judges_captured_records() {
    drive_case_env(true, false, "car11", &[], |f, _| {
        use crate::forge_observed::Observed;
        let root = f.root();
        set_mode(root, ExecutionMode::Drain);
        prepare_scan(f);
        let forge = GitHubForge::new(root);
        let mut live = f.live(&forge);
        let objects = root.join(".aida-store/objects");
        let path = objects.join("STORY/000/STORY-999.yaml");
        fs::write(&path, "[").unwrap();
        let result = live.observe_gate(11);
        let reason = "car #11 coverage: Failed to parse";
        assert!(matches!(result, Observed::Transient(why) if why.starts_with(reason)));
        let mut collision = aida_core::Requirement::new("Collision".into(), String::new());
        collision.spec_id = Some("STORY-999".into());
        collision.agreed_id = Some("STORY-2220".into());
        fs::write(&path, serde_yaml::to_string(&collision).unwrap()).unwrap();
        coverage_claim(root, "STORY-2220");
        let reason = "car #11 coverage: `STORY-2220` is ambiguous";
        assert!(live.gate(11).expect_err(reason).starts_with(reason));
        fs::remove_file(path).unwrap();
        claim_fixture(f);
        late_fixture_config(root, "[gate.unset_mode]\ndefault = 'supervised'");
        let mut store = crate::pr_lookup::load_review_story_inventory(root).unwrap();
        let story = store.get_requirement_by_spec_id_mut("STORY-2220").unwrap();
        story.agreed_id = Some("STORY-02220".into()); // Numeric identity, distinct spelling.
        story.tags.insert("review:draft-only".into());
        aida_core::object_store::write_object(&objects, story).unwrap();
        let draft = live
            .gate(11)
            .is_err_and(|why| why.contains("tagged `review:draft-only`"));
        story.tags.remove("review:draft-only");
        story.execution_mode = None;
        aida_core::object_store::write_object(&objects, story).unwrap();
        let supervised = live
            .gate(11)
            .is_err_and(|why| why.contains("is marked unset (supervised)"));
        assert_eq!((draft, supervised), (true, true));
        assert!(calls(root).is_empty());
    });
}

// trace:STORY-3181 | ai:codex
fn late_policy_refusal(f: &Fixture, reason: &str) {
    late_policy_refused(f, late_cover_merge(f, None, |_| {}), reason, 0);
}

fn late_policy_refused(f: &Fixture, result: Result<()>, reason: &str, launches: usize) {
    assert_eq!(calls(f.root()).len(), launches, "{result:?}");
    let error = result.expect_err("expected late spec-policy refusal");
    let why = format!("{error:#}");
    assert!(
        why.contains("before the merge call") && why.contains(reason),
        "{why}"
    );
}

fn watch_late_policy_read(reason: &'static str, edit: impl FnOnce(&Path) + Send + 'static) {
    if crate::test_env::run_path_isolated_test() {
        return;
    }
    use std::time::Duration;
    let (send, receive) = std::sync::mpsc::channel();
    let worker = std::thread::Builder::new()
        .name(std::thread::current().name().unwrap().into())
        .spawn(move || {
            drive_case(true, true, |f, _| {
                let (root, ready) = (f.root().to_owned(), send.clone());
                let _hook = MergeCheckpoint::during_attempt("GitHub merge call", move || {
                    edit(&root);
                    ready.send(()).unwrap();
                });
                verified::TRANSPORT_BUDGET.set(Some(Duration::from_secs(5)));
                late_policy_refusal(f, reason);
                send.send(()).unwrap();
            });
        })
        .unwrap();
    receive
        .recv_timeout(Duration::from_secs(30))
        .expect("fixture edit was not installed");
    receive
        .recv_timeout(Duration::from_secs(8))
        .expect("late policy check stalled or failed an assertion");
    worker.join().unwrap();
}

#[test]
fn story_3181_late_policy_refuses_stalled_object_within_watchdog() {
    let (_release, blocked) = std::sync::mpsc::channel();
    watch_late_policy_read("exceeded the target-read deadline", |_| {
        *verified::STALLED_POLICY_READ.lock().unwrap() = Some(blocked);
    });
    assert!(verified::STALLED_POLICY_READ.lock().unwrap().is_none());
}

#[test]
fn story_3181_late_policy_refuses_fifo_object_within_watchdog() {
    watch_late_policy_read("unsafe or oversized regular file", |root| {
        let store = root.join(".aida-store/objects");
        let id = "BUG-b6b1278890774ef993d2ebc327862470-173";
        let path = aida_core::object_store::object_path(&store, id).unwrap();
        fs::remove_file(&path).unwrap();
        let name = std::ffi::CString::new(path.as_os_str().as_encoded_bytes()).unwrap();
        // SAFETY: name is a NUL-terminated path in the private fixture.
        assert_eq!(unsafe { libc::mkfifo(name.as_ptr(), 0o600) }, 0);
    });
}

#[test]
fn story_3181_late_policy_refuses_lost_coverage() {
    drive_case(true, false, |f, _| {
        let root = f.root().to_owned();
        set_mode(&root, ExecutionMode::Drain);
        claim_fixture(f);
        coverage_claim(&root, "STORY-2220");
        let _hook = MergeCheckpoint::during_attempt("GitHub merge call", move || {
            coverage_claim(&root, "BUG-2400");
        });
        late_policy_refusal(f, "STORY-2220 was covered at build");
    });
}

// The refusals of the late policy check that slice b1b left without a test.
// trace:STORY-3181 | ai:claude
fn at_policy_check(attempt: usize, edit: impl FnOnce() + 'static) -> MergeCheckpoint {
    let (mut seen, mut edit) = (0, Some(edit));
    journal::AFTER_CHECKPOINT.set(Some(Box::new(move |label| {
        if label == "GitHub merge call" && crate::forge_lookup::forge_lookup_deadline().is_some() {
            seen += 1;
            if seen == attempt {
                edit.take().unwrap()();
            }
        }
    })));
    MergeCheckpoint
}

fn edit_policy_spec(root: &Path, id: &str, edit: impl FnOnce(&mut aida_core::Requirement)) {
    let mut store = crate::pr_lookup::load_review_story_inventory(root).unwrap();
    let spec = store.get_requirement_by_spec_id_mut(id).unwrap();
    edit(spec);
    aida_core::object_store::write_object(&root.join(".aida-store/objects"), spec).unwrap();
}

#[test]
fn story_3181_late_policy_refuses_a_missing_baseline() {
    drive_case(true, true, |f, _| {
        let result = late_cover_merge(f, None, |train| {
            train.cars[0].member.coverage_baseline = None;
        });
        late_policy_refused(f, result, "no reliable build coverage baseline", 0);
    });
}

#[test]
fn story_3181_late_policy_refuses_an_unreadable_objects_folder() {
    drive_case(true, true, |f, _| {
        let objects = f.root().join(".aida-store/objects");
        let reason = format!("Cannot enumerate {}", objects.display());
        let _hook = at_policy_check(1, move || {
            fs::rename(&objects, objects.with_extension("unavailable")).unwrap();
        });
        late_policy_refusal(f, &reason);
    });
}

/// A spec claimed after the build is judged as it is now.
fn late_claimed_spec(guided: bool) {
    drive_case(true, false, |f, _| {
        let root = f.root().to_owned();
        set_mode(&root, ExecutionMode::Drain);
        claim_fixture(f);
        let _hook = at_policy_check(1, move || {
            coverage_claim(&root, "STORY-2220");
            if guided {
                edit_policy_spec(&root, "STORY-2220", |spec| {
                    spec.execution_mode = Some(ExecutionMode::Guided)
                });
            }
        });
        if guided {
            let why = r#"supervision requires mandate coverage: [("STORY-2220", "guided")]"#;
            late_policy_refusal(f, why);
        } else {
            late_landing(f, late_cover_merge(f, None, |_| {}));
        }
    });
}

#[test]
fn story_3181_late_policy_lands_a_drain_spec_claimed_after_the_build() {
    late_claimed_spec(false);
}

#[test]
fn story_3181_late_policy_refuses_a_guided_spec_claimed_after_the_build() {
    late_claimed_spec(true);
}

fn late_unset_default(path: &str, unreadable: bool, reason: Option<&str>) {
    drive_case_at(true, false, path, |f, _| {
        let root = f.root().to_owned();
        let default = "\n[gate.unset_mode]\ndefault = \"drain\"\ndrain_types = [\"bug\"]";
        late_fixture_config(&root, default);
        set_mode(&root, ExecutionMode::Drain);
        let _hook = at_policy_check(1, move || {
            set_mode(&root, None);
            // The base is pinned: a moved origin/main must not hide the paths.
            let head = g(&root, &["rev-parse", "source/BUG-2400"]);
            g(&root, &["update-ref", "refs/remotes/origin/main", &head]);
            if unreadable {
                let git = "#!/bin/sh\nfor arg in \"$@\"; do [ \"$arg\" != diff ] || exit 1; done\nexec /usr/bin/git \"$@\"\n";
                crate::test_exec::write_executable(&root.join("bin/git"), git);
            }
        });
        match reason {
            Some(reason) => late_policy_refusal(f, reason),
            None => late_landing(f, late_cover_merge(f, None, |_| {})),
        }
    });
}

#[test]
fn story_3181_late_policy_withdraws_the_unset_default_on_a_guarded_path() {
    let path = "aida-cli-lib/src/gate/car11.rs";
    late_unset_default(path, false, Some("the change touches"));
}

#[test]
fn story_3181_late_policy_keeps_the_unset_default_on_a_safe_path() {
    late_unset_default("car11", false, None);
}

#[test]
fn story_3181_late_policy_refuses_unreadable_changed_paths() {
    late_unset_default("car11", true, Some("changed paths could not be read"));
}

fn late_human_tag(mode: ExecutionMode, tag: &'static str, reason: &str) {
    drive_case(true, true, |f, _| {
        let root = f.root().to_owned();
        if mode == ExecutionMode::Drain {
            set_mode(&root, mode); // The fixture starts as drive.
        }
        let _hook = at_policy_check(1, move || {
            edit_policy_spec(&root, "BUG-2400", |spec| {
                assert!(spec.tags.insert(tag.into()))
            });
        });
        late_policy_refusal(f, reason);
    });
}

#[test]
fn story_3181_late_policy_refuses_a_draft_only_spec() {
    let reason = r#"review:draft-only: ["BUG-2400"]"#;
    late_human_tag(ExecutionMode::Drain, "review:draft-only", reason);
}

#[test]
fn story_3181_late_policy_refuses_an_operator_only_spec() {
    let reason = "BUG-2400 requires a human (operator-only)";
    late_human_tag(ExecutionMode::Drive, "operator-only", reason);
}

#[test]
fn story_3181_late_policy_reads_the_operator_layer() {
    drive_case(true, false, |f, _| {
        let root = f.root().to_owned();
        let default = "\n[gate.unset_mode]\ndefault = \"drain\"\ndrain_types = [\"bug\"]";
        late_fixture_config(&root, default);
        set_mode(&root, ExecutionMode::Drain);
        let home = crate::gate::kernel_deps::aida_home_dir().unwrap();
        let config = home.join(".aida/config.toml");
        assert!(!config.exists());
        let _hook = at_policy_check(1, move || {
            edit_policy_spec(&root, "BUG-2400", |spec| spec.execution_mode = None);
            let layer = b"[mandate.human_gates]\nprotected_paths = ['car11']\n";
            mandate::write_private(&config, layer).unwrap();
        });
        late_policy_refusal(
            f,
            r#"[("BUG-2400", "unset (supervised: not defaulted, the change touch"#,
        );
    });
}

#[test]
fn story_3181_late_policy_checks_a_later_car_again_on_a_retry() {
    drive_case(true, true, |f, _| {
        let root = f.root().to_owned();
        let mode = |mode| move |spec: &mut aida_core::Requirement| spec.execution_mode = Some(mode);
        edit_policy_spec(&root, "STORY-2220", mode(ExecutionMode::Drive));
        commit(&root.join(".aida-store"), "Commit car 12 drive mode");
        let gh = GH.replace("s['prs']['11']['headRefOid']='f'*40", "pass");
        crate::test_exec::write_executable(&root.join("bin/gh"), gh);
        let mut state = transport_state(f);
        state["retry"] = json!(true);
        save(&root, &state);
        let _hook = at_policy_check(2, move || {
            assert_eq!(calls(&root).len(), 1);
            edit_policy_spec(&root, "STORY-2220", mode(ExecutionMode::Guided));
        });
        let result = late_merge(f, &[11, 12], None, |train| {
            assert!(train.cars[1].member.live_cover().is_some());
        });
        late_policy_refused(f, result, "(STORY-2220 is guided); a human ships it", 1);
    });
}

// trace:BUG-3162 | ai:codex
mod bug_3162 {
    use super::*;
    use crate::ci_startup_monitor::{TEST_CLOCK, TEST_EXHAUSTED};
    use crate::review_watch::train::{run_passes, train_wanted, Refusals};
    use std::time::{Duration, Instant};

    fn calls(root: &Path) -> Vec<String> {
        let path = root.join("transport-calls");
        let log = fs::read_to_string(&path).unwrap_or_default();
        fs::write(path, "").unwrap();
        log.lines().map(str::to_owned).collect()
    }

    fn fixture(test: impl FnOnce(&Fixture, Value)) {
        drive_case(true, true, |f, _| {
            prepare_scan(f);
            let root = f.root();
            let mut state = transport_state(f);
            state["count_look"] = json!(true);
            state["prs"].as_object_mut().unwrap().remove("12");
            save(root, &state);
            calls(root);
            test(f, state);
        });
    }

    // trace:BUG-3162 | ai:codex
    #[test]
    fn bug_3162_restore_look() {
        fixture(|f, mut state| {
            use crate::forge_lookup::LookScope;
            let root = f.root();
            let repo = crate::review_watch::forge::Repository::load(root).unwrap();
            let _look = LookScope::enter();
            let original = repo.change(root, 11).unwrap();
            state["prs"]["11"]["baseRefName"] = json!("x");
            save(root, &state);
            assert_eq!(calls(root).len(), 1);
            for fail in [false, true] {
                let guarded = || -> anyhow::Result<()> {
                    let _fresh = LookScope::suspend();
                    repo.change(root, 11)?;
                    repo.change(root, 11)?;
                    anyhow::ensure!(!fail, "guarded failure");
                    Ok(())
                };
                assert_eq!(guarded().is_err(), fail);
                assert_eq!(calls(root).len(), 2);
                assert_eq!(repo.change(root, 11).unwrap().base, original.base);
                assert!(calls(root).is_empty());
            }
        });
    }

    #[test]
    fn bug_3162_retarget() {
        if crate::test_env::run_path_isolated_test() {
            return;
        }
        fixture(|f, mut state| {
            let root = f.root();
            std::env::set_current_dir(root).unwrap();
            fs::write(root.join("moved"), "main moved").unwrap();
            commit(root, "main moves");
            g(root, &["push", "-q", "origin", "main"]);
            let branch = state["prs"]["11"]["headRefName"].as_str().unwrap();
            g(root, &["checkout", "-q", branch]);
            g(
                root,
                &["merge", "-q", "--no-ff", "-m", "Merge main", "main"],
            );
            let head = g(root, &["rev-parse", "HEAD"]);
            g(root, &["push", "-q", "origin", branch]);
            g(root, &["checkout", "-q", "main"]);
            g(
                f._origin.path(),
                &["update-ref", "refs/pull/11/head", &head],
            );
            state["prs"]["11"]["headRefOid"] = json!(head);
            save(root, &state);
            let activity = root.join(".aida/advisor-activity.jsonl");
            let ledger = ledger::store::ledger_file(root, ledger::ChangeKey::pr(11));
            assert!(train_wanted(root, &mut Refusals::default()).unwrap());
            let applied = fs::read_to_string(&activity).unwrap();
            assert!(applied.contains("pr-merge-approval-carried-over"));
            let proof = fs::read_to_string(&ledger).unwrap();
            assert!(proof.contains("carried-over"));
            calls(root);

            state["retarget_after_proof_base"] = json!(true);
            save(root, &state);
            let start = Instant::now();
            assert!(!train_wanted(root, &mut Refusals::default()).unwrap());
            assert!(start.elapsed() < Duration::from_secs(60));
            assert_eq!(transport_state(f)["prs"]["11"]["baseRefName"], "x");
            let log = calls(root);
            let base = log
                .iter()
                .position(|s| s.ends_with("-q .baseRefName"))
                .unwrap();
            assert!(log[..base].iter().any(|s| s.contains("state,title,author")));
            assert!(log[base + 1..]
                .iter()
                .any(|s| s.contains("state,title,author")));
            assert_eq!(fs::read_to_string(activity).unwrap(), applied);
            assert_eq!(fs::read_to_string(ledger).unwrap(), proof);
        });
    }

    #[test]
    fn bug_3162_idle_and_monitor() {
        fixture(|f, mut state| {
            let root = f.root();
            let mut row = state["prs"]["11"].take();
            row["baseRefName"] = json!("other");
            for id in 1..=13 {
                row["number"] = json!(id);
                state["prs"][id.to_string()] = row.clone();
            }
            save(root, &state);
            let config = root.join(".aida/config.toml");
            let body = fs::read_to_string(&config).unwrap();
            fs::write(
                config,
                format!("{body}\n[notify]\ncommand = \"/bin/true\"\n"),
            )
            .unwrap();
            commit(root, "Enable notifications");
            g(root, &["push", "-q", "origin", "main"]);
            let start = Instant::now();
            TEST_CLOCK.set(Some(start));
            let mut refused = Refusals::default();
            let mut tick = 0;
            let result = run_passes(
                root,
                0,
                || {
                    assert!(!train_wanted(root, &mut refused)?);
                    let log = calls(root);
                    let monitor = log
                        .iter()
                        .filter(|s| s.starts_with("api rate_limit"))
                        .count();
                    assert_eq!(monitor, [1, 0, 0, 1, 1, 0][tick]);
                    assert_eq!(
                        log.iter()
                            .filter(|s| s.contains("/actions/workflows/"))
                            .count(),
                        [7, 0, 0, 0, 7, 0][tick]
                    );
                    match tick {
                        0 => assert_eq!(log.len(), 26, "{log:?}"), // startup
                        1 | 2 => {
                            assert!(log.len() <= 3);
                            assert_eq!(log.len(), 1, "{log:?}");
                            assert!(log[0].starts_with("pr list"));
                        }
                        3 => assert_eq!(log.len(), 3, "{log:?}"), // exhausted
                        4 => {
                            assert_eq!(log.len(), 25, "{log:?}"); // retry
                            refused.expire_one();
                        }
                        5 => assert_eq!(log.len(), 2, "{log:?}"), // rejudge
                        _ => unreachable!(),
                    }
                    TEST_EXHAUSTED.set(tick == 2);
                    tick += 1;
                    TEST_CLOCK.set(Some(
                        start + Duration::from_secs([0, 1, 599, 600, 601, 602, 603][tick]),
                    ));
                    if tick == 6 {
                        crate::review_watch::stop_test_loops(root);
                    }
                    Ok(false)
                },
                || panic!("idle train"),
            );
            assert!(result
                .unwrap_err()
                .to_string()
                .contains("test fixture stopped"));
            for _ in 0..2 {
                crate::notify::handle_notify_command(root, &crate::cli::NotifyCommand::Check)
                    .unwrap();
                assert_eq!(
                    calls(root)
                        .iter()
                        .filter(|s| s.contains("/actions/workflows/"))
                        .count(),
                    7
                );
            }
        });
    }

    fn run_look(f: &Fixture, mut after: impl FnMut(&[String])) {
        let root = f.root();
        let mut began = false;
        let mut refused = Refusals::default();
        let result = run_passes(
            root,
            0,
            || {
                assert!(train_wanted(root, &mut refused).unwrap());
                Ok(true)
            },
            || {
                began = true;
                after(&calls(root));
                crate::review_watch::stop_test_loops(root);
                Ok(())
            },
        );
        assert!(result
            .unwrap_err()
            .to_string()
            .contains("test fixture stopped"));
        assert!(began);
    }

    #[test]
    fn bug_3162_one_answer() {
        fixture(|f, _| {
            run_look(f, |log| {
                let mut unique = std::collections::HashSet::new();
                for line in log {
                    if !unique.insert(line) {
                        assert!(line.contains("state,title,author"), "duplicate {line}");
                    }
                }
                assert_eq!(unique.len(), 14);
                assert_eq!(log.len(), 17, "{log:?}");
                assert_eq!(
                    log.iter().filter(|s| s.contains("/actions/runs/")).count(),
                    6
                );
                let forge = GitHubForge::new(f.root());
                f.live(&forge).gate(11).unwrap();
                let pass = calls(f.root());
                assert_eq!(pass.len(), 40, "{pass:?}");
                for question in log
                    .iter()
                    .filter(|s| s.starts_with("pr view") || s.starts_with("api "))
                {
                    assert!(pass.contains(question), "missing {question}");
                }
            });
        });
    }

    #[test]
    fn bug_3162_fresh_pass_hold() {
        fresh_pass("hold", "url,state,headRefOid,labels");
    }

    #[test]
    fn bug_3162_fresh_pass_head() {
        fresh_pass("head", "state,title,author");
    }

    #[test]
    fn bug_3162_fresh_pass_red() {
        fresh_pass("red", "check-runs");
    }

    fn fresh_pass(change: &str, question: &str) {
        fixture(|f, mut state| {
            let root = f.root();
            run_look(f, |log| {
                assert!(log.iter().any(|s| s.contains("check-runs")));
                let pr = &mut state["prs"]["11"];
                match change {
                    "hold" => pr["labels"] = json!([{"name":crate::merge_hold::HOLD_LABEL}]),
                    "head" => pr["headRefOid"] = json!("f".repeat(40)),
                    _ => state["ci"] = json!("failure"),
                }
                save(root, &state);
                let forge = GitHubForge::new(root);
                let why = f.live(&forge).gate(11).unwrap_err();
                let pass = calls(root);
                assert!(
                    pass.iter().any(|s| s.contains(question)),
                    "{change}: {why} {pass:?}"
                );
                if change == "red" {
                    assert!(why.contains("CI is not green"), "{why}");
                }
                if change == "hold" {
                    assert!(why.contains("merge hold"), "{why}");
                }
            });
        });
    }

    #[test]
    fn bug_3162_failed_answer_and_scope() {
        fixture(|f, mut state| {
            let root = f.root();
            let repo = crate::review_watch::forge::Repository::load(root).unwrap();
            let scope = crate::forge_lookup::LookScope::enter();
            state["prs"]["11"]["state"] = json!("invalid");
            save(root, &state);
            assert!(repo.change(root, 11).is_err());
            state["prs"]["11"]["state"] = json!("OPEN");
            save(root, &state);
            repo.change(root, 11).unwrap();
            repo.change(root, 11).unwrap();
            assert_eq!(calls(root).len(), 2);
            std::thread::scope(|s| s.spawn(|| repo.change(root, 11)).join().unwrap().unwrap());
            assert_eq!(calls(root).len(), 1);
            drop(scope);
            state["prs"]["11"]["state"] = json!("invalid");
            save(root, &state);
            assert!(train_wanted(root, &mut Refusals::default()).is_err());
            state["prs"]["11"]["state"] = json!("OPEN");
            save(root, &state);
            calls(root);
            repo.change(root, 11).unwrap();
            repo.change(root, 11).unwrap();
            assert_eq!(calls(root).len(), 2);
        });
    }
}
