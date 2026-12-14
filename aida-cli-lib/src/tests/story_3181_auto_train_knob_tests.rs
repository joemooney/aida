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
    edit_bug(root, |req| req.execution_mode = Some(mode));
}

// trace:STORY-3181 | ai:claude
fn edit_bug(root: &Path, edit: impl FnOnce(&mut aida_core::Requirement)) {
    let store_root = root.join(".aida-store");
    let backend = crate::test_env::home_fixture_backend(&store_root)
        .unwrap()
        .with_auto_commit(false);
    let mut store = backend.load().unwrap();
    edit(store.get_requirement_by_spec_id_mut("BUG-2400").unwrap());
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

// Runs an automatic train merge with `state` applied to the transport and
// `at` run once when `point` is reached: the durable checkpoint of the merge
// attempt ("GitHub merge attempt"), or the end of the final check's policy
// reads ("final policy reads"). With `journal`, the production train journal
// is active at the Merge step, so the checkpoint is persisted there. Returns
// the merge result and the transport calls the merge made.
// trace:STORY-3181 | ai:claude
fn merge_at(
    f: &Fixture,
    journal: Option<&Path>,
    state_patch: impl FnOnce(&mut Value),
    point: &'static str,
    at: impl FnOnce(u64, String) + 'static,
) -> (Result<()>, Vec<String>) {
    use crate::pr_train::journal;
    prepare_scan(f);
    let root = f.root();
    let forge = GitHubForge::new(root);
    let mut live = f.live(&forge);
    let member = live.gate(11).unwrap();
    let base = live.fetch_main().unwrap();
    let train = live.build(&base, &[member]).unwrap();
    let target = live.open(&train, "train/story3181-checkpoint").unwrap();
    if let Some(dir) = journal {
        let mut entry = journal::Entry::new(train.clone(), target.branch.clone());
        entry.change_id = Some(target.id);
        entry.step = journal::Step::Merge;
        journal::activate(dir, entry).unwrap();
    }
    let mut state = transport_state(f);
    state["final_base"] = json!("main");
    state_patch(&mut state);
    save(root, &state);
    let (pr, tip) = (target.id, train.tip.clone());
    let at: Box<dyn FnOnce()> = Box::new(move || at(pr, tip));
    crate::pr_train::CHECKPOINT_HOOK.with(|h| *h.borrow_mut() = Some((point, at)));
    let lease = live.lease(target.id).unwrap();
    let before = fs::read_to_string(root.join("transport-calls"))
        .unwrap_or_default()
        .lines()
        .count();
    let result = live.merge_verified(&target, &train, lease.as_ref());
    journal::clear();
    let fired = crate::pr_train::CHECKPOINT_HOOK
        .with(|h| h.borrow_mut().take())
        .is_none();
    assert!(fired, "{point} was never reached");
    let transport = fs::read_to_string(root.join("transport-calls"))
        .unwrap_or_default()
        .lines()
        .skip(before)
        .map(str::to_owned)
        .collect();
    (result, transport)
}

// [`merge_at`] at the checkpoint, required to refuse with no forge merge.
// trace:STORY-3181 | ai:claude
fn race_before_merge_call(
    f: &Fixture,
    state_patch: impl FnOnce(&mut Value),
    at_checkpoint: impl FnOnce(u64, String) + 'static,
) -> String {
    let (result, _) = merge_at(f, None, state_patch, "GitHub merge attempt", at_checkpoint);
    assert!(
        calls(f.root()).is_empty(),
        "forge merge issued after the checkpoint"
    );
    format!("{:#}", result.unwrap_err())
}

// Race (a): a hold placed after the final gate's hold reads, while its final
// remote fetch runs. Only the post-checkpoint re-read can see it.
// trace:STORY-3181 | ai:claude
#[test]
fn story_3181_hold_placed_during_final_fetch_refuses_before_merge_call() {
    drive_case(true, true, |f, _| {
        let root = f.root().to_owned();
        let why = race_before_merge_call(
            f,
            |_| {},
            move |pr, head| {
                let record = hold_on(pr, &head);
                crate::gate::merge_hold_core::place_hold(&root, &record).unwrap();
            },
        );
        assert!(why.contains("fixture supervision hold on PR-77"), "{why}");
    });
}

// Race (b): the car's spec turns guided during the final remote metadata read.
// trace:STORY-3181 | ai:claude
#[test]
fn story_3181_mode_change_during_final_fetch_refuses_before_merge_call() {
    drive_case(true, true, |f, _| {
        let store = f.root().join(".aida-store");
        let drive = g(&store, &["rev-parse", "HEAD"]);
        set_mode(f.root(), ExecutionMode::Guided);
        let guided = g(&store, &["rev-parse", "HEAD"]);
        g(&store, &["reset", "--hard", &drive]);
        let why = race_before_merge_call(f, |s| s["final_store_head"] = json!(guided), |_, _| {});
        assert!(
            why.contains("spec execution mode changed before the merge call"),
            "{why}"
        );
        assert_eq!(g(&store, &["rev-parse", "HEAD"]), guided);
    });
}

// Race (c): the mandate is stopped during the durable transport checkpoint.
// trace:STORY-3181 | ai:claude
#[test]
fn story_3181_mandate_stopped_during_checkpoint_refuses_before_merge_call() {
    drive_case(true, true, |f, id| {
        let id = id.unwrap().to_owned();
        let tombstone = mandate::mandate_dir()
            .unwrap()
            .join(format!("{id}.stopped"));
        let stop = tombstone.clone();
        let why = race_before_merge_call(
            f,
            |_| {},
            move |_, _| {
                assert!(crate::gate::mandate_ship::mandate_still_active(&id));
                fs::write(&stop, b"").unwrap();
            },
        );
        assert!(
            why.contains("narrowed by a renewal before the merge call"),
            "{why}"
        );
        assert!(tombstone.exists());
    });
}

// Finding 1 and 6: a hold placed on the SOURCE car only, after the merge
// attempt's checkpoint is persisted in the active production journal and
// while the final check reads the store. The hold state is read last, for
// every car, so the merge is refused and nothing is written to the forge.
// trace:STORY-3181 | ai:claude
#[test]
fn story_3181_source_car_hold_during_the_final_reads_refuses_with_no_forge_write() {
    drive_case(true, true, |f, _| {
        use crate::gate::merge_hold_core as hold;
        use crate::pr_train::journal;
        let root = f.root().to_owned();
        let journal_dir = tempfile::tempdir().unwrap();
        let dir = journal_dir.path().to_owned();
        let (result, transport) = merge_at(
            f,
            Some(journal_dir.path()),
            |_| {},
            "final policy reads",
            move |_, _| {
                let persisted = journal::entries(&dir).unwrap();
                assert!(
                    persisted
                        .iter()
                        .any(|entry| entry.step == journal::Step::Merge
                            && entry.call == "GitHub merge attempt"),
                    "the merge attempt checkpoint is persisted before the hold"
                );
                let head = g(&root, &["rev-parse", "source/BUG-2400"]);
                hold::place_hold(&root, &hold_on(11, &head)).unwrap();
            },
        );
        let why = format!("{:#}", result.unwrap_err());
        assert!(why.contains("PR-11"), "{why}");
        assert!(calls(f.root()).is_empty(), "no forge merge: {why}");
        let writes: Vec<_> = transport
            .iter()
            .filter(|call| {
                ["pr merge", "pr edit", "pr close", "pr comment", "pr create"]
                    .iter()
                    .any(|verb| call.starts_with(verb))
            })
            .collect();
        assert!(writes.is_empty(), "forge writes: {writes:?}");
    });
}

// Finding 3: a categorization tag added after the refresh leaves the merge
// policy unchanged, so the train still merges.
// trace:STORY-3181 | ai:claude
#[test]
fn story_3181_neutral_tag_edit_after_refresh_still_merges() {
    drive_case(true, true, |f, _| {
        let root = f.root().to_owned();
        let (result, _) = merge_at(
            f,
            None,
            |_| {},
            "GitHub merge attempt",
            move |_, _| {
                edit_bug(&root, |req| {
                    req.tags.insert("area:fixture-category".into());
                });
            },
        );
        result.expect("a categorization tag leaves the merge policy unchanged");
        assert_eq!(calls(f.root()).len(), 1, "one forge merge");
    });
}

// Finding 5: an explicit Drain car touching a protected path, whose mode is
// cleared during the final fetch. The project's drain default for bugs is
// withdrawn for a protected path, as at the member gate, so the car now
// needs supervision: refused.
// trace:STORY-3181 | ai:claude
#[test]
fn story_3181_cleared_drain_on_a_protected_path_refuses_before_merge_call() {
    let path = "aida-cli-lib/src/gate/fixture.rs";
    drive_case_at(true, false, path, |f, _| {
        let root = f.root();
        fs::write(
            root.join(".aida/config.toml"),
            format!(
                "{FIXTURE_CONFIG}\n[landing]\nauto_train_supervised_under_mandate = true\n\
                 [gate.unset_mode]\ndefault = \"drain\"\ndrain_types = [\"bug\"]\n"
            ),
        )
        .unwrap();
        commit(root, "Drain default for bugs");
        g(root, &["push", "-q", "origin", "main"]);
        let store = root.join(".aida-store");
        edit_bug(root, |req| req.execution_mode = None);
        let cleared = g(&store, &["rev-parse", "HEAD"]);
        set_mode(root, ExecutionMode::Drain);
        let why = race_before_merge_call(f, |s| s["final_store_head"] = json!(cleared), |_, _| {});
        assert!(
            why.contains("spec execution mode changed before the merge call"),
            "{why}"
        );
        assert_eq!(g(&store, &["rev-parse", "HEAD"]), cleared);
    });
}

// Finding 4: the canonical store becomes unreadable after the refresh while
// a project-local legacy copy still matches the proof. Only the canonical
// store is evidence here: refused.
// trace:STORY-3181 | ai:claude
#[test]
fn story_3181_unreadable_canonical_store_refuses_despite_a_matching_legacy_copy() {
    drive_case(true, true, |f, _| {
        let root = f.root().to_owned();
        let why = race_before_merge_call(
            f,
            |_| {},
            move |_, _| {
                let store_root = root.join(".aida-store");
                let store = crate::test_env::home_fixture_backend(&store_root)
                    .unwrap()
                    .load()
                    .unwrap();
                aida_core::Storage::new(root.join("requirements.yaml"))
                    .save(&store)
                    .unwrap();
                fs::rename(&store_root, root.join(".aida-store-unreadable")).unwrap();
            },
        );
        assert!(
            why.contains("canonical requirements store could not be read"),
            "{why}"
        );
    });
}
