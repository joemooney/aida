//! BUG-3101 slice 0: a mandate keeps a rework hold while the verdict that
//! placed it, read again by its recorded name, still refuses the head to land.
//! Every test runs the real collection (`mandate_ship_cover`) and the real
//! `ship_decision` on records in a temporary project: an active mandate, the
//! advisor seat, the hold record, the verdict files. Only the re-validation of
//! the approval's authority is stubbed (every attestation found counts), as in
//! the step 1 proof, so the hold decides.
// trace:BUG-3101 | ai:claude

use super::*;
use crate::gate::canon::GateSpec;
use crate::gate::merge_hold_core::{self as mh, AbsorbedHold, HoldReasonKind, VerdictRef};
use crate::gate::review_verdict as rv;
use std::path::Path;

const PR: u64 = 7;
const SPEC: &str = "TASK-1";
const OLD: &str = "dddddddddddddddddddddddddddddddddddddddd";

struct Fx {
    // Field order: the ambient guard restores the environment before the
    // temporary project is removed.
    _ambient: crate::test_env::AmbientGuard,
    head: String,
    _tmp: tempfile::TempDir,
}

impl Fx {
    fn root(&self) -> &Path {
        self._tmp.path()
    }
}

fn git(dir: &Path, args: &[&str]) -> String {
    let out = crate::test_git::git_command()
        .arg("-C")
        .arg(dir)
        .args(["-c", "core.hooksPath=/dev/null", "-c", "user.name=Test"])
        .args(["-c", "user.email=test@example.invalid"])
        .args(args)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8(out.stdout).unwrap().trim().to_owned()
}

/// A project on `provider` (`gitlab` or `github`) with change 7 shipping
/// TASK-1 at `head`, the forge stubbed, the advisor seat granted and an
/// active mandate of its principal. `None` in the path-isolation parent.
fn fixture(provider: &str) -> Option<Fx> {
    if crate::test_env::run_path_isolated_test() {
        return None;
    }
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    git(root, &["init", "-q"]);
    let origin = format!("https://{provider}.com/fixture/project.git");
    git(root, &["remote", "add", "origin", &origin]);
    std::fs::write(root.join("code.rs"), "fn changed() { let x = 1; }\n").unwrap();
    git(root, &["add", "code.rs"]);
    git(root, &["commit", "-qm", "base"]);
    let base = git(root, &["rev-parse", "HEAD"]);
    git(root, &["update-ref", "refs/remotes/origin/main", &base]);
    std::fs::write(root.join("code.rs"), "fn changed() { let x = 2; }\n").unwrap();
    git(root, &["add", "code.rs"]);
    git(root, &["commit", "-qm", "change (TASK-1)"]);
    let head = git(root, &["rev-parse", "HEAD"]);
    std::fs::create_dir_all(root.join(".aida")).unwrap();
    std::fs::write(
        root.join(".aida/config.toml"),
        format!("store_path = '.aida-store'\n\n[forge]\nprovider = \"{provider}\"\n"),
    )
    .unwrap();
    let store = root.join(".aida-store");
    std::fs::create_dir(&store).unwrap();
    git(&store, &["init", "-q"]);
    let path = store.join(aida_core::object_store::relative_object_path(SPEC).unwrap());
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    let mut req = aida_core::Requirement::new("Improve a list".into(), "fixture".into());
    req.req_type = aida_core::RequirementType::Task;
    req.execution_mode = Some(aida_core::ExecutionMode::Drive);
    req.spec_id = Some(SPEC.into());
    std::fs::write(&path, serde_yaml::to_string(&req).unwrap()).unwrap();
    git(&store, &["add", "-A"]);
    git(&store, &["commit", "-qm", "store"]);
    let gh = root.join("gh-stub");
    crate::test_exec::write_executable(&gh, format!("#!/bin/sh\nprintf '%s\\n' '{{\"baseRefName\":\"main\",\"headRefName\":\"feature\",\"headRefOid\":\"{head}\"}}'\n"));
    let glab = root.join("glab-stub");
    let mr = format!("{{\"target_branch\":\"main\",\"source_branch\":\"feature\",\"sha\":\"{head}\",\"state\":\"opened\"}}");
    crate::test_exec::write_executable(&glab, format!("#!/bin/sh\ncase \" $* \" in *\" --include \"*) printf 'HTTP/2.0 200 OK\\n\\n';; esac\nprintf '%s\\n' '{mr}'\n"));
    let ambient = crate::test_env::AmbientGuard::hermetic_with_seat_and(
        root,
        "advisor",
        &[],
        &[
            ("USER", Some(crate::test_env::HERMETIC_TEST_USER)),
            ("AIDA_TEST_GH_BINARY", Some(gh.to_str().unwrap())),
            ("AIDA_TEST_GLAB_BINARY", Some(glab.to_str().unwrap())),
        ],
    );
    git(&store, &["add", "-A"]);
    git(&store, &["commit", "--allow-empty", "-qm", "seat roster"]);
    let mandate = Mandate {
        id: "6f1c1d6e-0000-4000-8000-000000003101".into(),
        principal: crate::current_user_id(None),
        seat: MANDATE_SEAT.into(),
        scope: SCOPE_SHIP_HELD.into(),
        include_supervised: false,
        include_gate_paths: false,
        reason: Some("fire".into()),
        issued_at: Utc::now() - Duration::minutes(1),
        expires_at: Utc::now() + Duration::hours(1),
        revoked_at: None,
        revoked_by: None,
        scopes: Default::default(),
        kind: None,
        renewals: Vec::new(),
        relay_parent: None,
        revived: None,
    };
    let dir = mandate_dir().unwrap();
    std::fs::create_dir_all(&dir).unwrap();
    let file = dir.join(format!("{}.json", mandate.id));
    std::fs::write(&file, serde_json::to_vec(&mandate).unwrap()).unwrap();
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o600)).unwrap();
    Some(Fx {
        _ambient: ambient,
        head,
        _tmp: tmp,
    })
}

/// One verdict under `key` at `sha` (`None`: names no commit), with a human
/// receipt: the spec's by rev-a (indexed by the spec), any other by rev-b.
fn put(fx: &Fx, key: &str, verdict: &str, sha: Option<&str>, min: u32) {
    let who = if key == SPEC { "rev-a" } else { "rev-b" };
    let at = format!("2026-12-01T10:{min:02}:00Z");
    let mut record = serde_json::json!({"verdict": verdict, "recorded_by": who, "recorded_at": at});
    if let Some(sha) = sha {
        record["reviewed_sha"] = sha.into();
        record["recorder_attestation"] = serde_json::json!({"sha": sha, "human_at_tty": true,
            "receipt_id": format!("rcpt-{who}-{min}"),
            "identity": [format!("session:{who}"), format!("proc:{min}@t0")]});
    }
    let spec = (key == SPEC).then(|| GateSpec::with_key(SPEC, None));
    let path = rv::verdict_path(fx.root(), key);
    let record = record.as_object().unwrap();
    crate::gate::ledger::record_verdict_at(&path, record, spec.as_ref()).unwrap();
}

/// The spec approved at the head by another reviewer (rev-a), and the
/// refusal of `sha` by rev-b under `key` (none when `sha` is `None`).
fn records(fx: &Fx, key: &str, sha: Option<&str>) {
    put(fx, SPEC, "approved", Some(&fx.head), 0);
    if let Some(sha) = sha {
        put(fx, key, "request-changes", Some(sha), 1);
    }
}

/// The refusal's rework hold as the collector arms it for a verdict with no
/// spec ids (BUG-3020, `merge_hold::place_collected_refusal`): named by the
/// change's own key (MR-7 on GitLab, PR-7 on GitHub, step 1 table A.4).
fn arm(fx: &Fx, key: &str, sha: Option<&str>) {
    let (sha, by) = (sha.map(String::from), Some("rev-b".into()));
    let hold = mh::refusal_hold(PR, key, "CHANGES REQUESTED", sha, by);
    mh::place_collected_hold(fx.root(), &hold).unwrap();
}

/// `ship_decision` with the approval's authority re-validated and the
/// advisor as the shipping session; everything else as collected.
fn decide(c: &ShipCheck<'_>) -> std::result::Result<String, MandateRefusal> {
    let mut policy = c.policy.clone();
    policy.shipper = vec!["session:advisor-shipper".into()];
    policy.reviewed_committed_at = Some("2026-12-01T09:00:00Z".parse().unwrap());
    for v in c.candidates {
        if let Some(a) = v.attestation.as_ref() {
            if let Some(k) = a.authority_key(v.recorded_at.as_deref()) {
                policy.verified_authority.insert(k, a.identity.clone());
            }
        }
    }
    ship_decision(&ShipCheck {
        policy: &policy,
        carry_over: c.carry_over.clone(),
        ship_gate: c.ship_gate.clone(),
        hold_clear_gate: c.hold_clear_gate.clone(),
        ..*c
    })
}

/// The mandate cover for change 7, as ship and the train collect it;
/// `released` = the look directly before the merge, after the release.
fn cover(
    fx: &Fx,
    released: Option<&mh::MergeHoldRecord>,
) -> std::result::Result<crate::gate::mandate_ship::MandateCover, MandateRefusal> {
    let subject = crate::ReviewPrSubject {
        head_ref: "feature".into(),
        commit_subjects: vec!["change (TASK-1)".into()],
    };
    let head = fx.head.clone();
    crate::with_review_pr_subject(subject, || {
        crate::gate::mandate_ship::mandate_ship_cover(
            fx.root(),
            fx.root(),
            fx.root(),
            PR,
            &[SPEC.into()],
            Some("feature"),
            || Some(head),
            false,
            decide,
            false,
            released,
        )
    })
}

/// Decide, then release the hold under the mandate when it covers, as ship
/// does. Returns the decision and whether the hold is still there.
fn ship(fx: &Fx) -> (std::result::Result<String, MandateRefusal>, bool) {
    let record = mh::read_hold_record(fx.root(), PR).expect("the hold is armed");
    let decision = cover(fx, None).map(|c| {
        mh::release_hold_under_mandate(fx.root(), &record, &c.principal, &c.id, None).unwrap();
        c.id
    });
    (decision, mh::read_hold(fx.root(), PR).is_some())
}

/// The decision is this new refusal, naming `key` and `why`; its text.
fn refused(decision: &std::result::Result<String, MandateRefusal>, key: &str, why: &str) -> String {
    match decision {
        Err(r @ MandateRefusal::ReworkUnanswered { key: k, why: w })
            if k == key && w.contains(why) =>
        {
            r.message(PR)
        }
        other => {
            panic!("expected the rework hold's own verdict {key} to refuse ({why}): {other:?}")
        }
    }
}

/// Ship: refused for `why` under `key`, and the hold is still there.
fn kept(fx: &Fx, key: &str, why: &str) -> String {
    let (decision, held) = ship(fx);
    assert!(held, "the hold must still be there after the refusal");
    refused(&decision, key, why)
}

/// Ship: covered, and the mandate released the hold.
fn ships(fx: &Fx) {
    let (decision, held) = ship(fx);
    assert!(decision.is_ok() && !held, "{decision:?} held={held}");
}

const AT_HEAD: &str = "still says CHANGES REQUESTED at commit";
const UNREAD: &str = "could not be read or is not there";

/// The bold row of A.1 on GitLab: the refusal lies only under MR-7, another
/// reviewer approved the spec at the same head. The mandate keeps the hold.
#[test]
fn bug_3101_gitlab_refusal_under_mr_keeps_the_hold_beside_another_approval() {
    let Some(fx) = fixture("gitlab") else { return };
    records(&fx, "MR-7", Some(&fx.head));
    arm(&fx, "MR-7", Some(&fx.head));
    let armed = mh::read_hold_record(fx.root(), PR).unwrap().verdict_ref;
    assert_eq!(armed.map(|r| r.key).as_deref(), Some("MR-7"));
    let text = kept(&fx, "MR-7", AT_HEAD);
    let parts = [
        "MR-7",
        &fx.head[..12],
        "rev-b",
        ".aida/review-verdicts/MR-7.json",
    ];
    for part in parts.into_iter().chain([
        "reviews this head again",
        "`aida merge-hold clear 7` (recorded) and then `aida pr ship 7`",
        "an approval filed under another name does not lift it",
    ]) {
        assert!(text.contains(part), "{part} missing from: {text}");
    }
    for gone in ["record an approval", "by another reviewer"] {
        assert!(!text.to_lowercase().contains(gone), "{gone}: {text}");
    }
}

/// The same on a GitHub root, the refusal under PR-7.
#[test]
fn bug_3101_github_refusal_under_pr_keeps_the_hold_beside_another_approval() {
    let Some(fx) = fixture("github") else { return };
    records(&fx, "PR-7", Some(&fx.head));
    arm(&fx, "PR-7", Some(&fx.head));
    kept(&fx, "PR-7", AT_HEAD);
}

/// A refusal of an older head, an approval at the new head: ships as today.
#[test]
fn bug_3101_refusal_of_an_older_head_ships_on_the_approval_at_the_head() {
    let Some(fx) = fixture("gitlab") else { return };
    records(&fx, "MR-7", Some(OLD));
    arm(&fx, "MR-7", Some(OLD));
    ships(&fx);
}

/// The refusing name now carries an approval at the head: ships.
#[test]
fn bug_3101_the_refusing_name_approving_the_head_ships() {
    let Some(fx) = fixture("gitlab") else { return };
    records(&fx, "MR-7", Some(&fx.head));
    arm(&fx, "MR-7", Some(&fx.head));
    put(&fx, "MR-7", "approved", Some(&fx.head), 2);
    ships(&fx);
}

/// The verdict missing, unreadable, or naming no commit: refused each time.
#[test]
fn bug_3101_a_missing_unreadable_or_commitless_verdict_keeps_the_hold() {
    let Some(fx) = fixture("gitlab") else { return };
    records(&fx, "MR-7", None);
    arm(&fx, "MR-7", Some(&fx.head));
    assert!(kept(&fx, "MR-7", UNREAD).contains("rev-b"));
    let file = rv::verdict_path(fx.root(), "MR-7");
    std::fs::create_dir_all(file.parent().unwrap()).unwrap();
    std::fs::write(&file, "{ not json").unwrap();
    kept(&fx, "MR-7", UNREAD);
    drop(fx);
    let Some(fx) = fixture("gitlab") else { return };
    records(&fx, "MR-7", None);
    put(&fx, "MR-7", "request-changes", None, 1);
    arm(&fx, "MR-7", None);
    kept(&fx, "MR-7", "names no commit");
}

/// A rework hold absorbed into a supervision hold is judged the same way.
#[test]
fn bug_3101_an_absorbed_rework_hold_inside_a_supervision_hold_is_judged() {
    let Some(fx) = fixture("gitlab") else { return };
    records(&fx, "MR-7", Some(&fx.head));
    let mut hold = mh::typed_hold(PR, HoldReasonKind::Supervision, "operator review", None);
    let (head, by) = (Some(fx.head.clone()), Some("rev-b".to_string()));
    hold.absorbed.push(AbsorbedHold {
        reason_kind: HoldReasonKind::Rework,
        detail: "CHANGES REQUESTED for MR-7".into(),
        recused_principals: Vec::new(),
        target_head_sha: head.clone(),
        spec: None,
        placed_by: None,
        verdict_ref: Some(VerdictRef::new("MR-7", Some(PR), head, by)),
    });
    mh::place_hold(fx.root(), &hold).unwrap();
    assert_eq!(
        mh::read_hold_record(fx.root(), PR).unwrap().absorbed.len(),
        1
    );
    kept(&fx, "MR-7", AT_HEAD);
}

/// The look directly before the merge (`released_hold`): a refusal of the
/// head recorded after the release and before the merge is seen.
#[test]
fn bug_3101_a_refusal_recorded_after_the_release_is_seen_before_the_merge() {
    let Some(fx) = fixture("gitlab") else { return };
    records(&fx, "MR-7", Some(OLD));
    arm(&fx, "MR-7", Some(OLD));
    let record = mh::read_hold_record(fx.root(), PR).unwrap();
    ships(&fx);
    assert!(
        cover(&fx, Some(&record)).is_ok(),
        "nothing new: the merge goes on"
    );
    put(&fx, "MR-7", "request-changes", Some(&fx.head), 3);
    refused(&cover(&fx, Some(&record)).map(|c| c.id), "MR-7", AT_HEAD);
}

/// A rework hold without `verdict_ref`: as today (what stays open).
#[test]
fn bug_3101_a_rework_hold_without_verdict_ref_is_released_as_today() {
    let Some(fx) = fixture("gitlab") else { return };
    records(&fx, "MR-7", Some(&fx.head));
    let head = Some(fx.head.clone());
    let hold = mh::typed_hold(PR, HoldReasonKind::Rework, "CHANGES REQUESTED", head);
    mh::place_hold(fx.root(), &hold).unwrap();
    ships(&fx);
}

const PLACED_AT_HEAD: &str = "the head to land, and no verdict at that commit could be read";

/// T1: MR-7 refuses the head, then a NEWER verdict under MR-7 is recorded
/// for another commit (an approval, then a refusal). The newest verdict no
/// longer names the head; only the read at the head keeps the hold. The hold
/// names the older commit, so the placing verdict's own check does not decide.
#[test]
fn bug_3101_a_newer_verdict_at_another_commit_does_not_hide_the_refusal_of_the_head() {
    for later in ["approved", "request-changes"] {
        let Some(fx) = fixture("gitlab") else { return };
        records(&fx, "MR-7", Some(&fx.head));
        arm(&fx, "MR-7", Some(OLD));
        put(&fx, "MR-7", later, Some(OLD), 2);
        let newest = rv::read_recorded_verdict(fx.root(), "MR-7").unwrap();
        assert_eq!(newest.reviewed_sha.as_deref(), Some(OLD), "{later}");
        kept(&fx, "MR-7", AT_HEAD);
    }
}

/// A plain verdict file under `key` in `root` (`sha` `None`: names no commit).
fn file(root: &Path, key: &str, verdict: &str, sha: Option<&str>) {
    let mut record = serde_json::json!({"verdict": verdict, "recorded_by": "rev-b",
        "recorded_at": "2026-12-01T10:05:00Z"});
    if let Some(sha) = sha {
        record["reviewed_sha"] = sha.into();
    }
    let path = rv::verdict_path(root, key);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, record.to_string()).unwrap();
}

/// The broken current verdict file under MR-7 in `root`: there, not a verdict.
fn broken(root: &Path) {
    let path = rv::verdict_path(root, "MR-7");
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, "{ not json").unwrap();
}

/// The real read of both roots (`main_worktree`, `project_root`) for the
/// MR-7 rework hold placed for `placed`, judged at `head`.
fn judge(main: &Path, project: &Path, placed: &str, head: &str) -> Option<MandateRefusal> {
    let by = Some("rev-b".to_string());
    let hold = mh::refusal_hold(PR, "MR-7", "CHANGES REQUESTED", Some(placed.into()), by);
    let found = crate::gate::mandate_ship::rework_verdicts(main, project, Some(&hold), Some(head));
    rework_refusal(&found, Some(head))
}

/// Two fresh roots, the environment hermetic for the reads.
fn roots() -> Option<(Fx, tempfile::TempDir, tempfile::TempDir)> {
    let fx = fixture("gitlab")?;
    Some((
        fx,
        tempfile::tempdir().unwrap(),
        tempfile::tempdir().unwrap(),
    ))
}

/// T2: the refusal of the head only in one root, an older verdict under the
/// same key in the other, in both directions: refused each time.
#[test]
fn bug_3101_the_refusal_of_the_head_in_either_root_keeps_the_hold() {
    let Some((fx, a, b)) = roots() else { return };
    let (a, b) = (a.path(), b.path());
    file(a, "MR-7", "request-changes", Some(&fx.head));
    file(b, "MR-7", "request-changes", Some(OLD));
    for (main, project) in [(a, b), (b, a)] {
        refused(
            &as_decision(judge(main, project, OLD, &fx.head)),
            "MR-7",
            AT_HEAD,
        );
    }
}

/// A pure judgment as a ship decision: no refusal reads as covered.
fn as_decision(r: Option<MandateRefusal>) -> std::result::Result<String, MandateRefusal> {
    r.map_or(Ok(String::new()), Err)
}

/// T3: the one verdict at the head, by its word, and the head unknown.
#[test]
fn bug_3101_only_an_approval_or_a_closed_verdict_at_the_head_releases() {
    const HEAD: &str = "eeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee";
    let verdict = |word: &str, closed: bool| {
        let mut v = serde_json::json!({"verdict": word, "reviewed_sha": HEAD,
            "recorded_by": "rev-b", "recorded_at": "2026-12-01T10:05:00Z"});
        if closed {
            v["closed_by_merge"] = "ffffffffffff".into();
        }
        rv::parse_recorded_verdict(&v.to_string()).unwrap()
    };
    let by = Some("rev-b".to_string());
    let held = |word: &str, closed: bool, head: Option<&str>| {
        let verdicts = [ReworkVerdict {
            verdict_ref: VerdictRef::new("MR-7", Some(PR), Some(HEAD.into()), by.clone()),
            found: vec![verdict(word, closed)],
            unreadable: false,
        }];
        rework_refusal(&verdicts, head).is_some()
    };
    let table = [
        ("waiting", false, Some(HEAD), true),
        ("looks fine to me", false, Some(HEAD), true),
        ("rejected", false, Some(HEAD), true),
        ("approved", false, Some(HEAD), false),
        ("request-changes", true, Some(HEAD), false),
        ("approved", false, None, true),
    ];
    for (word, closed, head, refuses) in table {
        let row = format!("{word} closed={closed} head={head:?}");
        assert_eq!(held(word, closed, head), refuses, "{row}");
    }
}

/// T4: the hold names the head and only an older verdict under its key can
/// be read: refused. The hold names the older commit and that verdict can
/// be read: ships as today.
#[test]
fn bug_3101_the_verdict_that_placed_a_hold_on_the_head_must_be_read() {
    let Some(fx) = fixture("gitlab") else { return };
    records(&fx, "MR-7", Some(OLD));
    arm(&fx, "MR-7", Some(&fx.head));
    let text = kept(&fx, "MR-7", PLACED_AT_HEAD);
    assert!(text.contains(&fx.head[..12]), "{text}");
    drop(fx);
    let Some(fx) = fixture("gitlab") else { return };
    records(&fx, "MR-7", Some(OLD));
    arm(&fx, "MR-7", Some(OLD));
    ships(&fx);
}

/// T5: a current verdict file that is there but is not a verdict refuses,
/// whatever another root or the archive in the same root says; a missing
/// file in one root does not.
#[test]
fn bug_3101_a_record_that_is_there_but_unreadable_keeps_the_hold() {
    let Some((fx, a, b)) = roots() else { return };
    let (a, b, head) = (a.path(), b.path(), fx.head.as_str());
    file(b, "MR-7", "approved", Some(head));
    assert!(
        judge(a, b, head, head).is_none(),
        "missing in one root: ships"
    );
    assert!(
        judge(b, a, head, head).is_none(),
        "missing in one root: ships"
    );
    broken(a);
    for (main, project) in [(a, b), (b, a)] {
        refused(
            &as_decision(judge(main, project, head, head)),
            "MR-7",
            UNREAD,
        );
    }
    let c = rv::verdict_archive_dir(&rv::verdict_path(a, "MR-7")).unwrap();
    std::fs::create_dir_all(&c).unwrap();
    let archived = serde_json::json!({"verdict": "approved", "reviewed_sha": head,
        "recorded_by": "rev-b", "recorded_at": "2026-12-01T10:06:00Z"});
    std::fs::write(c.join(format!("{head}.json")), archived.to_string()).unwrap();
    let seen = rv::read_verdict_for_sha(a, "MR-7", head).map(|v| v.kind.approves());
    assert_eq!(
        seen,
        Some(true),
        "the archived approval of the head is read"
    );
    refused(&as_decision(judge(a, a, head, head)), "MR-7", UNREAD);
}
