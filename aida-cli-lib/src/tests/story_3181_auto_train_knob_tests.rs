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

fn late_policy_outcome(f: &Fixture, result: Result<()>, reason: Option<&str>) {
    if let Some(reason) = reason {
        let why = format!(
            "{:#}",
            result.expect_err("expected late spec-policy refusal")
        );
        assert!(
            why.contains("before the merge call") && why.contains(reason),
            "{why}"
        );
        assert!(calls(f.root()).is_empty(), "{why}");
    } else {
        late_landing(f, result);
    }
}

// trace:STORY-3181 | ai:codex
macro_rules! policy_cases {
    ($($name:ident: $run:ident($input:expr)),+ $(,)?) => {$(
        #[test]
        fn $name() {
            $run($input);
        }
    )+};
}

policy_cases! {
    story_3181_collision_agreed_drive: collision((false, false, false)),
    story_3181_collision_agreed_guided: collision((false, true, false)),
    story_3181_collision_native_drive: collision((true, false, false)),
    story_3181_collision_native_guided: collision((true, true, false)),
    story_3181_collision_ambiguous_claim: collision((true, false, true)),
    story_3181_late_policy_refuses_missing_baseline_or_unreadable_coverage: missing_coverage(false),
    story_3181_late_policy_refuses_missing_baseline_or_unreadable_coverage_objects:
        missing_coverage(true),
    story_3181_late_policy_respects_claim_changes: claim_change((true, false)),
    story_3181_late_policy_respects_claim_changes_guided: claim_change((false, true)),
    story_3181_late_policy_respects_claim_changes_drain: claim_change((false, false)),
    story_3181_late_policy_uses_pinned_paths_for_the_unset_default:
        unset_paths(("aida-cli-lib/src/gate/car11.rs", false, Some("the change touches"))),
    story_3181_late_policy_uses_pinned_paths_for_the_unset_default_safe: unset_paths(("car11", false, None)),
    story_3181_late_policy_uses_pinned_paths_for_the_unset_default_unreadable:
        unset_paths(("car11", true, Some("changed paths could not be read"))),
    // trace:STORY-3181 | ai:codex
    story_3181_late_policy_refuses_draft_only: late_spec_tag((
        ExecutionMode::Drain, "review:draft-only", r#"review:draft-only: ["BUG-2400"]"#,
    )),
    story_3181_late_policy_refuses_always_human: late_spec_tag((
        ExecutionMode::Drive, "operator-only", "BUG-2400 requires a human (operator-only)",
    )),
    story_3181_late_policy_withdraws_unset_default_for_operator_path: late_operator_path(()),
    story_3181_late_policy_refuses_the_second_car_on_retry: late_guided_retry(()),
}

fn collision((right_native, right_guided, ambiguous): (bool, bool, bool)) {
    use aida_core::object_store::{list_objects_strict, read_object_from_path};

    late_change(
        "",
        &[],
        None,
        move |root, _| {
            let rows = list_objects_strict(&root.join(".aida-store/objects")).unwrap();
            assert_eq!(rows.len(), 2, "fixture has two spec rows");
            let (right_index, _) = rows
                .iter()
                .enumerate()
                .find(|(_, (id, _))| id.ends_with("-173"))
                .unwrap();
            let mut right = read_object_from_path(&rows[right_index].1).unwrap();
            let mut wrong = read_object_from_path(&rows[1 - right_index].1).unwrap();
            let alias = "BUG-781";
            let named = "BUG-2400";
            let (native, agreed, other_native, other_agreed) = match (right_native, ambiguous) {
                (true, true) => (named, alias, alias, Some(named)),
                (true, false) => (named, alias, alias, None),
                (false, _) => (alias, named, "BUG-782", Some(alias)),
            };
            right.spec_id = Some(native.into());
            right.agreed_id = Some(agreed.into());
            wrong.spec_id = Some(other_native.into());
            wrong.agreed_id = other_agreed.map(str::to_owned);
            wrong.title = "unrelated".into();
            right.execution_mode = Some(if right_guided {
                ExecutionMode::Guided
            } else {
                ExecutionMode::Drive
            });
            wrong.execution_mode = Some(if right_guided {
                ExecutionMode::Drive
            } else {
                ExecutionMode::Guided
            });
            // Put the unrelated row first in the actual inventory order.
            for ((_, path), req) in rows.into_iter().zip([wrong, right]) {
                fs::write(path, serde_yaml::to_string(&req).unwrap()).unwrap();
            }
            let store = crate::pr_lookup::load_review_story_inventory(root).unwrap();
            assert_eq!(
                store.requirements[0].title, "unrelated",
                "wrong row must come first"
            );
        },
        |f, result| {
            let reason = if ambiguous {
                Some("ambiguous")
            } else {
                right_guided.then_some("guided")
            };
            late_policy_outcome(f, result, reason);
        },
    );
}

fn missing_coverage(unreadable: bool) {
    drive_case(true, true, |f, _| {
        let objects = f.root().join(".aida-store/objects");
        let unreadable_reason = format!("Cannot enumerate {}", objects.display());
        let _hook = MergeCheckpoint::install(move |_| {
            if unreadable {
                fs::rename(&objects, objects.with_extension("unavailable")).unwrap();
            }
        });
        let result = late_cover_merge(f, None, |train| {
            if !unreadable {
                train.cars[0].member.coverage_baseline = None;
            }
        });
        let reason = if unreadable {
            &unreadable_reason
        } else {
            "no reliable build coverage baseline"
        };
        late_policy_outcome(f, result, Some(reason));
    });
}

fn claim_change((drop, guided): (bool, bool)) {
    drive_case(true, false, |f, _| {
        let root = f.root().to_owned();
        set_mode(&root, ExecutionMode::Drain);
        claim_fixture(f);
        if drop {
            coverage_claim(&root, "STORY-2220");
        }
        let mut hook = None;
        let result = late_cover_merge(f, None, |train| {
            let baseline = train.cars[0].member.coverage_baseline.as_ref().unwrap();
            assert_eq!(
                baseline.specs.iter().any(|(_, name)| name == "STORY-2220"),
                drop
            );
            hook = Some(MergeCheckpoint::install(move |_| {
                coverage_claim(&root, if drop { "BUG-2400" } else { "STORY-2220" });
                if guided {
                    let path = root.join(".aida-store");
                    let backend = crate::test_env::home_fixture_backend(&path)
                        .unwrap()
                        .with_auto_commit(false);
                    let mut store = backend.load().unwrap();
                    store
                        .get_requirement_by_spec_id_mut("STORY-2220")
                        .unwrap()
                        .execution_mode = Some(ExecutionMode::Guided);
                    backend.save(&store).unwrap();
                }
            }));
        });
        late_policy_outcome(
            f,
            result,
            if drop {
                Some("STORY-2220 was covered at build")
            } else {
                guided.then_some(
                    r#"supervision requires mandate coverage: [("STORY-2220", "guided")]"#,
                )
            },
        );
    });
}

fn unset_paths((path, unreadable, reason): (&str, bool, Option<&str>)) {
    drive_case_at(true, false, path, |f, _| {
        let root = f.root().to_owned();
        late_fixture_config(
            &root,
            "\n[gate.unset_mode]\ndefault = \"drain\"\ndrain_types = [\"bug\"]",
        );
        set_mode(&root, ExecutionMode::Drain);
        journal::AFTER_CHECKPOINT.set(Some(Box::new(move |label| {
            if label == "GitHub merge call" {
                set_mode(&root, None);
                let head = g(&root, &["rev-parse", "source/BUG-2400"]);
                g(&root, &["update-ref", "refs/remotes/origin/main", &head]);
                if unreadable {
                    crate::test_exec::write_executable(
                        &root.join("bin/git"),
                        "#!/bin/sh\nfor arg in \"$@\"; do [ \"$arg\" != diff ] || exit 1; done\nexec /usr/bin/git \"$@\"\n",
                    );
                }
            }
        })));
        let _hook = MergeCheckpoint;
        late_policy_outcome(f, late_cover_merge(f, None, |_| {}), reason);
    });
}

// trace:STORY-3181 | ai:codex
fn at_late_spec_policy(attempt: usize, edit: impl FnOnce() + 'static) -> MergeCheckpoint {
    let mut seen = 0;
    let mut edit = Some(edit);
    journal::AFTER_CHECKPOINT.set(Some(Box::new(move |label| {
        if label == "GitHub merge call" {
            seen += 1;
            if seen == attempt {
                edit.take().unwrap()();
            }
        }
    })));
    MergeCheckpoint
}

// trace:STORY-3181 | ai:codex
fn edit_policy_spec(root: &Path, id: &str, edit: impl FnOnce(&mut aida_core::Requirement)) {
    let mut store = crate::pr_lookup::load_review_story_inventory(root).unwrap();
    let spec = store.get_requirement_by_spec_id_mut(id).unwrap();
    edit(spec);
    aida_core::object_store::write_object(&root.join(".aida-store/objects"), spec).unwrap();
}

// trace:STORY-3181 | ai:codex
fn expect_policy(f: &Fixture, result: Result<()>, pr: u64, reason: &str, launches: usize) {
    let error = result.expect_err("expected late spec-policy refusal");
    assert_eq!(
        error.root_cause().to_string(),
        format!("car #{pr} spec policy before the merge call: {reason}")
    );
    assert_eq!(calls(f.root()).len(), launches);
}

// trace:STORY-3181 | ai:codex
fn late_spec_tag((mode, tag, reason): (ExecutionMode, &'static str, &str)) {
    drive_case(true, true, |f, mandate_id| {
        let root = f.root().to_owned();
        if mode == ExecutionMode::Drain {
            set_mode(&root, mode);
        }
        let _hook = at_late_spec_policy(1, move || {
            edit_policy_spec(&root, "BUG-2400", |spec| {
                assert_eq!(spec.execution_mode, Some(mode));
                assert!(spec.tags.insert(tag.into()));
            });
        });
        let result = late_cover_merge(f, None, |train| {
            if mode == ExecutionMode::Drive {
                let cover = train.cars[0].member.live_cover().unwrap();
                assert_eq!(Some(cover.id.as_str()), mandate_id);
                assert!(cover.gate_match.is_none());
                assert!(crate::gate::mandate_ship::mandate_cover_still_active(cover));
            }
        });
        expect_policy(f, result, 11, reason, 0);
    });
}

// trace:STORY-3181 | ai:codex
fn late_operator_path((): ()) {
    drive_case(true, false, |f, _| {
        let root = f.root().to_owned();
        let default = "\n[gate.unset_mode]\ndefault = \"drain\"\ndrain_types = [\"bug\"]";
        late_fixture_config(&root, default);
        set_mode(&root, ExecutionMode::Drain);
        let config = crate::gate::kernel_deps::aida_home_dir()
            .unwrap()
            .join(".aida/config.toml");
        assert!(!config.exists());
        let _hook = at_late_spec_policy(1, move || {
            edit_policy_spec(&root, "BUG-2400", |spec| spec.execution_mode = None);
            let layer = b"[mandate.human_gates]\nprotected_paths = ['car11']\n";
            mandate::write_private(&config, layer).unwrap();
        });
        expect_policy(
            f,
            late_cover_merge(f, None, |_| {}),
            11,
            r#"supervision requires mandate coverage: [("BUG-2400", "unset (supervised: not defaulted, the change touches `car11` (protected, ~/.aida/config.toml))")]"#,
            0,
        );
    });
}

// trace:STORY-3181 | ai:codex
fn late_guided_retry((): ()) {
    drive_case(true, true, |f, _| {
        let root = f.root().to_owned();
        edit_policy_spec(&root, "STORY-2220", |spec| {
            spec.execution_mode = Some(ExecutionMode::Drive)
        });
        commit(&root.join(".aida-store"), "Commit car 12 drive mode");
        let gh = GH.replace("s['prs']['11']['headRefOid']='f'*40", "pass");
        crate::test_exec::write_executable(&root.join("bin/gh"), gh);
        let mut state = transport_state(f);
        state["retry"] = json!(true);
        save(&root, &state);
        let _hook = at_late_spec_policy(2, move || {
            assert_eq!(calls(&root).len(), 1);
            edit_policy_spec(&root, "STORY-2220", |spec| {
                spec.execution_mode = Some(ExecutionMode::Guided)
            });
        });
        let result = late_merge(f, &[11, 12], None, |train| {
            assert_eq!(train.cars.len(), 2);
            assert_eq!(train.cars[1].member.pr, 12);
            assert!(train.cars[1].member.live_cover().is_some());
        });
        expect_policy(
            f, result, 12,
            "the automatic train lands only drive specs under a mandate (STORY-2220 is guided); a human ships it",
            1,
        );
    });
}
