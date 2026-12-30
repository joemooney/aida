//! STORY-1917 Slice 3 tests: the `flow` and `train` runners, and
//! `DispatchExecutionContext` in-process authority
//! re-verification (`TASK-2344` / advisor ruling Q2).
// trace:STORY-1917 trace:TASK-2343 trace:TASK-2344 | ai:agy

use super::*;
use crate::dispatch::dispatch_flow::{
    acquire_train_dispatch_lock, ensure_clean_aida_store, TEST_FLOW_SHIP_HOOK,
    TEST_FLOW_TRAIN_HOOK, TEST_FLOW_WAIT_CI_HOOK,
};
use crate::dispatch::*;
use crate::gate::dispatch_auth::DispatchExecutionContext;
use crate::gate::dispatch_io::*;
use crate::gate::dispatch_lock::acquire_dispatch_lock;
use crate::gate::mandate::{self, Mandate, Scope};
use chrono::Duration;
use std::collections::BTreeSet;
use std::path::PathBuf;

fn git(dir: &Path, args: &[&str]) {
    let out = crate::test_git::git_command()
        .arg("-C")
        .arg(dir)
        .args([
            "-c",
            "core.hooksPath=/dev/null",
            "-c",
            "user.name=Test",
            "-c",
            "user.email=test@example.invalid",
            "-c",
            "commit.gpgsign=false",
        ])
        .args(args)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "git {args:?} failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

fn write_spec(store_root: &Path, id: &str, req: &aida_core::Requirement) {
    let rel = aida_core::object_store::relative_object_path(id).unwrap();
    let path = store_root.join(rel);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, serde_yaml::to_string(req).unwrap()).unwrap();
}

fn plain_req(id: &str) -> aida_core::Requirement {
    let mut req = aida_core::Requirement::new(format!("Title for {id}"), "body".into());
    req.spec_id = Some(id.to_string());
    req.req_type = aida_core::RequirementType::Task;
    req.status = aida_core::RequirementStatus::Approved;
    req.execution_mode = Some(aida_core::ExecutionMode::Drive);
    req
}

struct FlowFixture {
    _tmp: tempfile::TempDir,
    root: PathBuf,
    store: PathBuf,
    mandate_dir: PathBuf,
    principal: String,
    ambient: crate::test_env::AmbientGuard,
}

impl FlowFixture {
    fn new(delegable: &[&str]) -> Self {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("repo");
        std::fs::create_dir_all(&root).unwrap();
        git(&root, &["init", "-q", "-b", "main"]);
        std::fs::write(
            root.join(".gitignore"),
            ".aida/*\n!.aida/config.toml\n.aida-store/\n.aida-store\n",
        )
        .unwrap();
        std::fs::create_dir_all(root.join(".aida")).unwrap();
        std::fs::write(
            root.join(".aida/config.toml"),
            "store_path = \".aida-store\"\n",
        )
        .unwrap();
        git(&root, &["add", ".gitignore", ".aida/config.toml"]);
        git(&root, &["commit", "-qm", "init repo"]);
        let head = crate::test_git::git_command()
            .arg("-C")
            .arg(&root)
            .args(["rev-parse", "HEAD"])
            .output()
            .unwrap();
        let sha = String::from_utf8(head.stdout).unwrap().trim().to_string();
        git(&root, &["update-ref", "refs/remotes/origin/main", &sha]);
        git(
            &root,
            &[
                "symbolic-ref",
                "refs/remotes/origin/HEAD",
                "refs/remotes/origin/main",
            ],
        );

        let store = root.join(".aida-store");
        std::fs::create_dir_all(store.join("objects")).unwrap();
        git(&store, &["init", "-q", "-b", "main"]);
        write_spec(&store, "TASK-100", &plain_req("TASK-100"));
        write_spec(&store, "STORY-1917", &plain_req("STORY-1917"));

        let ambient = crate::test_env::AmbientGuard::hermetic_with_seat_and(
            &root,
            "advisor",
            delegable,
            &[("USER", Some(crate::test_env::HERMETIC_TEST_USER))],
        );
        git(&store, &["add", "-A"]);
        git(&store, &["commit", "-qm", "init store"]);

        let principal = crate::current_user_id(None);
        let mandate_dir = tmp.path().join("mandates");
        std::fs::create_dir_all(&mandate_dir).unwrap();

        Self {
            _tmp: tmp,
            root,
            store,
            mandate_dir,
            principal,
            ambient,
        }
    }

    fn start_mandate(&self, scopes: &[Scope], include_supervised: bool) -> Mandate {
        let set: BTreeSet<Scope> = scopes.iter().copied().collect();
        mandate::start_with_scopes(
            &self.mandate_dir,
            &|| Ok(()),
            &self.principal,
            Duration::hours(4),
            Some("test slice 3".into()),
            false,
            include_supervised,
            set,
            Utc::now(),
        )
        .unwrap()
    }

    fn write_executable_script(&self, name: &str, body: &str) -> PathBuf {
        let p = self._tmp.path().join(name);
        crate::test_exec::write_executable(&p, body);
        p
    }
}

struct FlowHookGuard;

impl Drop for FlowHookGuard {
    fn drop(&mut self) {
        TEST_AIDA_BIN.with(|c| *c.borrow_mut() = None);
        TEST_AGENT_BIN.with(|c| *c.borrow_mut() = None);
        TEST_FLOW_SHIP_HOOK.with(|c| *c.borrow_mut() = None);
        TEST_FLOW_TRAIN_HOOK.with(|c| *c.borrow_mut() = None);
        TEST_FLOW_WAIT_CI_HOOK.with(|c| *c.borrow_mut() = None);
    }
}

fn write_approved_verdict(root: &Path, pr: u64, head_sha: &str, verdict_word: &str) {
    if verdict_word == "APPROVED" {
        // Synthetic heads in this runner fixture resolve to a real commit
        // date; durable independent authority is no longer optional.
        git(
            root,
            &["update-ref", &format!("refs/heads/{head_sha}"), "HEAD"],
        );
        write_attested_approval(root, pr, head_sha);
        return;
    }
    let verdicts_dir = root.join(".aida").join("review-verdicts");
    std::fs::create_dir_all(&verdicts_dir).unwrap();
    let rec = serde_json::json!({
        "schema_version": 1,
        "pr": pr,
        "verdict": verdict_word,
        "head_sha": head_sha,
        "timestamp": Utc::now().to_rfc3339(),
        "reviewer_session": "rev-session-1",
        "reviewer_vendor": "claude",
        "reviewer_model": "claude-opus-4-7",
        "author_vendor": "claude",
        "author_model": "claude-opus-4-7",
        "findings_count": usize::from(verdict_word != "APPROVED"),
        "summary": format!("verdict {verdict_word} at {head_sha}"),
        "spec_ids": ["TASK-100"],
        "grant_id": std::env::var(crate::gate::seat_authority::GRANT_ENV).ok(),
        "findings": [],
    });
    let path = verdicts_dir.join(format!("PR-{pr}.json"));
    std::fs::write(&path, serde_json::to_vec_pretty(&rec).unwrap()).unwrap();
}

/// The three checks that ask whether an advisor grant is valid NOW (both
/// dispatch re-checks and `advisor_live`) refuse a live grant whose parent was
/// put away: in date, with a revocation still to come, or ended since the
/// instant that is asked about.
// trace:STORY-4458 | ai:claude
#[test]
fn story_4458_a_put_away_parent_admits_no_child() {
    use crate::gate::seat_authority::{self as sa, SeatGrant};
    let mut f = FlowFixture::new(&["reviewer", "implementer"]);
    f.start_mandate(&[Scope::ShipHeld, Scope::Dispatch], false);
    let now = Utc::now();
    let verb = DispatchRequestVerb::Flow {
        pr: 4458,
        no_ship: false,
        vendor: Some(DispatchVendor::Claude),
    };
    let sub = submit_request(&f.root, &f.mandate_dir, &f.principal, &verb, now).unwrap();
    let id = &sub.request.id;
    let (_, mut res) = load_pair(&f.root, id).unwrap();
    res.status = DispatchStatus::Running;
    res.started_at = Some(now);
    res.worker_pid = Some(std::process::id());
    res.worker_start = crate::process_probe::process_start_identity(std::process::id());
    res.claim_token = Some("claim".into());
    let bytes = serde_json::to_vec(&res).unwrap();
    write_private_atomic(&result_path(&f.root, id), &bytes).unwrap();
    let ctx = DispatchExecutionContext::establish(&f.root, &f.mandate_dir, id, "claim", now)
        .expect("establish");

    let mut child = sa::read_grant(&sub.request.requester_grant_id).unwrap();
    crate::mandate_drive::stamp_grant_turn(Some(&child.id), now);
    let copy = |g: &SeatGrant| SeatGrant {
        id: Uuid::new_v4().to_string(),
        ..g.clone()
    };
    let (serve, mut parent) = (copy(&child), copy(&child));
    parent.delegable_seats = vec!["advisor".into()];
    child.parent_grant_id = Some(parent.id.clone());
    let live = |id: &str| sa::grant_dir().unwrap().join(format!("{id}.json"));
    for g in [&serve, &parent, &child] {
        write_private_atomic(&live(&g.id), &serde_json::to_vec(g).unwrap()).unwrap();
    }
    f.ambient.set_key(sa::GRANT_ENV, &serve.id);
    let answers = || {
        let admitted = crate::gate::dispatch_authority::admit_execution(
            &f.root,
            &f.mandate_dir,
            &sub.request,
            true,
            now,
        );
        [
            ctx.reverify(now, true).map_err(|e| format!("{e:#}")),
            admitted.map(|_| ()).map_err(|refusal| refusal.reason),
            crate::mandate_drive::advisor_live(&f.root, now)
                .then_some(())
                .ok_or("no longer valid".into()),
        ]
    };
    let shard = sa::grant_archive_dir().unwrap().join(&parent.id[..2]);
    std::fs::create_dir_all(&shard).unwrap();
    let archived = shard.join(format!("{}.json", parent.id));
    let cases = [
        ("in date", parent.expires_at, None),
        (
            "revoked from ten minutes on",
            parent.expires_at,
            Some(now + Duration::minutes(10)),
        ),
        ("ended since", now + Duration::milliseconds(1), None),
    ];
    for (what, expires, revoked) in cases {
        (parent.expires_at, parent.revoked_at) = (expires, revoked);
        write_private_atomic(&live(&parent.id), &serde_json::to_vec(&parent).unwrap()).unwrap();
        assert_eq!(answers(), [Ok(()), Ok(()), Ok(())], "{what}: live");
        std::fs::rename(live(&parent.id), &archived).unwrap();
        for answer in answers() {
            assert!(answer.unwrap_err().contains("no longer valid"), "{what}");
        }
    }
}

// trace:STORY-1917 trace:TASK-2344 | ai:agy
#[test]
fn task_2344_q2_dispatch_execution_context_establish_and_reverify_all_six_checks() {
    let mut f = FlowFixture::new(&["reviewer", "implementer"]);
    let mandate_a = f.start_mandate(&[Scope::ShipHeld, Scope::Dispatch], false);
    let now = Utc::now();

    let sub = submit_request(
        &f.root,
        &f.mandate_dir,
        &f.principal,
        &DispatchRequestVerb::Flow {
            pr: 301,
            no_ship: false,
            vendor: Some(DispatchVendor::Claude),
        },
        now,
    )
    .unwrap();

    // Claim the request under tick.lock for the current test process PID.
    let claim_token = Uuid::new_v4().to_string();
    let my_pid = std::process::id();
    let my_start = crate::process_probe::process_start_identity(my_pid);
    {
        let _lock = acquire_dispatch_lock(&f.root).unwrap();
        let (_, mut res) = load_pair(&f.root, &sub.request.id).unwrap();
        res.status = DispatchStatus::Running;
        res.started_at = Some(now);
        res.worker_pid = Some(my_pid);
        res.worker_start = my_start.clone();
        res.claim_token = Some(claim_token.clone());
        write_private_atomic(
            &result_path(&f.root, &sub.request.id),
            &serde_json::to_vec_pretty(&res).unwrap(),
        )
        .unwrap();
    }

    let ctx = DispatchExecutionContext::establish(
        &f.root,
        &f.mandate_dir,
        &sub.request.id,
        &claim_token,
        now,
    )
    .expect("establish DispatchExecutionContext");
    assert_eq!(ctx.request_id(), sub.request.id);
    assert_eq!(ctx.mandate_id(), mandate_a.id);
    ctx.reverify(now, true)
        .expect("all 6 authority checks pass initially");

    // Check 1: Stopping exact `mandate_a` and starting a replacement `mandate_b`
    // with `[ShipHeld, Dispatch]` must STILL fail `ctx.reverify` naming `mandate_a`.
    mandate::stop(&f.mandate_dir, &|| Ok(()), &f.principal, now).unwrap();
    let mandate_b = f.start_mandate(&[Scope::ShipHeld, Scope::Dispatch], false);
    assert_ne!(mandate_a.id, mandate_b.id);
    let err_mandate = ctx.reverify(now, true).unwrap_err();
    assert!(
        err_mandate.to_string().contains(&mandate_a.id)
            && err_mandate
                .to_string()
                .to_ascii_lowercase()
                .contains("stopped"),
        "reverify must reject replacement mandate B and name stopped mandate A, got: {err_mandate:#}"
    );

    // Restore mandate A as active on disk (removing the `<id>.stopped` tombstone
    // and replacement mandate B) for subsequent isolated checks.
    std::fs::remove_file(f.mandate_dir.join(format!("{}.stopped", mandate_a.id))).unwrap();
    std::fs::remove_file(f.mandate_dir.join(format!("{}.json", mandate_b.id))).unwrap();
    ctx.reverify(now, true)
        .expect("reverify succeeds once mandate A is restored");

    // Check 2: Requester grant loses `"reviewer"` delegation or is revoked.
    let grant_id = sub.request.requester_grant_id.clone();
    let grant_file = crate::gate::seat_authority::grant_dir()
        .unwrap()
        .join(format!("{grant_id}.json"));
    let orig_grant_bytes = std::fs::read(&grant_file).unwrap();
    {
        let mut grant_rec = crate::gate::seat_authority::read_grant(&grant_id).unwrap();
        grant_rec.delegable_seats.clear();
        write_private_atomic(&grant_file, &serde_json::to_vec_pretty(&grant_rec).unwrap()).unwrap();
        let err_deleg = ctx.reverify(now, true).unwrap_err();
        assert!(
            err_deleg
                .to_string()
                .contains("no longer delegates `reviewer`"),
            "expected reviewer delegation refusal, got: {err_deleg:#}"
        );

        // Create a separate valid serve grant in `AIDA_SESSION_GRANT` so Check 3 (serve grant)
        // passes while Check 6 (requester grant revoked) is tested directly!
        let serve_grant_id = Uuid::new_v4().to_string();
        let mut serve_grant_rec: crate::gate::seat_authority::SeatGrant =
            serde_json::from_slice(&orig_grant_bytes).unwrap();
        serve_grant_rec.id = serve_grant_id.clone();
        let serve_grant_file = crate::gate::seat_authority::grant_dir()
            .unwrap()
            .join(format!("{serve_grant_id}.json"));
        write_private_atomic(
            &serve_grant_file,
            &serde_json::to_vec_pretty(&serve_grant_rec).unwrap(),
        )
        .unwrap();
        f.ambient
            .set_key(crate::gate::seat_authority::GRANT_ENV, &serve_grant_id);

        grant_rec.delegable_seats = vec!["reviewer".into(), "implementer".into()];
        grant_rec.revoked_at = Some(now);
        write_private_atomic(&grant_file, &serde_json::to_vec_pretty(&grant_rec).unwrap()).unwrap();
        let err_revoked = ctx.reverify(now, true).unwrap_err();
        assert!(
            format!("{err_revoked:#}").contains("requester advisor grant")
                && format!("{err_revoked:#}").contains("no longer valid"),
            "expected revoked requester grant refusal in Check 6, got: {err_revoked:#}"
        );
        f.ambient
            .set_key(crate::gate::seat_authority::GRANT_ENV, &grant_id);
        let _ = std::fs::remove_file(&serve_grant_file);
    }
    write_private_atomic(&grant_file, &orig_grant_bytes).unwrap();
    ctx.reverify(now, true).unwrap();

    // Check 3: Serve grant unbound / missing in AIDA_SESSION_GRANT.
    f.ambient.unset_key(crate::gate::seat_authority::GRANT_ENV);
    let err_serve = ctx.reverify(now, true).unwrap_err();
    assert!(
        format!("{err_serve:#}").contains("no session grant is set"),
        "expected missing serve grant refusal, got: {err_serve:#}"
    );
    f.ambient
        .set_key(crate::gate::seat_authority::GRANT_ENV, &grant_id);
    ctx.reverify(now, true).unwrap();

    // Check 4: `HumanGates` (`GateOp::Ship` or `GateOp::Dispatch`) added to committed `origin/main:.aida/config.toml`.
    let orig_cfg = std::fs::read_to_string(f.root.join(".aida/config.toml")).unwrap();
    std::fs::write(
        f.root.join(".aida/config.toml"),
        "store_path = \".aida-store\"\n\n[mandate.human_gates]\nops = [\"ship\"]\n",
    )
    .unwrap();
    git(&f.root, &["add", ".aida/config.toml"]);
    git(&f.root, &["commit", "-qm", "enable ship gate"]);
    let gated_sha = String::from_utf8(
        crate::test_git::git_command()
            .arg("-C")
            .arg(&f.root)
            .args(["rev-parse", "HEAD"])
            .output()
            .unwrap()
            .stdout,
    )
    .unwrap()
    .trim()
    .to_string();
    git(
        &f.root,
        &["update-ref", "refs/remotes/origin/main", &gated_sha],
    );
    let err_gate = ctx.reverify(now, true).unwrap_err();
    assert!(
        err_gate
            .to_string()
            .contains("shipping is gated by human gates"),
        "expected GateOp::Ship refusal, got: {err_gate:#}"
    );
    // Requires `ship_held = false` (e.g. `--no-ship` wait step) still checks `human_gates.dispatch`.
    std::fs::write(&f.root.join(".aida/config.toml"), &orig_cfg).unwrap();
    git(&f.root, &["add", ".aida/config.toml"]);
    git(&f.root, &["commit", "-qm", "restore config"]);
    let restored_sha = String::from_utf8(
        crate::test_git::git_command()
            .arg("-C")
            .arg(&f.root)
            .args(["rev-parse", "HEAD"])
            .output()
            .unwrap()
            .stdout,
    )
    .unwrap()
    .trim()
    .to_string();
    git(
        &f.root,
        &["update-ref", "refs/remotes/origin/main", &restored_sha],
    );
    ctx.reverify(now, true).unwrap();

    // Check 5: Tampered `requests/<id>.json` (`request_sha256` mismatch).
    let req_file = request_path(&f.root, &sub.request.id);
    let orig_req_bytes = std::fs::read(&req_file).unwrap();
    let mut tampered_req: DispatchRequest = serde_json::from_slice(&orig_req_bytes).unwrap();
    tampered_req.matched_binding = vec!["proc:1@linux-starttime:1".into()];
    write_private_atomic(
        &req_file,
        &serde_json::to_vec_pretty(&tampered_req).unwrap(),
    )
    .unwrap();
    let err_tamper = ctx.reverify(now, true).unwrap_err();
    assert!(
        err_tamper.to_string().contains("sha256 mismatch"),
        "expected request_sha256 mismatch refusal, got: {err_tamper:#}"
    );
    write_private_atomic(&req_file, &orig_req_bytes).unwrap();
    ctx.reverify(now, true).unwrap();

    // Check 6: `results/<id>.json` claim_token altered or result deleted.
    let res_file = result_path(&f.root, &sub.request.id);
    let orig_res_bytes = std::fs::read(&res_file).unwrap();
    let mut wrong_token_res: DispatchResult = serde_json::from_slice(&orig_res_bytes).unwrap();
    wrong_token_res.claim_token = Some("wrong-token".into());
    write_private_atomic(
        &res_file,
        &serde_json::to_vec_pretty(&wrong_token_res).unwrap(),
    )
    .unwrap();
    let err_claim = ctx.reverify(now, true).unwrap_err();
    assert!(
        err_claim
            .to_string()
            .contains("does not match worker claim"),
        "expected claim mismatch refusal, got: {err_claim:#}"
    );
    write_private_atomic(&res_file, &orig_res_bytes).unwrap();
    ctx.reverify(now, true).unwrap();
    std::fs::remove_file(&res_file).unwrap();
    let err_missing = ctx.reverify(now, true).unwrap_err();
    assert!(
        err_missing.to_string().contains("needs-recovery")
            || err_missing.to_string().contains("missing"),
        "expected missing result / needs-recovery refusal, got: {err_missing:#}"
    );
}

// trace:STORY-1917 | ai:agy
#[test]
fn story_1917_flow_runner_fast_path_re_review_loop_changes_requested_and_no_ship() {
    let mut f = FlowFixture::new(&["reviewer", "implementer"]);
    f.start_mandate(&[Scope::ShipHeld, Scope::Dispatch], false);
    let now = Utc::now();
    let _hooks = FlowHookGuard;

    let state_dir = f._tmp.path().join("flow-gh-state");
    std::fs::create_dir_all(&state_dir).unwrap();

    // Fake `gh` binary supporting `pr view <pr> --json ...` and `pr update-branch <pr>`.
    let fake_gh = f.write_executable_script(
        "fake-gh-flow.sh",
        &format!(
            "#!/bin/sh\nset -eu\n\
             state_dir='{}'\n\
             if [ \"${{1:-}}\" = \"pr\" ] && [ \"${{2:-}}\" = \"view\" ]; then\n\
               pr=\"$3\"\n\
               cat \"$state_dir/pr-$pr.json\"\n\
               exit 0\n\
             fi\n\
             if [ \"${{1:-}}\" = \"pr\" ] && [ \"${{2:-}}\" = \"update-branch\" ]; then\n\
               pr=\"$3\"\n\
               echo \"$pr\" >> \"$state_dir/updated-branches.log\"\n\
               if [ -f \"$state_dir/pr-$pr-after-update.json\" ]; then\n\
                 cp \"$state_dir/pr-$pr-after-update.json\" \"$state_dir/pr-$pr.json\"\n\
               fi\n\
               exit 0\n\
             fi\n\
             exit 1\n",
            state_dir.display()
        ),
    );
    f.ambient
        .set_key("AIDA_TEST_GH_BINARY", fake_gh.to_str().unwrap());

    // Fake `aida` binary for `queue work PR-<pr> --role reviewer --no-human` that
    // reads the desired verdict from `$state_dir/review-verdict-<pr>.txt` and writes
    // `.aida/review-verdicts/PR-<pr>.json` at the current head from `pr-<pr>.json`.
    let review_calls_log = state_dir.join("review-calls.log");
    let fake_aida = f.write_executable_script(
        "fake-aida-flow.sh",
        &format!(
            "#!/bin/sh\nset -eu\n\
             echo \"$*\" >> '{}'\n\
             exit 0\n",
            review_calls_log.display()
        ),
    );
    TEST_AIDA_BIN.with(|c| *c.borrow_mut() = Some(fake_aida));

    let shipped_prs = std::sync::Arc::new(std::sync::Mutex::new(Vec::<u64>::new()));
    let shipped_clone = shipped_prs.clone();
    TEST_FLOW_SHIP_HOOK.with(|c| {
        *c.borrow_mut() = Some(Box::new(move |pr, ctx| {
            ctx.reverify_now(true)?;
            shipped_clone.lock().unwrap().push(pr);
            Ok(())
        }));
    });
    TEST_FLOW_WAIT_CI_HOOK.with(|c| {
        *c.borrow_mut() = Some(Box::new(|_root, _pr, ctx, req_ship| {
            ctx.reverify_now(req_ship)?;
            Ok(crate::gate::dispatch_types::CiState::Success)
        }));
    });

    // 1. Fast path: PR #401 already has a current-head `APPROVED` verdict -> skips review, ships immediately.
    std::fs::write(
        state_dir.join("pr-401.json"),
        r#"{"headRefOid":"aaaa1111","headRefName":"claude/pr-401","baseRefName":"main","state":"OPEN","mergeStateStatus":"CLEAN","title":"PR 401 (TASK-100)"}"#,
    )
    .unwrap();
    write_approved_verdict(&f.root, 401, "aaaa1111", "APPROVED");

    let sub_401 = submit_request(
        &f.root,
        &f.mandate_dir,
        &f.principal,
        &DispatchRequestVerb::Flow {
            pr: 401,
            no_ship: false,
            vendor: Some(DispatchVendor::Claude),
        },
        now,
    )
    .unwrap();
    let res_401 =
        execute_one_request(&f.root, &f.mandate_dir, &sub_401.request.id, true, now).unwrap();
    assert_eq!(res_401.status, DispatchStatus::Done, "{res_401:?}");
    assert_eq!(res_401.summary, "shipped PR #401");
    let log_401 = std::fs::read_to_string(dispatch_root(&f.root).join(&res_401.log_path)).unwrap();
    assert!(
        log_401.contains("fast-path"),
        "expected approved-at-head fast-path log entry, got: {log_401}"
    );
    assert_eq!(*shipped_prs.lock().unwrap(), vec![401]);
    assert!(
        !review_calls_log.exists(),
        "approved-at-head fast path must not invoke reviewer"
    );

    // 2. Full loop: PR #402 starts `BEHIND` at `bbbb1111` (with stale verdict),
    //    `gh pr update-branch 402` advances it to `bbbb2222`, CI wait runs,
    //    reviewer runs and writes `APPROVED` at `bbbb2222`, then `pr ship` ships 402.
    std::fs::write(
        state_dir.join("pr-402.json"),
        r#"{"headRefOid":"bbbb1111","headRefName":"claude/pr-402","baseRefName":"main","state":"OPEN","mergeStateStatus":"BEHIND","title":"PR 402 (TASK-100)"}"#,
    )
    .unwrap();
    std::fs::write(
        state_dir.join("pr-402-after-update.json"),
        r#"{"headRefOid":"bbbb2222","headRefName":"claude/pr-402","baseRefName":"main","state":"OPEN","mergeStateStatus":"CLEAN","title":"PR 402 (TASK-100)"}"#,
    )
    .unwrap();
    let verdicts_dir = f.root.join(".aida").join("review-verdicts");
    let grant_id = std::env::var(crate::gate::seat_authority::GRANT_ENV).unwrap();
    write_approved_verdict(&f.root, 402, "bbbb2222", "APPROVED");
    let prepared = state_dir.join("authorized-402.json");
    std::fs::rename(verdicts_dir.join("PR-402.json"), &prepared).unwrap();
    let fake_aida_402 = f.write_executable_script(
        "fake-aida-flow-402.sh",
        &format!(
            "#!/bin/sh\necho review >> '{}'\ncp '{}' '{}/PR-402.json'\n",
            review_calls_log.display(),
            prepared.display(),
            verdicts_dir.display()
        ),
    );
    TEST_AIDA_BIN.with(|c| *c.borrow_mut() = Some(fake_aida_402));

    let sub_402 = submit_request(
        &f.root,
        &f.mandate_dir,
        &f.principal,
        &DispatchRequestVerb::Flow {
            pr: 402,
            no_ship: false,
            vendor: Some(DispatchVendor::Claude),
        },
        now,
    )
    .unwrap();
    let res_402 =
        execute_one_request(&f.root, &f.mandate_dir, &sub_402.request.id, true, now).unwrap();
    assert_eq!(res_402.status, DispatchStatus::Done, "{res_402:?}");
    assert_eq!(*shipped_prs.lock().unwrap(), vec![401, 402]);
    let updated_branches =
        std::fs::read_to_string(state_dir.join("updated-branches.log")).unwrap_or_default();
    assert!(
        updated_branches.lines().any(|l| l.trim() == "402"),
        "BEHIND PR #402 must run `gh pr update-branch 402`"
    );

    // 3. `CHANGES_REQUESTED` stops immediately with `DispatchStatus::Failed` and
    //    leaves `.aida/merge-holds/PR-403` intact without calling ship.
    std::fs::write(
        state_dir.join("pr-403.json"),
        r#"{"headRefOid":"cccc1111","headRefName":"claude/pr-403","baseRefName":"main","state":"OPEN","mergeStateStatus":"CLEAN","title":"PR 403 (TASK-100)"}"#,
    )
    .unwrap();
    let hold_403 = crate::gate::merge_hold_core::typed_hold(
        403,
        crate::gate::merge_hold_core::HoldReasonKind::Rework,
        "findings",
        None,
    );
    crate::gate::merge_hold_core::place_hold(&f.root, &hold_403).unwrap();
    let fake_aida_403 = f.write_executable_script(
        "fake-aida-flow-403.sh",
        &format!(
            "#!/bin/sh\nset -eu\n\
             cat > '{}/PR-403.json' <<'EOF'\n\
             {{\"schema_version\":1,\"pr\":403,\"verdict\":\"CHANGES_REQUESTED\",\"head_sha\":\"cccc1111\",\"timestamp\":\"2026-10-25T00:00:00Z\",\"reviewer_session\":\"s1\",\"reviewer_vendor\":\"claude\",\"reviewer_model\":\"claude-opus-4-7\",\"author_vendor\":\"claude\",\"author_model\":\"claude-opus-4-7\",\"findings_count\":1,\"summary\":\"blocker\",\"spec_ids\":[\"TASK-100\"],\"grant_id\":\"{}\"}}\n\
             EOF\n\
             exit 0\n",
            verdicts_dir.display(),
            grant_id
        ),
    );
    TEST_AIDA_BIN.with(|c| *c.borrow_mut() = Some(fake_aida_403));

    let sub_403 = submit_request(
        &f.root,
        &f.mandate_dir,
        &f.principal,
        &DispatchRequestVerb::Flow {
            pr: 403,
            no_ship: false,
            vendor: Some(DispatchVendor::Claude),
        },
        now,
    )
    .unwrap();
    let res_403 =
        execute_one_request(&f.root, &f.mandate_dir, &sub_403.request.id, true, now).unwrap();
    assert_eq!(res_403.status, DispatchStatus::Failed, "{res_403:?}");
    assert!(
        res_403.summary.contains("CHANGES_REQUESTED"),
        "expected CHANGES_REQUESTED failure summary, got: {}",
        res_403.summary
    );
    assert!(
        crate::gate::merge_hold_core::read_hold(&f.root, 403).is_some(),
        "merge hold on PR #403 must remain intact after CHANGES_REQUESTED"
    );
    assert_eq!(*shipped_prs.lock().unwrap(), vec![401, 402]);

    // 4. `--no-ship` requires current-head `APPROVED` and green CI, then finishes
    //    `Done` without calling ship!
    std::fs::write(
        state_dir.join("pr-404.json"),
        r#"{"headRefOid":"dddd1111","headRefName":"claude/pr-404","baseRefName":"main","state":"OPEN","mergeStateStatus":"CLEAN","title":"PR 404 (TASK-100)"}"#,
    )
    .unwrap();
    write_approved_verdict(&f.root, 404, "dddd1111", "APPROVED");
    let sub_404 = submit_request(
        &f.root,
        &f.mandate_dir,
        &f.principal,
        &DispatchRequestVerb::Flow {
            pr: 404,
            no_ship: true,
            vendor: None,
        },
        now,
    )
    .unwrap();
    let res_404 =
        execute_one_request(&f.root, &f.mandate_dir, &sub_404.request.id, true, now).unwrap();
    assert_eq!(res_404.status, DispatchStatus::Done, "{res_404:?}");
    assert!(
        res_404.summary.contains("--no-ship"),
        "expected --no-ship summary, got: {}",
        res_404.summary
    );
    assert_eq!(
        *shipped_prs.lock().unwrap(),
        vec![401, 402],
        "--no-ship must never call ship"
    );
}

/// R6: `--no-ship` reports "reviewed and green" only after the exact head's
/// CI succeeded. An approved head with no CI, or CI still pending, fails the
/// flow; the forge wait is faked but the green check is the real one.
// trace:STORY-1917 | ai:claude
#[test]
fn story_1917_flow_no_ship_refuses_green_without_passing_ci() {
    use crate::gate::dispatch_types::CiState;
    let mut f = FlowFixture::new(&["reviewer", "implementer"]);
    f.start_mandate(&[Scope::ShipHeld, Scope::Dispatch], false);
    let now = Utc::now();
    let _hooks = FlowHookGuard;

    let state_dir = f._tmp.path().join("flow-gh-state");
    std::fs::create_dir_all(&state_dir).unwrap();
    let fake_gh = f.write_executable_script(
        "fake-gh-no-ci.sh",
        &format!(
            "#!/bin/sh\nset -eu\n\
             if [ \"${{1:-}}\" = \"pr\" ] && [ \"${{2:-}}\" = \"view\" ]; then\n\
               cat '{}'/pr-\"$3\".json\n\
               exit 0\n\
             fi\n\
             exit 1\n",
            state_dir.display()
        ),
    );
    f.ambient
        .set_key("AIDA_TEST_GH_BINARY", fake_gh.to_str().unwrap());
    let shipped = std::sync::Arc::new(std::sync::Mutex::new(Vec::<u64>::new()));
    let shipped_clone = shipped.clone();
    TEST_FLOW_SHIP_HOOK.with(|c| {
        *c.borrow_mut() = Some(Box::new(move |pr, _ctx| {
            shipped_clone.lock().unwrap().push(pr);
            Ok(())
        }));
    });

    for (pr, state, expected) in [
        (411, CiState::None, "has no CI checks"),
        (412, CiState::Pending, "did not pass"),
    ] {
        std::fs::write(
            state_dir.join(format!("pr-{pr}.json")),
            format!(
                r#"{{"headRefOid":"eeee{pr}","headRefName":"claude/pr-{pr}","baseRefName":"main","state":"OPEN","mergeStateStatus":"CLEAN","title":"PR {pr} (TASK-100)"}}"#
            ),
        )
        .unwrap();
        write_approved_verdict(&f.root, pr, &format!("eeee{pr}"), "APPROVED");
        TEST_FLOW_WAIT_CI_HOOK.with(|c| {
            *c.borrow_mut() = Some(Box::new(move |_root, _pr, _ctx, _ship| Ok(state)));
        });
        let sub = submit_request(
            &f.root,
            &f.mandate_dir,
            &f.principal,
            &DispatchRequestVerb::Flow {
                pr,
                no_ship: true,
                vendor: None,
            },
            now,
        )
        .unwrap();
        let res = execute_one_request(&f.root, &f.mandate_dir, &sub.request.id, true, now).unwrap();
        assert_eq!(res.status, DispatchStatus::Failed, "{res:?}");
        assert!(
            res.summary.contains("CI did not pass") && res.summary.contains(expected),
            "{}",
            res.summary
        );
        assert!(!res.summary.contains("with green CI"), "{}", res.summary);
    }
    assert!(shipped.lock().unwrap().is_empty(), "--no-ship never ships");
}

// trace:STORY-1917 | ai:agy
#[test]
fn story_1917_train_runner_lock_clean_store_ship_first_update_branch_and_train_fallback() {
    let mut f = FlowFixture::new(&["reviewer", "implementer"]);
    f.start_mandate(&[Scope::ShipHeld, Scope::Dispatch], false);
    let now = Utc::now();
    let _hooks = FlowHookGuard;

    // 1. `.aida/dispatch/train.lock` refuses symlinks and enforces 0600 regular file.
    let disp_dir = dispatch_root(&f.root);
    std::fs::create_dir_all(&disp_dir).unwrap();
    let train_lock_path = disp_dir.join("train.lock");
    let symlink_target = f._tmp.path().join("outside-train-lock");
    std::fs::write(&symlink_target, "outside").unwrap();
    std::os::unix::fs::symlink(&symlink_target, &train_lock_path).unwrap();
    let sym_err = match acquire_train_dispatch_lock(&f.root) {
        Ok(_) => panic!("expected symlink train.lock refusal"),
        Err(e) => e,
    };
    assert!(
        format!("{sym_err:#}").contains("symlink")
            || format!("{sym_err:#}").contains("cannot open"),
        "expected symlink refusal on train.lock, got: {sym_err:#}"
    );
    std::fs::remove_file(&train_lock_path).unwrap();

    // 2. Dirty `.aida-store` refuses `train` before shipping any PR.
    let dirty_file = f.store.join("uncommitted.txt");
    std::fs::write(&dirty_file, "dirty").unwrap();
    assert!(ensure_clean_aida_store(&f.root).is_err());

    let sub_dirty = submit_request(
        &f.root,
        &f.mandate_dir,
        &f.principal,
        &DispatchRequestVerb::Train { prs: vec![501] },
        now,
    )
    .unwrap();
    let res_dirty =
        execute_one_request(&f.root, &f.mandate_dir, &sub_dirty.request.id, true, now).unwrap();
    assert_eq!(res_dirty.status, DispatchStatus::Refused);
    assert!(
        res_dirty
            .refusal_reason
            .as_deref()
            .unwrap_or("")
            .contains("dirty .aida-store"),
        "expected dirty .aida-store refusal, got: {res_dirty:?}"
    );
    std::fs::remove_file(&dirty_file).unwrap();
    ensure_clean_aida_store(&f.root).unwrap();

    // 3. Multi-PR train sequence:
    //    - PR #502 ships on first `pr ship` try;
    //    - PR #503 fails first `pr ship` with "behind base", runs `gh pr update-branch 503`, and ships on retry;
    //    - PR #504 fails both `pr ship` tries with "behind base" and lands via `pr train` fallback;
    //    - PR #505 fails with a hard CI/merge failure, stopping the train before PR #506 is attempted.
    let state_dir = f._tmp.path().join("train-gh-state");
    std::fs::create_dir_all(&state_dir).unwrap();
    for pr in [502u64, 503, 504, 505, 506] {
        let merge_state = if pr <= 504 { "BEHIND" } else { "UNSTABLE" };
        std::fs::write(
            state_dir.join(format!("pr-{pr}.json")),
            format!(
                r#"{{"headRefOid":"eeee{pr}","headRefName":"claude/pr-{pr}","baseRefName":"main","state":"OPEN","mergeStateStatus":"{merge_state}","title":"PR {pr} (TASK-100)"}}"#
            ),
        )
        .unwrap();
    }
    let fake_gh = f.write_executable_script(
        "fake-gh-train.sh",
        &format!(
            "#!/bin/sh\nset -eu\n\
             state_dir='{}'\n\
             if [ \"${{1:-}}\" = \"pr\" ] && [ \"${{2:-}}\" = \"view\" ]; then\n\
               cat \"$state_dir/pr-$3.json\"\n\
               exit 0\n\
             fi\n\
             if [ \"${{1:-}}\" = \"pr\" ] && [ \"${{2:-}}\" = \"update-branch\" ]; then\n\
               echo \"$3\" >> \"$state_dir/updated.log\"\n\
               exit 0\n\
             fi\n\
             exit 1\n",
            state_dir.display()
        ),
    );
    f.ambient
        .set_key("AIDA_TEST_GH_BINARY", fake_gh.to_str().unwrap());

    let events = std::sync::Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
    let events_ship = events.clone();
    let ship_attempts = std::sync::Arc::new(std::sync::Mutex::new(std::collections::BTreeMap::<
        u64,
        usize,
    >::new()));
    let ship_attempts_cl = ship_attempts.clone();
    TEST_FLOW_SHIP_HOOK.with(|c| {
        *c.borrow_mut() = Some(Box::new(move |pr, ctx| {
            ctx.reverify_now(true)?;
            let count = {
                let mut map = ship_attempts_cl.lock().unwrap();
                let e = map.entry(pr).or_insert(0);
                *e += 1;
                *e
            };
            events_ship
                .lock()
                .unwrap()
                .push(format!("ship:{pr}:try{count}"));
            match (pr, count) {
                (502, 1) => Ok(()),
                (503, 1) => anyhow::bail!("PR #503 branch is behind base"),
                (503, 2) => Ok(()),
                (504, _) => anyhow::bail!("PR #504 branch is behind base"),
                (505, _) => anyhow::bail!("PR #505 required CI check failed"),
                _ => anyhow::bail!("unexpected ship call for PR #{pr} try {count}"),
            }
        }));
    });
    let events_train = events.clone();
    TEST_FLOW_TRAIN_HOOK.with(|c| {
        *c.borrow_mut() = Some(Box::new(move |prs, ctx| {
            ctx.reverify_now(true)?;
            for &pr in prs {
                events_train.lock().unwrap().push(format!("train:{pr}"));
            }
            Ok(())
        }));
    });

    // First run [502, 503, 504] to completion (`Done`).
    let sub_ok = submit_request(
        &f.root,
        &f.mandate_dir,
        &f.principal,
        &DispatchRequestVerb::Train {
            prs: vec![502, 503, 504],
        },
        now,
    )
    .unwrap();
    let res_ok =
        execute_one_request(&f.root, &f.mandate_dir, &sub_ok.request.id, true, now).unwrap();
    assert_eq!(res_ok.status, DispatchStatus::Done, "{res_ok:?}");
    assert_eq!(
        *events.lock().unwrap(),
        vec![
            "ship:502:try1",
            "ship:503:try1",
            "ship:503:try2",
            "ship:504:try1",
            "ship:504:try2",
            "train:504",
        ]
    );

    // Next run [505, 506]: 505 fails with non-behind CI failure -> stops immediately without touching 506.
    events.lock().unwrap().clear();
    let sub_fail = submit_request(
        &f.root,
        &f.mandate_dir,
        &f.principal,
        &DispatchRequestVerb::Train {
            prs: vec![505, 506],
        },
        now,
    )
    .unwrap();
    let res_fail =
        execute_one_request(&f.root, &f.mandate_dir, &sub_fail.request.id, true, now).unwrap();
    assert_eq!(res_fail.status, DispatchStatus::Failed, "{res_fail:?}");
    assert_eq!(
        *events.lock().unwrap(),
        vec!["ship:505:try1"],
        "train must stop on first failing PR (#505) without attempting #506"
    );

    // Journal contention in the single-PR train fallback must leave a runnable
    // pending request, not a terminal ship failure. Its next claim rechecks
    // authority and succeeds once the other train has exited.
    // trace:STORY-2401 | ai:codex
    TEST_FLOW_TRAIN_HOOK.with(|c| {
        *c.borrow_mut() = Some(Box::new(|_, _| {
            Err(anyhow::Error::new(crate::pr_train::TrainJournalBusy).context("single-PR fallback"))
        }));
    });
    let sub_busy = submit_request(
        &f.root,
        &f.mandate_dir,
        &f.principal,
        &DispatchRequestVerb::Train { prs: vec![504] },
        now,
    )
    .unwrap();
    let deferred =
        execute_one_request(&f.root, &f.mandate_dir, &sub_busy.request.id, true, now).unwrap();
    assert_eq!(deferred.status, DispatchStatus::Pending, "{deferred:?}");
    assert!(deferred.is_unclaimed());
    assert!(deferred.finished_at().is_none());
    assert!(deferred.summary().contains("train busy"));
    assert!(
        deferred.notified_at.is_none(),
        "deferral is not a terminal notification"
    );
    TEST_FLOW_TRAIN_HOOK.with(|c| {
        *c.borrow_mut() = Some(Box::new(|_, ctx| ctx.reverify_now(true)));
    });
    let retried =
        execute_one_request(&f.root, &f.mandate_dir, &sub_busy.request.id, true, now).unwrap();
    assert_eq!(retried.status, DispatchStatus::Done, "{retried:?}");
}

// trace:STORY-1917 trace:TASK-2344 | ai:agy
#[test]
fn task_2344_q2_mid_execution_authority_revocation_aborts_before_merge_and_rearms_hold() {
    let mut f = FlowFixture::new(&["reviewer", "implementer"]);
    let mandate_a = f.start_mandate(&[Scope::ShipHeld, Scope::Dispatch], false);
    let now = Utc::now();
    let _hooks = FlowHookGuard;

    let state_dir = f._tmp.path().join("revoke-gh-state");
    std::fs::create_dir_all(&state_dir).unwrap();
    std::fs::write(
        state_dir.join("pr-601.json"),
        r#"{"headRefOid":"ffff6010","headRefName":"claude/pr-601","baseRefName":"main","state":"OPEN","mergeStateStatus":"CLEAN","title":"PR 601 (TASK-100)"}"#,
    )
    .unwrap();
    let fake_gh = f.write_executable_script(
        "fake-gh-revoke.sh",
        &format!(
            "#!/bin/sh\nset -eu\n\
             if [ \"${{1:-}}\" = \"pr\" ] && [ \"${{2:-}}\" = \"view\" ]; then\n\
               cat '{}/pr-601.json'\n\
               exit 0\n\
             fi\n\
             exit 1\n",
            state_dir.display()
        ),
    );
    f.ambient
        .set_key("AIDA_TEST_GH_BINARY", fake_gh.to_str().unwrap());
    write_approved_verdict(&f.root, 601, "ffff6010", "APPROVED");

    // 1. In-flight mandate stop + replacement mandate B during `flow` before merge:
    //    `TEST_FLOW_SHIP_HOOK` simulates the mid-wait authority revocation (stopping
    //    mandate A and starting mandate B right before the pre-merge `ctx.reverify_now(true)`
    //    checkpoint) and verifies `flow` aborts as `Refused` without merging!
    let merged = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let merged_cl = merged.clone();
    let mandate_dir_cl = f.mandate_dir.clone();
    let principal_cl = f.principal.clone();
    TEST_FLOW_SHIP_HOOK.with(|c| {
        *c.borrow_mut() = Some(Box::new(move |_pr, ctx| {
            // Simulate mandate A stopped + replacement mandate B started during CI wait,
            // right before the pre-merge `ctx.reverify_now(true)` check.
            let stop_now = Utc::now();
            mandate::stop(&mandate_dir_cl, &|| Ok(()), &principal_cl, stop_now).unwrap();
            let set: BTreeSet<Scope> = [Scope::ShipHeld, Scope::Dispatch].into_iter().collect();
            mandate::start_with_scopes(
                &mandate_dir_cl,
                &|| Ok(()),
                &principal_cl,
                Duration::hours(2),
                Some("replacement B".into()),
                false,
                false,
                set,
                stop_now,
            )
            .unwrap();

            // Pre-merge checkpoint must fail closed naming mandate A!
            ctx.reverify_now(true)?;
            merged_cl.store(true, std::sync::atomic::Ordering::SeqCst);
            Ok(())
        }));
    });

    let sub_601 = submit_request(
        &f.root,
        &f.mandate_dir,
        &f.principal,
        &DispatchRequestVerb::Flow {
            pr: 601,
            no_ship: false,
            vendor: None,
        },
        now,
    )
    .unwrap();
    let res_601 =
        execute_one_request(&f.root, &f.mandate_dir, &sub_601.request.id, true, now).unwrap();
    assert_eq!(res_601.status, DispatchStatus::Refused, "{res_601:?}");
    assert!(
        !merged.load(std::sync::atomic::Ordering::SeqCst),
        "merge must never execute after mandate A is stopped mid-wait"
    );
    assert!(
        res_601
            .refusal_reason
            .as_deref()
            .unwrap_or("")
            .contains(&mandate_a.id),
        "refusal must name original mandate A, got: {res_601:?}"
    );

    // 2. Also prove `ForgeRails::land` re-arms released holds and retires the train PR
    //    without merging when dispatch authority is revoked during `hold_gate_green_after_release`!
    struct RevokingTrainForge<'a> {
        ctx: &'a DispatchExecutionContext,
        mandate_dir: PathBuf,
        principal: String,
        released: bool,
        rearmed: bool,
        retired: bool,
        merged: bool,
    }
    impl crate::pr_train::TrainForge for RevokingTrainForge<'_> {
        fn fetch_main(&mut self) -> anyhow::Result<String> {
            self.ctx.reverify_now(true)?;
            Ok("base1111".into())
        }
        fn lease(&mut self, _train_pr: u64) -> std::result::Result<Box<dyn std::any::Any>, String> {
            Ok(Box::new(()))
        }
        fn build(
            &mut self,
            base: &str,
            members: &[crate::pr_train::Member],
        ) -> anyhow::Result<crate::pr_train::Built> {
            self.ctx.reverify_now(true)?;
            Ok(crate::pr_train::Built {
                base: base.to_string(),
                tip: "tip2222".into(),
                cars: members
                    .iter()
                    .cloned()
                    .map(|m| crate::pr_train::Car {
                        member: m,
                        commit: "tip2222".into(),
                        patch_id: "patch1111".into(),
                        row_merged: Vec::new(),
                    })
                    .collect(),
                dropped: vec![],
                regen: None,
                regen_refused: None,
            })
        }
        fn gate(&mut self, pr: u64) -> std::result::Result<crate::pr_train::Member, String> {
            self.ctx.reverify_now(true).map_err(|e| format!("{e:#}"))?;
            Ok(crate::pr_train::Member {
                coverage_baseline: None,
                gate_audit: None,
                cover: None,
                pr,
                head: "head602".into(),
                subject: format!("feat: pr {pr} (TASK-100)"),
                body: String::new(),
                release: Some(crate::gate::mandate_ship::MandateCover {
                    gate_match: None,
                    issued_supervised: false,
                    supervised_by_mode: false,
                    checked_hold: None,
                    checked_head: None,
                    id: self.ctx.mandate_id().to_string(),
                    principal: self.principal.clone(),
                }),
            })
        }
        fn open(
            &mut self,
            _train: &crate::pr_train::Built,
            branch: &str,
        ) -> anyhow::Result<crate::forge::ChangeRef> {
            self.ctx.reverify_now(true)?;
            Ok(crate::forge::ChangeRef {
                id: 9602,
                url: "https://example.invalid/pull/9602".into(),
                branch: branch.to_string(),
                base: "main".into(),
                title: None,
            })
        }
        fn wait_ci(
            &mut self,
            _change: &crate::forge::ChangeRef,
            _train: &crate::pr_train::Built,
        ) -> anyhow::Result<crate::pr_train::CiVerdict> {
            self.ctx.reverify_now(true)?;
            Ok(crate::pr_train::CiVerdict::Green)
        }
        fn release_hold(
            &mut self,
            member: &crate::pr_train::Member,
        ) -> std::result::Result<crate::gate::merge_hold_core::MergeHoldRecord, String> {
            self.ctx.reverify_now(true).map_err(|e| format!("{e:#}"))?;
            self.released = true;
            Ok(crate::gate::merge_hold_core::MergeHoldRecord {
                schema_version: 1,
                pr: member.pr,
                reason_kind: crate::gate::merge_hold_core::HoldReasonKind::Supervision,
                detail: "held for test".into(),
                recused_principals: vec![],
                routed_to: vec![],
                routing_state: crate::gate::merge_hold_core::HoldRoutingState::Pending,
                target_head_sha: Some(member.head.clone()),
                label_state: None,
                legacy: false,
                verdict_ref: None,
                release_condition: None,
                spec: Some("TASK-100".into()),
                spec_key: None,
                placed_by: Some("reviewer".into()),
                absorbed: vec![],
            })
        }
        fn rearm_hold(&mut self, record: &crate::gate::merge_hold_core::MergeHoldRecord) -> String {
            self.rearmed = true;
            format!(" re-armed PR #{}", record.pr)
        }
        fn hold_gate_green_after_release(
            &mut self,
            _change: &crate::forge::ChangeRef,
            _covers: &[String],
        ) -> anyhow::Result<bool> {
            // Stop the mandate during the post-release hold-gate wait!
            mandate::stop(&self.mandate_dir, &|| Ok(()), &self.principal, Utc::now()).unwrap();
            self.ctx.reverify_now(true)?;
            Ok(true)
        }
        fn retire(&mut self, _change: &crate::forge::ChangeRef, _why: &str) {
            self.retired = true;
        }
        // Retirement needs a confirmed negative; this fake knows whether it
        // merged. trace:STORY-2401 | ai:claude
        fn confirm_not_landed(
            &mut self,
            _change: &crate::forge::ChangeRef,
            _train: &crate::pr_train::Built,
        ) -> crate::forge_observed::Confirmed {
            if self.merged {
                crate::forge_observed::Confirmed::Positive
            } else {
                crate::forge_observed::Confirmed::Negative
            }
        }
        fn merge(&mut self, _change: &crate::forge::ChangeRef, _tip: &str) -> anyhow::Result<()> {
            self.ctx.reverify_now(true)?;
            self.merged = true;
            Ok(())
        }
        fn landed(
            &mut self,
            _base: &str,
            _main: &str,
            cars: &[crate::pr_train::Car],
        ) -> Vec<Option<String>> {
            cars.iter().map(|c| Some(c.commit.clone())).collect()
        }
        fn parent(&mut self, _commit: &str) -> Option<String> {
            Some("base1111".into())
        }
        fn member_landed(
            &mut self,
            _change: &crate::forge::ChangeRef,
            _train: &crate::pr_train::Built,
            _car: &crate::pr_train::Car,
            _sha: Option<&str>,
        ) {
        }
        fn comment(&mut self, _pr: u64, _note: &str) {}
    }

    let now_train = Utc::now();
    let sub_train = submit_request(
        &f.root,
        &f.mandate_dir,
        &f.principal,
        &DispatchRequestVerb::Train { prs: vec![602] },
        now_train,
    )
    .unwrap();
    let claim_token_train = Uuid::new_v4().to_string();
    let my_pid = std::process::id();
    let my_start = crate::process_probe::process_start_identity(my_pid);
    {
        let _lock = acquire_dispatch_lock(&f.root).unwrap();
        let (_, mut res) = load_pair(&f.root, &sub_train.request.id).unwrap();
        res.status = DispatchStatus::Running;
        res.started_at = Some(now_train);
        res.worker_pid = Some(my_pid);
        res.worker_start = my_start;
        res.claim_token = Some(claim_token_train.clone());
        write_private_atomic(
            &result_path(&f.root, &sub_train.request.id),
            &serde_json::to_vec_pretty(&res).unwrap(),
        )
        .unwrap();
    }
    let ctx_train = DispatchExecutionContext::establish(
        &f.root,
        &f.mandate_dir,
        &sub_train.request.id,
        &claim_token_train,
        now_train,
    )
    .unwrap();
    let mut forge = RevokingTrainForge {
        ctx: &ctx_train,
        mandate_dir: f.mandate_dir.clone(),
        principal: f.principal.clone(),
        released: false,
        rearmed: false,
        retired: false,
        merged: false,
    };
    let mut rails = crate::pr_train::ForgeRails::new(&mut forge, "test".into());
    let member_602 = rails.ports.gate(602).unwrap();
    let built = crate::pr_train::Rails::build(&mut rails, "base1111", &[member_602]).unwrap();
    let verdicts = crate::pr_train::Rails::test(&mut rails, std::slice::from_ref(&built)).unwrap();
    assert_eq!(verdicts, vec![crate::pr_train::CiVerdict::Green]);
    let land_err = crate::pr_train::Rails::land(&mut rails, &built).unwrap_err();
    assert!(
        format!("{land_err:#}").contains("dispatch request"),
        "expected dispatch request revocation error from ForgeRails::land, got: {land_err:#}"
    );
    assert!(
        forge.released,
        "hold release should have occurred before wait"
    );
    assert!(
        forge.rearmed,
        "released hold MUST be re-armed when authority is revoked during hold_gate_green_after_release"
    );
    assert!(
        forge.retired,
        "train PR MUST be retired when authority is revoked during hold_gate_green_after_release"
    );
    assert!(
        !forge.merged,
        "train PR MUST NOT merge after authority revocation"
    );
}

// trace:STORY-1917 trace:TASK-2343 trace:TASK-2344 | ai:agy
#[test]
fn r5_mixed_and_serve_only_schedule_predicate_and_tick_integration() {
    let f = FlowFixture::new(&["reviewer", "implementer"]);
    f.start_mandate(&[Scope::ShipHeld, Scope::Dispatch], false);
    let now = Utc::now();
    let _hooks = FlowHookGuard;

    let agent_log = f._tmp.path().join("r5-agent.log");
    let fake_agent = f.write_executable_script(
        "fake-r5-agent.sh",
        &format!(
            "#!/bin/sh\necho \"$*\" >> '{}'\necho 'claude logs 77778888'\nexit 0\n",
            agent_log.display()
        ),
    );
    TEST_AGENT_BIN.with(|c| *c.borrow_mut() = Some(fake_agent));

    let pred_expr =
        crate::schedule_predicate::parse("mandate.dispatch_active == true && dispatch.pending > 0")
            .unwrap();
    let eval_live_predicate = |root: &Path, mandate_dir: &Path| -> bool {
        let (valid, _) = mandate::load_valid(mandate_dir, &f.principal, now);
        let m_active = valid
            .into_iter()
            .any(|m| m.revoked_at.is_none() && now < m.expires_at && m.covers(Scope::Dispatch));
        let snap = crate::schedule_predicate::Snapshot {
            mandate_dispatch_active: m_active,
            dispatch_pending: pending_request_count(root),
            ..Default::default()
        };
        crate::schedule_predicate::eval(&pred_expr, &snap).unwrap()
    };

    // 1. Empty queue -> predicate is false.
    assert_eq!(pending_request_count(&f.root), 0);
    assert!(!eval_live_predicate(&f.root, &f.mandate_dir));

    // 2. Serve-only queue (`review` + `flow` + `train`):
    //    - `pending_request_count` == 3 and predicate evaluates `true`;
    //    - `run_dispatch_tick_sync` is a cheap no-op (`spawned == 0`, `waiting_for_serve == 3`),
    //      leaving all 3 `Pending` and never launching a model/reviewer subprocess.
    submit_request(
        &f.root,
        &f.mandate_dir,
        &f.principal,
        &DispatchRequestVerb::Review {
            pr: 710,
            vendor: None,
        },
        now,
    )
    .unwrap();
    submit_request(
        &f.root,
        &f.mandate_dir,
        &f.principal,
        &DispatchRequestVerb::Flow {
            pr: 711,
            no_ship: false,
            vendor: None,
        },
        now,
    )
    .unwrap();
    submit_request(
        &f.root,
        &f.mandate_dir,
        &f.principal,
        &DispatchRequestVerb::Train { prs: vec![712] },
        now,
    )
    .unwrap();

    assert_eq!(pending_request_count(&f.root), 3);
    assert!(eval_live_predicate(&f.root, &f.mandate_dir));

    let tick_serve_only = run_dispatch_tick_sync(&f.root, &f.mandate_dir, now).unwrap();
    assert_eq!(tick_serve_only.spawned, 0);
    assert_eq!(tick_serve_only.waiting_for_serve, 3);
    assert!(
        !agent_log.exists(),
        "scheduled dispatch tick must never spawn a model/reviewer on serve-only requests"
    );
    assert_eq!(pending_request_count(&f.root), 3);

    // 3. Mixed queue (add `Impl` alongside the 3 serve-only requests):
    //    - `pending_request_count` == 4;
    //    - `run_dispatch_tick_sync` claims and runs ONLY `Impl` (`spawned == 1`, `waiting_for_serve == 3`);
    //    - afterward `pending_request_count` == 3 (`review`, `flow`, `train` still waiting for serve)
    //      and a second `run_dispatch_tick_sync` is a cheap no-op (`spawned == 0`).
    let brief_path = f._tmp.path().join("r5-impl.md");
    std::fs::write(&brief_path, "Implement R5 mixed queue test.\n").unwrap();
    let sub_impl = submit_request(
        &f.root,
        &f.mandate_dir,
        &f.principal,
        &DispatchRequestVerb::Impl {
            name: "r5-impl-lane".into(),
            branch: "claude/r5-impl".into(),
            spec: "TASK-100".into(),
            brief: brief_path,
            vendor: Some(DispatchVendor::Claude),
        },
        now,
    )
    .unwrap();
    assert_eq!(pending_request_count(&f.root), 4);
    assert!(eval_live_predicate(&f.root, &f.mandate_dir));

    let tick_mixed = run_dispatch_tick_sync(&f.root, &f.mandate_dir, now).unwrap();
    assert_eq!(tick_mixed.spawned, 1);
    assert_eq!(tick_mixed.waiting_for_serve, 3);
    assert_eq!(
        load_pair(&f.root, &sub_impl.request.id).unwrap().1.status,
        DispatchStatus::Done
    );
    assert_eq!(pending_request_count(&f.root), 3);

    let tick_mixed_again = run_dispatch_tick_sync(&f.root, &f.mandate_dir, now).unwrap();
    assert_eq!(tick_mixed_again.spawned, 0);
    assert_eq!(tick_mixed_again.waiting_for_serve, 3);

    // 4. Pending counting grants NO execution authority: corrupting a request on disk
    //    causes `run_dispatch_tick_sync` / `claim_and_dispatch_pass` to fail closed on
    //    the recovery fence even though `pending_request_count` > 0.
    let corrupt_id = Uuid::new_v4().to_string();
    std::fs::write(request_path(&f.root, &corrupt_id), b"{corrupt").unwrap();
    let brief2 = f._tmp.path().join("r5-impl2.md");
    std::fs::write(&brief2, "Second impl.\n").unwrap();
    let err_blocked = claim_and_dispatch_pass(&f.root, false, true, now).unwrap_err();
    assert!(
        err_blocked.to_string().contains("needs-recovery"),
        "corrupt request fence must block claim pass regardless of pending count, got: {err_blocked:#}"
    );
}

// ── Review round 1, finding 1: the Q2 checkpoints on the REAL native paths ──
//
// The tests below drive the production `LiveTrainForge` ports through the
// production `ForgeRails` landing, and the production `pr ship` entry, with a
// fake forge standing in only for the network. Authority is changed at the
// exact native wait or checkpoint, and the test proves nothing irreversible
// happens afterwards. trace:STORY-1917 trace:TASK-2344 | ai:claude

/// Mark `id` Running for this test process and return its claim token.
fn claim_for_this_process(root: &Path, id: &str) -> String {
    let token = Uuid::new_v4().to_string();
    let pid = std::process::id();
    let _lock = acquire_dispatch_lock(root).unwrap();
    let (_, mut res) = load_pair(root, id).unwrap();
    res.status = DispatchStatus::Running;
    res.started_at = Some(Utc::now());
    res.worker_pid = Some(pid);
    res.worker_start = crate::process_probe::process_start_identity(pid);
    res.claim_token = Some(token.clone());
    write_private_atomic(
        &result_path(root, id),
        &serde_json::to_vec_pretty(&res).unwrap(),
    )
    .unwrap();
    token
}

/// A fixture with a bare `origin` so the real `fetch_main` runs. With
/// `home_mandates`, mandates live in the AIDA home, where the native hold
/// release and the schedule snapshot read them; such a test must run in its
/// own process (`run_path_isolated_test`) because that home is per process.
fn native_fixture(home_mandates: bool) -> FlowFixture {
    let mut f = FlowFixture::new(&["reviewer", "implementer"]);
    if home_mandates {
        assert!(crate::test_env::is_path_isolated_process());
        f.mandate_dir = mandate::mandate_dir().unwrap();
        std::fs::create_dir_all(&f.mandate_dir).unwrap();
    }
    let origin = f._tmp.path().join("origin.git");
    git(
        f._tmp.path(),
        &["init", "-q", "--bare", origin.to_str().unwrap()],
    );
    git(
        &f.root,
        &["remote", "add", "origin", origin.to_str().unwrap()],
    );
    git(&f.root, &["push", "-q", "origin", "main"]);
    f
}

fn establish_train_ctx(f: &FlowFixture, prs: Vec<u64>) -> DispatchExecutionContext {
    let sub = submit_request(
        &f.root,
        &f.mandate_dir,
        &f.principal,
        &DispatchRequestVerb::Train { prs },
        Utc::now(),
    )
    .unwrap();
    let token = claim_for_this_process(&f.root, &sub.request.id);
    DispatchExecutionContext::establish(
        &f.root,
        &f.mandate_dir,
        &sub.request.id,
        &token,
        Utc::now(),
    )
    .unwrap()
}

fn origin_main(root: &Path) -> String {
    let out = crate::test_git::git_command()
        .arg("-C")
        .arg(root)
        .args(["rev-parse", "origin/main"])
        .output()
        .unwrap();
    String::from_utf8(out.stdout).unwrap().trim().to_string()
}

/// Commit a `[mandate.human_gates]` config and make it the committed
/// `origin/main` the authority check reads.
fn add_human_ship_gate(root: &Path) {
    std::fs::write(
        root.join(".aida/config.toml"),
        "store_path = \".aida-store\"\n\n[mandate.human_gates]\nops = [\"ship\"]\n",
    )
    .unwrap();
    git(root, &["add", ".aida/config.toml"]);
    git(root, &["commit", "-qm", "gate shipping on a human"]);
    let out = crate::test_git::git_command()
        .arg("-C")
        .arg(root)
        .args(["rev-parse", "HEAD"])
        .output()
        .unwrap();
    let sha = String::from_utf8(out.stdout).unwrap().trim().to_string();
    git(root, &["update-ref", "refs/remotes/origin/main", &sha]);
}

type Hook = std::cell::RefCell<Option<Box<dyn FnMut()>>>;
const NATIVE_TRAIN_BASE: &str = "main";

/// The network only: CI is registered and its one required row (`Build`,
/// see [`put_fake_gh_on_path`]) passes, hold-gate rows are absent, merges are
/// counted. `on_check_rows` fires inside every native wait that reads rows —
/// the train CI readiness snapshot and the hold-gate wait.
// trace:STORY-1917 trace:BUG-2401 | ai:claude
#[derive(Default)]
struct NetForge {
    on_check_rows: Hook,
    on_merge: Hook,
    merges: std::cell::Cell<usize>,
    closed: std::cell::Cell<usize>,
    /// The opened train's (tip, head branch, base) once the test knows it, so
    /// retirement can read terminal metadata: Open until `close_change`, then
    /// Closed. Unset, metadata describes an open change on the fixture base.
    // trace:BUG-2537 | ai:claude
    train: std::cell::RefCell<Option<(String, String, String)>>,
}

fn fire(hook: &Hook) {
    if let Some(h) = hook.borrow_mut().as_mut() {
        h();
    }
}

impl crate::forge::Forge for NetForge {
    // A single-attempt test fake: the guard runs once. trace:STORY-2903 | ai:claude
    fn merge_change_guarded(
        &self,
        c: &crate::forge::ChangeRef,
        opts: &crate::forge::MergeOptions,
        sink: &mut dyn crate::network_retry::RetrySink,
        guard: &mut dyn FnMut() -> anyhow::Result<()>,
    ) -> anyhow::Result<crate::forge::MergeResult> {
        guard()?;
        self.merge_change(c, opts, sink)
    }
    fn kind(&self) -> crate::forge::ForgeKind {
        crate::forge::ForgeKind::GitHub
    }
    fn authenticated_user_login(&self) -> anyhow::Result<String> {
        Ok("fake".into())
    }
    fn change_metadata(
        &self,
        _: u64,
        _: &mut dyn crate::network_retry::RetrySink,
    ) -> anyhow::Result<crate::forge::ChangeMetadata> {
        let train = self.train.borrow();
        let state = match train.as_ref() {
            Some(_) if self.merges.get() > 0 => crate::forge::ChangeState::Merged,
            Some(_) if self.closed.get() > 0 => crate::forge::ChangeState::Closed,
            _ => crate::forge::ChangeState::Open,
        };
        let (tip, head, base) = train
            .clone()
            .unwrap_or_else(|| (String::new(), String::new(), NATIVE_TRAIN_BASE.into()));
        Ok(crate::forge::ChangeMetadata {
            state,
            title: "train".into(),
            author: None,
            merged_at: None,
            base_ref: base,
            head_ref: head,
            head_sha: tip,
            is_draft: false,
            is_cross_repository: false,
            head_repo: None,
        })
    }
    // Ground truth for the confirmation boundary: the train is on base only
    // if the fake merged it. trace:BUG-2537 | ai:claude
    fn observe_change_ground_truth(
        &self,
        _: &std::path::Path,
        _: u64,
        _: &crate::forge::ChangeMetadata,
    ) -> crate::forge_observed::Observed<bool> {
        crate::forge_observed::Observed::Known(self.merges.get() > 0)
    }
    fn change_commit_headlines(
        &self,
        _: u64,
        _: &mut dyn crate::network_retry::RetrySink,
    ) -> anyhow::Result<Vec<String>> {
        unimplemented!()
    }
    fn change_reviews(
        &self,
        _: u64,
        _: &mut dyn crate::network_retry::RetrySink,
    ) -> anyhow::Result<crate::forge::ChangeReviews> {
        unimplemented!()
    }
    fn merge_change(
        &self,
        _: &crate::forge::ChangeRef,
        _: &crate::forge::MergeOptions,
        _: &mut dyn crate::network_retry::RetrySink,
    ) -> anyhow::Result<crate::forge::MergeResult> {
        self.merges.set(self.merges.get() + 1);
        fire(&self.on_merge);
        Ok(crate::forge::MergeResult {
            merged: true,
            sha: None,
            method: crate::forge::MergeMethod::Rebase,
        })
    }
    fn open_change(&self, _: crate::forge::OpenChange) -> anyhow::Result<crate::forge::ChangeRef> {
        unimplemented!()
    }
    fn change_for_branch(&self, _: &str) -> anyhow::Result<crate::forge::ChangeLookup> {
        unimplemented!()
    }
    fn change_for_spec(&self, _: &str) -> anyhow::Result<crate::forge::ChangeLookup> {
        unimplemented!()
    }
    fn merged_change_for_branch(&self, _: &str) -> anyhow::Result<crate::forge::ChangeLookup> {
        unimplemented!()
    }
    fn change_status(
        &self,
        _: &crate::forge::ChangeRef,
    ) -> anyhow::Result<crate::forge::ChangeStatus> {
        unimplemented!()
    }
    fn diff_change(&self, _: u64) -> anyhow::Result<()> {
        unimplemented!()
    }
    fn ci_status(&self, _: crate::forge::CiTarget) -> anyhow::Result<crate::forge::CiStatus> {
        unimplemented!()
    }
    fn ci_probe_for_branch(&self, _: &str) -> anyhow::Result<crate::forge::CiProbeResult> {
        unimplemented!()
    }
    fn watch_ci(
        &self,
        _: &crate::forge::ChangeRef,
    ) -> anyhow::Result<crate::gate::dispatch_types::CiState> {
        Ok(crate::gate::dispatch_types::CiState::Success)
    }
    fn stream_ci_for_branch(
        &self,
        _: &str,
        _: bool,
    ) -> anyhow::Result<crate::forge::CiProbeResult> {
        unimplemented!()
    }
    fn comment(&self, _: &crate::forge::ChangeRef, _: &str) -> anyhow::Result<()> {
        Ok(())
    }
    fn close_change(&self, _: &crate::forge::ChangeRef, _: &str) -> anyhow::Result<()> {
        self.closed.set(self.closed.get() + 1);
        Ok(())
    }
    fn mark_change_ready(&self, _: &crate::forge::ChangeRef) -> anyhow::Result<()> {
        unimplemented!()
    }
    fn checkout_change(&self, _: &crate::forge::ChangeRef) -> anyhow::Result<()> {
        unimplemented!()
    }
    fn list_changes(
        &self,
        _: crate::forge::ChangeFilter,
    ) -> anyhow::Result<Vec<crate::forge::ChangeRef>> {
        unimplemented!()
    }
    fn checks_registered(
        &self,
        _: &crate::forge::ChangeRef,
    ) -> anyhow::Result<crate::forge::CheckRegistration> {
        Ok(crate::forge::CheckRegistration::Registered)
    }
    fn check_rows(
        &self,
        _: &crate::forge::ChangeRef,
    ) -> anyhow::Result<Vec<crate::ci_gate::CheckRow>> {
        fire(&self.on_check_rows);
        Ok(vec![crate::ci_gate::CheckRow {
            name: "Build".into(),
            workflow: "CI".into(),
            bucket: "pass".into(),
            run_id: None,
            job_id: None,
        }])
    }
}

/// Real `LiveTrainForge` ports for every authority-bearing step (fetch,
/// lease, CI wait, hold release/re-arm, hold-gate wait, merge, retire);
/// only member gating, building and opening (forge metadata and pushes) are
/// stubbed. `after_fetch` fires after the real `fetch_main` returns, i.e.
/// after its own check and before the next native checkpoint.
struct NativePorts<'a> {
    live: crate::pr_train::LiveTrainForge<'a>,
    net: &'a NetForge,
    member: crate::pr_train::Member,
    fetches: usize,
    after_fetch: Option<(usize, Box<dyn FnMut()>)>,
}

impl crate::pr_train::TrainForge for NativePorts<'_> {
    fn fetch_main(&mut self) -> anyhow::Result<String> {
        let tip = self.live.fetch_main()?;
        self.fetches += 1;
        if let Some((nth, hook)) = self.after_fetch.as_mut() {
            if *nth == self.fetches {
                hook();
            }
        }
        Ok(tip)
    }
    fn lease(&mut self, pr: u64) -> std::result::Result<Box<dyn std::any::Any>, String> {
        self.live.lease(pr)
    }
    fn build(
        &mut self,
        base: &str,
        members: &[crate::pr_train::Member],
    ) -> anyhow::Result<crate::pr_train::Built> {
        self.live.dispatch_check()?;
        Ok(crate::pr_train::Built {
            base: base.to_string(),
            tip: "7121a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1".into(),
            cars: members
                .iter()
                .cloned()
                .map(|m| crate::pr_train::Car {
                    member: m,
                    commit: "7121a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1".into(),
                    patch_id: "patch".into(),
                    row_merged: Vec::new(),
                })
                .collect(),
            dropped: vec![],
            regen: None,
            regen_refused: None,
        })
    }
    fn gate(&mut self, _pr: u64) -> std::result::Result<crate::pr_train::Member, String> {
        self.live.dispatch_check().map_err(|e| format!("{e:#}"))?;
        Ok(self.member.clone())
    }
    fn open(
        &mut self,
        _train: &crate::pr_train::Built,
        branch: &str,
    ) -> anyhow::Result<crate::forge::ChangeRef> {
        self.live.dispatch_check()?;
        Ok(crate::forge::ChangeRef {
            id: 9700,
            url: String::new(),
            branch: branch.to_string(),
            base: NATIVE_TRAIN_BASE.into(),
            title: None,
        })
    }
    fn wait_ci(
        &mut self,
        change: &crate::forge::ChangeRef,
        train: &crate::pr_train::Built,
    ) -> anyhow::Result<crate::pr_train::CiVerdict> {
        self.live.wait_ci(change, train)
    }
    fn release_hold(
        &mut self,
        member: &crate::pr_train::Member,
    ) -> std::result::Result<crate::gate::merge_hold_core::MergeHoldRecord, String> {
        self.live.release_hold(member)
    }
    fn rearm_hold(&mut self, record: &crate::gate::merge_hold_core::MergeHoldRecord) -> String {
        self.live.rearm_hold(record)
    }
    fn hold_gate_green_after_release(
        &mut self,
        change: &crate::forge::ChangeRef,
        covers: &[String],
    ) -> anyhow::Result<bool> {
        self.live.hold_gate_green_after_release(change, covers)
    }
    fn retire(&mut self, change: &crate::forge::ChangeRef, why: &str) {
        self.live.retire(change, why)
    }
    // The stubbed train tip never reaches origin, so it has not landed
    // unless the forge recorded a merge. trace:STORY-2401 | ai:claude
    fn confirm_not_landed(
        &mut self,
        _change: &crate::forge::ChangeRef,
        _train: &crate::pr_train::Built,
    ) -> crate::forge_observed::Confirmed {
        if self.net.merges.get() > 0 {
            crate::forge_observed::Confirmed::Positive
        } else {
            crate::forge_observed::Confirmed::Negative
        }
    }
    fn merge(&mut self, change: &crate::forge::ChangeRef, tip: &str) -> anyhow::Result<()> {
        self.live.merge(change, tip)
    }
    fn landed(
        &mut self,
        _base: &str,
        _main: &str,
        cars: &[crate::pr_train::Car],
    ) -> Vec<Option<String>> {
        cars.iter().map(|_| None).collect()
    }
    fn parent(&mut self, _commit: &str) -> Option<String> {
        None
    }
    fn member_landed(
        &mut self,
        _change: &crate::forge::ChangeRef,
        _train: &crate::pr_train::Built,
        _car: &crate::pr_train::Car,
        _sha: Option<&str>,
    ) {
    }
    fn comment(&mut self, _pr: u64, _note: &str) {}
    fn dispatch_abort(&self) -> Option<&str> {
        self.live.dispatch_abort()
    }
}

fn live_ports<'a>(
    f: &FlowFixture,
    forge: &'a NetForge,
    ctx: &'a DispatchExecutionContext,
    member: crate::pr_train::Member,
) -> NativePorts<'a> {
    NativePorts {
        net: forge,
        live: crate::pr_train::LiveTrainForge {
            project_root: f.root.clone(),
            main_worktree: f.root.clone(),
            base: "main".into(),
            forge,
            named: true,
            dispatch_ctx: Some(ctx),
            dispatch_abort: None,
        },
        member,
        fetches: 0,
        after_fetch: None,
    }
}

fn member(
    pr: u64,
    release: Option<crate::gate::mandate_ship::MandateCover>,
) -> crate::pr_train::Member {
    crate::pr_train::Member {
        coverage_baseline: None,
        gate_audit: None,
        cover: None,
        pr,
        head: "4ead000000000000000000000000000000000000".into(),
        subject: format!("feat: member {pr} (TASK-100)"),
        body: String::new(),
        release,
    }
}

fn hold_record(pr: u64) -> crate::gate::merge_hold_core::MergeHoldRecord {
    crate::gate::merge_hold_core::MergeHoldRecord {
        schema_version: 1,
        pr,
        reason_kind: crate::gate::merge_hold_core::HoldReasonKind::Supervision,
        detail: "held for the native checkpoint test".into(),
        recused_principals: vec![],
        routed_to: vec![],
        routing_state: crate::gate::merge_hold_core::HoldRoutingState::Pending,
        target_head_sha: Some("4ead000000000000000000000000000000000000".into()),
        label_state: None,
        legacy: false,
        verdict_ref: None,
        release_condition: None,
        spec: Some("TASK-100".into()),
        spec_key: None,
        placed_by: Some("reviewer".into()),
        absorbed: vec![],
    }
}

/// A hermetic `gh` on PATH (the caller must be path-isolated): the train PR's
/// head/base/state at the built tip, a base protection requiring `Build`, one
/// short page of effective rules, and a silent success for the train's own
/// `gh pr view/edit` body refresh. Never the operator's real `gh`.
// trace:STORY-1917 trace:BUG-2401 | ai:claude
fn put_fake_gh_on_path(f: &mut FlowFixture, script: &str) -> std::path::PathBuf {
    let bin = f._tmp.path().join("fake-bin");
    std::fs::create_dir_all(&bin).unwrap();
    let gh = bin.join("gh");
    crate::test_exec::write_executable(&gh, script);
    let path = format!(
        "{}:{}",
        bin.display(),
        std::env::var("PATH").unwrap_or_default()
    );
    f.ambient.set_key("PATH", &path);
    f.ambient
        .set_key("AIDA_TEST_GH_BINARY", gh.to_str().unwrap());
    gh
}

/// The train's hermetic `gh` script (see [`put_fake_gh_on_path`]).
// trace:STORY-1917 trace:BUG-2401 | ai:claude
const TRAIN_FAKE_GH: &str = r#"#!/bin/sh
case "$*" in
  'pr view '*' --json headRefOid,baseRefName,state')
    echo '{"headRefOid":"7121a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1","baseRefName":"main","state":"OPEN"}' ;;
  'api repos/{owner}/{repo}/actions/runs?head_sha='*) echo '{"total_count":0,"workflow_runs":[]}' ;;
  'api repos/{owner}/{repo}/branches/main/protection')
    echo '{"required_status_checks":{"contexts":["Build"]}}' ;;
  'api repos/{owner}/{repo}/rules/branches/main?'*) echo '[]' ;;
esac
exit 0
"#;

/// HELD member: the original mandate is stopped and a replacement started
/// while the real hold-gate wait runs after the real release. The real
/// post-wait checkpoint refuses, the train aborts with the typed error, the
/// released hold is re-armed on disk, and nothing merges.
#[test]
fn story_1917_native_train_held_member_mandate_replaced_during_hold_gate_wait_never_merges() {
    if crate::test_env::run_path_isolated_test() {
        return;
    }
    let mut f = native_fixture(true);
    put_fake_gh_on_path(&mut f, TRAIN_FAKE_GH);
    let mandate_a = f.start_mandate(&[Scope::ShipHeld, Scope::Dispatch], false);
    let ctx = establish_train_ctx(&f, vec![9701]);
    let hold_root = crate::pr_cmd::pr_ship_hold_root(&f.root);
    crate::gate::merge_hold_core::rearm_hold(&hold_root, &hold_record(9701)).unwrap();

    let forge = NetForge::default();
    let (mdir, principal) = (f.mandate_dir.clone(), f.principal.clone());
    // BUG-2666: a held member's cover records the hold and head the mandate
    // decided on, as `mandate_ship_cover` does; the train releases only that
    // exact hold. trace:BUG-2666 | ai:claude
    let checked_hold =
        crate::gate::merge_hold_core::read_hold_record(&hold_root, 9701).expect("the armed hold");
    let cover = crate::gate::mandate_ship::MandateCover {
        gate_match: None,
        issued_supervised: false,
        supervised_by_mode: false,
        checked_hold: Some(Box::new(checked_hold)),
        checked_head: Some(member(9701, None).head),
        id: mandate_a.id.clone(),
        principal: f.principal.clone(),
    };
    let mut ports = live_ports(&f, &forge, &ctx, member(9701, Some(cover)));
    let base = origin_main(&f.root);
    let mut rails = crate::pr_train::ForgeRails::new(&mut ports, "native".into());
    let m = rails.ports.gate(9701).unwrap();
    let built = crate::pr_train::Rails::build(&mut rails, &base, &[m]).unwrap();
    let verdicts = crate::pr_train::Rails::test(&mut rails, std::slice::from_ref(&built)).unwrap();
    assert_eq!(verdicts, vec![crate::pr_train::CiVerdict::Green]);
    // Retirement confirms terminal metadata before cleanup (BUG-2537).
    let (_, opened) = rails.opened.last().expect("the train PR was opened");
    *forge.train.borrow_mut() = Some((
        built.tip.clone(),
        opened.branch.clone(),
        opened.base.clone(),
    ));
    // Armed after the CI readiness reads, so the replacement lands inside the
    // hold-gate wait that follows the real release.
    *forge.on_check_rows.borrow_mut() = Some(Box::new(move || {
        mandate::stop(&mdir, &|| Ok(()), &principal, Utc::now()).unwrap();
        let set: BTreeSet<Scope> = [Scope::ShipHeld, Scope::Dispatch].into_iter().collect();
        mandate::start_with_scopes(
            &mdir,
            &|| Ok(()),
            &principal,
            Duration::hours(2),
            Some("replacement B".into()),
            false,
            false,
            set,
            Utc::now(),
        )
        .unwrap();
    }));
    // The real release ran: the marker is gone until the abort re-arms it.
    let err = crate::pr_train::Rails::land(&mut rails, &built).unwrap_err();
    assert!(
        crate::gate::dispatch_auth::is_dispatch_authority_aborted(&err),
        "typed abort expected: {err:#}"
    );
    assert!(format!("{err:#}").contains(&mandate_a.id), "{err:#}");
    assert_eq!(forge.merges.get(), 0, "nothing merges after the abort");
    assert!(forge.closed.get() >= 1, "the train PR is retired");
    assert!(
        crate::gate::merge_hold_core::read_hold_record(&hold_root, 9701).is_some(),
        "the released hold is re-armed"
    );
}

/// UNHELD member: the requester grant is revoked after the last real
/// `fetch_main` and before the merge. The real merge checkpoint refuses
/// with the typed error and the forge sees no merge call.
#[test]
fn story_1917_native_train_unheld_member_grant_revoked_before_merge_never_merges() {
    if crate::test_env::run_path_isolated_test() {
        return;
    }
    let mut f = native_fixture(false);
    put_fake_gh_on_path(&mut f, TRAIN_FAKE_GH);
    f.start_mandate(&[Scope::ShipHeld, Scope::Dispatch], false);
    let ctx = establish_train_ctx(&f, vec![9702]);
    let forge = NetForge::default();
    let mut ports = live_ports(&f, &forge, &ctx, member(9702, None));
    let grant_id = std::env::var(crate::gate::seat_authority::GRANT_ENV).unwrap();
    // fetch 1 = wave base, 2 = land's lease check, 3 = the pre-merge re-read.
    ports.after_fetch = Some((
        3,
        Box::new(move || {
            let file = crate::gate::seat_authority::grant_dir()
                .unwrap()
                .join(format!("{grant_id}.json"));
            let mut g = crate::gate::seat_authority::read_grant(&grant_id).unwrap();
            g.revoked_at = Some(Utc::now());
            write_private_atomic(&file, &serde_json::to_vec_pretty(&g).unwrap()).unwrap();
        }),
    ));
    let mut rails = crate::pr_train::ForgeRails::new(&mut ports, "native".into());
    let base = crate::pr_train::Rails::main_tip(&mut rails).unwrap();
    let m = rails.ports.gate(9702).unwrap();
    let built = crate::pr_train::Rails::build(&mut rails, &base, &[m]).unwrap();
    crate::pr_train::Rails::test(&mut rails, std::slice::from_ref(&built)).unwrap();
    let err = crate::pr_train::Rails::land(&mut rails, &built).unwrap_err();
    assert!(
        crate::gate::dispatch_auth::is_dispatch_authority_aborted(&err),
        "typed abort expected: {err:#}"
    );
    assert_eq!(forge.merges.get(), 0);
    assert!(ports.live.dispatch_abort.is_some());
}

/// Authority lost right after a successful merge: the post-merge re-read of
/// main is refused by its dispatch check, and the warning says the request
/// lost authority instead of blaming main.
// trace:STORY-1917 | ai:claude
#[test]
fn story_1917_native_train_authority_lost_after_merge_names_the_cause() {
    if crate::test_env::run_path_isolated_test() {
        return;
    }
    let mut f = native_fixture(false);
    put_fake_gh_on_path(&mut f, TRAIN_FAKE_GH);
    f.start_mandate(&[Scope::ShipHeld, Scope::Dispatch], false);
    let ctx = establish_train_ctx(&f, vec![9705]);
    let forge = NetForge::default();
    let grant_id = std::env::var(crate::gate::seat_authority::GRANT_ENV).unwrap();
    *forge.on_merge.borrow_mut() = Some(Box::new(move || {
        let file = crate::gate::seat_authority::grant_dir()
            .unwrap()
            .join(format!("{grant_id}.json"));
        let mut g = crate::gate::seat_authority::read_grant(&grant_id).unwrap();
        g.revoked_at = Some(Utc::now());
        write_private_atomic(&file, &serde_json::to_vec_pretty(&g).unwrap()).unwrap();
    }));
    let mut ports = live_ports(&f, &forge, &ctx, member(9705, None));
    let mut rails = crate::pr_train::ForgeRails::new(&mut ports, "native".into());
    let base = crate::pr_train::Rails::main_tip(&mut rails).unwrap();
    let m = rails.ports.gate(9705).unwrap();
    let built = crate::pr_train::Rails::build(&mut rails, &base, &[m]).unwrap();
    crate::pr_train::Rails::test(&mut rails, std::slice::from_ref(&built)).unwrap();
    let _ = crate::pr_train::Rails::land(&mut rails, &built);
    let warnings = rails.warnings.join("\n");
    assert_eq!(forge.merges.get(), 1, "{warnings}");
    assert!(
        warnings.contains("merged, then its dispatch request lost authority"),
        "{warnings}"
    );
    assert!(!warnings.contains("main could not be read"), "{warnings}");
}

/// A human gate added, or the worker's claim changed, while the real CI wait
/// reads the train's check rows: the real post-read checkpoint refuses and
/// the train never lands.
// trace:STORY-1917 trace:BUG-2401 | ai:claude
#[test]
fn story_1917_native_train_human_gate_or_claim_change_during_ci_wait_refuses() {
    if crate::test_env::run_path_isolated_test() {
        return;
    }
    for case in ["human-gate", "claim"] {
        let mut f = native_fixture(false);
        put_fake_gh_on_path(&mut f, TRAIN_FAKE_GH);
        f.start_mandate(&[Scope::ShipHeld, Scope::Dispatch], false);
        let ctx = establish_train_ctx(&f, vec![9703]);
        let forge = NetForge::default();
        let root = f.root.clone();
        let req_id = ctx.request_id().to_string();
        *forge.on_check_rows.borrow_mut() = Some(Box::new(move || {
            if case == "human-gate" {
                add_human_ship_gate(&root);
            } else {
                let path = result_path(&root, &req_id);
                let mut res: DispatchResult =
                    serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
                res.claim_token = Some("another-worker".into());
                write_private_atomic(&path, &serde_json::to_vec_pretty(&res).unwrap()).unwrap();
            }
        }));
        let mut ports = live_ports(&f, &forge, &ctx, member(9703, None));
        let base = origin_main(&f.root);
        let mut rails = crate::pr_train::ForgeRails::new(&mut ports, "native".into());
        let m = rails.ports.gate(9703).unwrap();
        let built = crate::pr_train::Rails::build(&mut rails, &base, &[m]).unwrap();
        let err =
            crate::pr_train::Rails::test(&mut rails, std::slice::from_ref(&built)).unwrap_err();
        assert!(
            crate::gate::dispatch_auth::is_dispatch_authority_aborted(&err),
            "{case}: typed abort expected: {err:#}"
        );
        let text = format!("{err:#}");
        let expected = if case == "human-gate" {
            "gated by human gates"
        } else {
            "does not match worker claim"
        };
        assert!(text.contains(expected), "{case}: {text}");
        assert_eq!(forge.merges.get(), 0, "{case}");
    }
}

/// The real `pr ship` entry checkpoint: authority withdrawn after the
/// context was established refuses before any forge or git call, with the
/// typed error, and the checkpoint observer saw exactly the entry point.
#[test]
fn story_1917_native_pr_ship_entry_checkpoint_refuses_before_any_side_effect() {
    let mut f = native_fixture(false);
    f.start_mandate(&[Scope::ShipHeld, Scope::Dispatch], false);
    let sub = submit_request(
        &f.root,
        &f.mandate_dir,
        &f.principal,
        &DispatchRequestVerb::Flow {
            pr: 9704,
            no_ship: false,
            vendor: None,
        },
        Utc::now(),
    )
    .unwrap();
    let token = claim_for_this_process(&f.root, &sub.request.id);
    let ctx = DispatchExecutionContext::establish(
        &f.root,
        &f.mandate_dir,
        &sub.request.id,
        &token,
        Utc::now(),
    )
    .unwrap();
    let calls = f._tmp.path().join("gh-calls");
    let gh = f.write_executable_script(
        "logging-gh.sh",
        &format!("#!/bin/sh\necho \"$*\" >> '{}'\nexit 1\n", calls.display()),
    );
    f.ambient
        .set_key("AIDA_TEST_GH_BINARY", gh.to_str().unwrap());

    let seen: std::rc::Rc<std::cell::RefCell<Vec<crate::pr_cmd::ShipCheckpoint>>> =
        Default::default();
    let seen_in = seen.clone();
    let mdir = f.mandate_dir.clone();
    let principal = f.principal.clone();
    crate::pr_cmd::TEST_SHIP_CHECKPOINT_OBSERVER.with(|c| {
        *c.borrow_mut() = Some(Box::new(move |at| {
            seen_in.borrow_mut().push(at);
            mandate::stop(&mdir, &|| Ok(()), &principal, Utc::now()).unwrap();
        }))
    });
    struct Reset;
    impl Drop for Reset {
        fn drop(&mut self) {
            crate::pr_cmd::TEST_SHIP_CHECKPOINT_OBSERVER.with(|c| *c.borrow_mut() = None);
        }
    }
    let _reset = Reset;

    let err = crate::pr_cmd::pr_ship_with_method_and_dispatch_ctx(
        Some(9704),
        true,
        true,
        false,
        false,
        None,
        None,
        true,
        false,
        false,
        Some(60),
        false,
        crate::forge::MergeMethod::Squash,
        false,
        false,
        Some(&ctx),
    )
    .unwrap_err();
    assert!(
        crate::gate::dispatch_auth::is_dispatch_authority_aborted(&err),
        "{err:#}"
    );
    assert_eq!(*seen.borrow(), vec![crate::pr_cmd::ShipCheckpoint::Entry]);
    assert!(!calls.exists(), "no forge call before the entry checkpoint");
}

/// Every native `pr ship` checkpoint is wired, once, in order, and the last
/// one sits after the hold-gate wait and before the merge call; the
/// pre-merge refusal re-arms only a hold this ship released.
#[test]
fn story_1917_pr_ship_checkpoints_are_wired_in_order_around_every_wait() {
    let src = include_str!("../../pr_cmd/mod.rs");
    let body = src
        .split("pub(crate) fn pr_ship_with_method_and_dispatch_ctx(")
        .nth(1)
        .unwrap();
    let body = body.split("\npub(crate) fn ").next().unwrap();
    // A wrapped checkpoint call (`ShipCheckpoint::X,` then `)` on the next
    // line) reads as `ShipCheckpoint::X)`.
    let mut flat = String::new();
    let mut rest = body;
    while let Some(i) = rest.find(",\n") {
        let (head, tail) = rest.split_at(i);
        let after = tail[2..].trim_start();
        flat.push_str(head);
        if after.starts_with(')') {
            rest = after;
        } else {
            flat.push_str(",\n");
            rest = &tail[2..];
        }
    }
    flat.push_str(rest);
    let body = flat.as_str();
    let mut last = 0;
    for at in [
        "Entry",
        "PreMandateCover",
        "PostCiWait",
        "UnderMergeLease",
        "PreHoldRelease",
        "PreMerge",
    ] {
        let needle = format!("ShipCheckpoint::{at})");
        assert_eq!(body.matches(&needle).count(), 1, "{at}");
        let pos = body.find(&needle).unwrap();
        assert!(pos > last, "{at} is out of order");
        last = pos;
    }
    let ci_wait = body.find("wait_for_ship_ci(").unwrap();
    assert!(body.find("ShipCheckpoint::PostCiWait)").unwrap() > ci_wait);
    let lease = body.find("acquire_merge_lease(").unwrap();
    assert!(body.find("ShipCheckpoint::UnderMergeLease)").unwrap() > lease);
    let pre_merge = body.find("ShipCheckpoint::PreMerge)").unwrap();
    assert!(pre_merge > body.find("wait_hold_gate_green(").unwrap());
    assert!(pre_merge < body.find("landing_merge::land(").unwrap());
    // Unheld PRs are never told to re-place a hold they never had.
    let window = &body[pre_merge..body.find("landing_merge::land(").unwrap()];
    assert!(window.contains("if mandate_release.is_some() {"));
    assert!(window.contains("NO_HOLD_RELEASED_NOTE"));
    assert!(window.contains("Some(err) => err.context(refusal)"));
    // No dispatch reverify bypasses the named checkpoint function.
    assert!(!body.contains("reverify_now("));
}

/// Q2: the dispatch context cannot be dropped silently on the way into the
/// native ship and train. While a dispatch request's context is alive on
/// the worker thread, `pr ship` and `pr train` reached without it (the
/// ordinary entry points, which pass `None`) are refused by the gate before
/// anything runs, and the same calls carrying the context go on. Every flow
/// test also runs `dispatch_flow`'s real calls into `pr ship` and `pr train`
/// (their stand-in hooks sit behind the real entry check), so dropping the
/// context at one of those call sites fails them too.
// trace:STORY-1917 trace:TASK-2344 | ai:claude
#[test]
fn story_1917_dispatch_context_dropped_on_the_way_into_ship_or_train_is_refused() {
    use crate::gate::dispatch_auth::{carried, is_dispatch_authority_aborted};
    let f = native_fixture(false);
    f.start_mandate(&[Scope::ShipHeld, Scope::Dispatch], false);
    let _hooks = FlowHookGuard;
    let ctx = establish_train_ctx(&f, vec![9710]);
    let shipped = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
    let trained = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
    let (s, t) = (shipped.clone(), trained.clone());
    TEST_FLOW_SHIP_HOOK.with(|c| {
        *c.borrow_mut() = Some(Box::new(move |pr, ctx| {
            s.borrow_mut().push((pr, ctx.request_id().to_string()));
            Ok(())
        }));
    });
    TEST_FLOW_TRAIN_HOOK.with(|c| {
        *c.borrow_mut() = Some(Box::new(move |prs, ctx| {
            t.borrow_mut()
                .push((prs.to_vec(), ctx.request_id().to_string()));
            Ok(())
        }));
    });
    let ship = |dispatch_ctx: Option<&DispatchExecutionContext>| {
        crate::pr_cmd::pr_ship_with_method_and_dispatch_ctx(
            Some(9710),
            false,
            false,
            false,
            false,
            None,
            None,
            false,
            false,
            false,
            Some(1),
            false,
            crate::forge::MergeMethod::Squash,
            false,
            false,
            dispatch_ctx,
        )
    };
    let opts = crate::pr_train::TrainOptions {
        prs: &[9710],
        all_ready: false,
        dry_run: false,
        local_ci: None,
        max: 1,
        no_pull: false,
    };

    // Dropped: the ordinary entry points, with the request still executing.
    let err = crate::pr_cmd::pr_ship_with_method(
        Some(9710),
        false,
        false,
        false,
        false,
        None,
        None,
        false,
        false,
        false,
        Some(1),
        false,
        crate::forge::MergeMethod::Squash,
        false,
    )
    .unwrap_err();
    assert!(is_dispatch_authority_aborted(&err), "{err:#}");
    assert!(format!("{err:#}").contains("`pr ship` was reached without its dispatch context"));
    let err = ship(None).unwrap_err();
    assert!(is_dispatch_authority_aborted(&err), "{err:#}");
    let err = crate::pr_train::pr_train_handler(&opts).unwrap_err();
    assert!(is_dispatch_authority_aborted(&err), "{err:#}");
    assert!(format!("{err:#}").contains("`pr train` was reached without its dispatch context"));
    // A clone is the same request still executing.
    let clone = ctx.clone();
    assert!(crate::pr_train::pr_train_handler_with_dispatch_ctx(&opts, None).is_err());
    assert!(shipped.borrow().is_empty() && trained.borrow().is_empty());

    // Carried: past the real entry check to the stand-in.
    ship(Some(&clone)).unwrap();
    crate::pr_train::pr_train_handler_with_dispatch_ctx(&opts, Some(&ctx)).unwrap();
    let id = ctx.request_id().to_string();
    assert_eq!(*shipped.borrow(), vec![(9710, id.clone())]);
    assert_eq!(*trained.borrow(), vec![(vec![9710], id)]);

    // Once no request is executing, `None` is an ordinary run again.
    drop(clone);
    assert!(
        carried(None, "pr ship").is_err(),
        "the original is still alive"
    );
    drop(ctx);
    assert!(carried(None, "pr ship").unwrap().is_none());
}

/// Q2: every native train step re-checks the dispatch context.
// trace:STORY-1917 | ai:claude
#[test]
fn story_1917_native_train_steps_recheck_the_dispatch_context() {
    fn fn_body<'a>(src: &'a str, head: &str) -> &'a str {
        let start = src.find(head).unwrap_or_else(|| panic!("{head} exists"));
        let body = &src[start..];
        let end = [body[1..].find("\n    fn "), body.find("\n}\n")]
            .into_iter()
            .flatten()
            .min()
            .map_or(body.len(), |i| i + 1);
        &body[..end]
    }
    let train_src = include_str!("../../pr_train.rs");
    let live = train_src
        .split("impl TrainForge for LiveTrainForge<'_> {")
        .nth(1)
        .unwrap();
    for method in [
        "fn fetch_main(",
        "fn build(",
        "fn gate(",
        "fn open(",
        "fn release_hold(",
        "fn merge(",
    ] {
        assert!(
            fn_body(live, method).contains("self.dispatch_check()"),
            "LiveTrainForge::{method} must re-check the dispatch context"
        );
    }
    // The two waits re-check after they return, not only before.
    for (method, wait) in [
        ("fn wait_ci(", "watch_ci(change)"),
        ("fn hold_gate_green_after_release(", "wait_hold_gate_green("),
    ] {
        let body = fn_body(live, method);
        let after = &body[body.find(wait).unwrap_or_else(|| panic!("{method}"))..];
        assert!(after.contains("self.dispatch_check()"), "{method}");
    }
}

/// Review round 1: R5 through the actual scheduler. The shipped
/// `dispatch-tick` job definition is loaded from the `aida init` scaffold,
/// and each tick runs the real registry loader, the real `collect_snapshot`
/// (`mandate.dispatch_active`, `dispatch.pending`), the real `tick_core`
/// trigger logic and, when it fires, the real dispatch tick. Serve-only
/// requests stay waiting for serve; a mixed queue runs only the lane; with
/// no dispatch mandate the cadence never fires; a broken record is counted,
/// never a false zero.
// trace:STORY-1917 | ai:claude
#[test]
fn story_1917_r5_dispatch_tick_through_collect_snapshot_and_tick_core() {
    if crate::test_env::run_path_isolated_test() {
        return;
    }
    let f = native_fixture(true);
    let _hooks = FlowHookGuard;
    let agent_log = f._tmp.path().join("r5-sched-agent.log");
    let fake_agent = f.write_executable_script(
        "fake-r5-sched-agent.sh",
        &format!(
            "#!/bin/sh\necho \"$*\" >> '{}'\necho 'claude logs 55556666'\nexit 0\n",
            agent_log.display()
        ),
    );
    TEST_AGENT_BIN.with(|c| *c.borrow_mut() = Some(fake_agent));

    // The exact job `aida init` scaffolds.
    let scaffold = crate::init_cmd::init_schedule_config_section();
    let start = scaffold
        .find("[[schedule.jobs]]\nname = \"dispatch-tick\"")
        .expect("dispatch-tick scaffolded");
    let job = scaffold[start..].split("\n\n").next().unwrap();
    assert!(
        job.contains("while = ") && !job.contains("\nwhen = "),
        "{job}"
    );
    std::fs::write(
        f.root.join(".aida/config.toml"),
        format!("store_path = \".aida-store\"\n\n[schedule]\n{job}\n"),
    )
    .unwrap();

    let ran = std::cell::RefCell::new(Vec::<DispatchPassSummary>::new());
    let (root, mdir) = (f.root.clone(), f.mandate_dir.clone());
    let run = |command: &str| -> anyhow::Result<i32> {
        assert_eq!(command, "dispatch tick");
        let summary = run_dispatch_tick_sync(&root, &mdir, Utc::now())?;
        ran.borrow_mut().push(summary);
        Ok(0)
    };
    let t0 = Utc::now();
    let tick = |minutes: i64| {
        crate::maintenance_schedule::tick_project_registry_for_test(
            &f.root,
            t0 + Duration::minutes(minutes),
            &run,
        )
        .unwrap()
    };

    // No mandate, nothing pending: the gate holds the cadence back.
    tick(0);
    assert!(ran.borrow().is_empty());

    // Mandate active but nothing pending: still no run.
    let mandate_a = f.start_mandate(&[Scope::ShipHeld, Scope::Dispatch], false);
    tick(3);
    assert!(ran.borrow().is_empty());

    // Serve-only queue: the tick fires and is a cheap no-op.
    let review = submit_request(
        &f.root,
        &f.mandate_dir,
        &f.principal,
        &DispatchRequestVerb::Review {
            pr: 720,
            vendor: None,
        },
        Utc::now(),
    )
    .unwrap();
    tick(6);
    assert_eq!(ran.borrow().len(), 1);
    assert_eq!(ran.borrow()[0].spawned, 0);
    assert_eq!(ran.borrow()[0].waiting_for_serve, 1);
    assert!(!agent_log.exists(), "cron never launches a reviewer");
    assert_eq!(
        load_pair(&f.root, &review.request.id).unwrap().1.status,
        DispatchStatus::Pending
    );

    // The 2m cadence still applies while the gate is open.
    tick(7);
    assert_eq!(ran.borrow().len(), 1);

    // Mixed queue: only the lane runs; the review keeps waiting for serve.
    let brief = f._tmp.path().join("r5-sched.md");
    std::fs::write(&brief, "Implement the scheduled lane.\n").unwrap();
    let lane = submit_request(
        &f.root,
        &f.mandate_dir,
        &f.principal,
        &DispatchRequestVerb::Impl {
            name: "r5-sched-lane".into(),
            branch: "claude/r5-sched".into(),
            spec: "TASK-100".into(),
            brief,
            vendor: Some(DispatchVendor::Claude),
        },
        Utc::now(),
    )
    .unwrap();
    tick(9);
    assert_eq!(ran.borrow().len(), 2);
    assert_eq!(ran.borrow()[1].spawned, 1);
    assert_eq!(ran.borrow()[1].waiting_for_serve, 1);
    assert_eq!(
        load_pair(&f.root, &lane.request.id).unwrap().1.status,
        DispatchStatus::Done
    );

    // A broken record is counted, never a false zero.
    let before = pending_request_count(&f.root);
    std::fs::write(
        request_path(&f.root, &Uuid::new_v4().to_string()),
        b"{broken",
    )
    .unwrap();
    assert_eq!(pending_request_count(&f.root), before + 1);

    // With the dispatch mandate stopped, pending work never fires the job.
    mandate::stop(&f.mandate_dir, &|| Ok(()), &f.principal, Utc::now()).unwrap();
    assert!(!mandate::recheck(&f.mandate_dir, &mandate_a.id, &f.principal, Utc::now()).is_ok());
    tick(15);
    assert_eq!(ran.borrow().len(), 2, "no run without a dispatch mandate");
}

// ---- STORY-1917 Q2: the native `pr ship` checkpoints at run time ----
// trace:STORY-1917 | ai:claude

fn git_out(dir: &Path, args: &[&str]) -> String {
    let out = crate::test_git::git_command()
        .arg("-C")
        .arg(dir)
        .args(args)
        .output()
        .unwrap();
    String::from_utf8(out.stdout).unwrap().trim().to_string()
}

/// A `gh` stand-in for the native ship: `pr view` answers from `view`, CI is
/// one green check, label and edit calls succeed, a merge succeeds and is
/// logged. `-q`/`--jq` filters run through the real `jq`, as gh's would.
/// Every call is appended to `calls`.
fn native_ship_gh(calls: &Path, view: &Path) -> String {
    format!(
        r#"#!/usr/bin/env python3
import json, subprocess, sys
a = sys.argv[1:]
open({calls:?}, "a").write(" ".join(a) + "\n")
def opt(name):
    for i, x in enumerate(a):
        if x == name and i + 1 < len(a):
            return a[i + 1]
    return None
def emit(doc):
    q = opt("-q") or opt("--jq")
    text = json.dumps(doc)
    if q:
        r = subprocess.run(["jq", "-r", q], input=text, capture_output=True, text=True)
        sys.stdout.write(r.stdout)
        sys.exit(r.returncode)
    print(text)
    sys.exit(0)
verb = " ".join(a[:2])
if verb == "pr view":
    emit(json.load(open({view:?})))
if verb == "pr list":
    emit([])
if verb == "pr checks":
    emit([{{"name": "ci", "state": "SUCCESS", "bucket": "pass", "link": "", "workflow": "ci"}}])
if verb in ("pr merge", "pr edit", "label create"):
    sys.exit(0)
sys.exit(1)
"#
    )
}

/// An approval of `head` as `aida review record` stamps it from an
/// independent reviewer seat: bound to a live reviewer grant that the ship
/// gate re-validates against the grant store.
fn write_attested_approval(root: &Path, pr: u64, head: &str) {
    write_attested_approval_for(root, pr, head, "TASK-100");
}

/// [`write_attested_approval`] for the spec `spec`.
fn write_attested_approval_for(root: &Path, pr: u64, head: &str, spec: &str) {
    let grant_id = crate::gate::seat_authority::test_support::mint_grant_for(
        root,
        crate::test_env::HERMETIC_TEST_USER,
        "reviewer",
        &[],
    );
    let grant = crate::gate::seat_authority::read_grant(&grant_id).unwrap();
    let attestation = crate::gate::review_verdict::RecorderAttestation {
        sha: head.into(),
        seat: Some("reviewer".into()),
        grant_id: Some(grant_id),
        identity: vec!["session:independent-reviewer".into()],
        grant_binding: grant.binding.clone(),
        ..Default::default()
    };
    let rec = serde_json::json!({
        "schema_version": 1,
        "pr": pr,
        "verdict": "APPROVED",
        "head_sha": head,
        "recorded_by": "reviewer",
        "recorded_at": (Utc::now() + Duration::seconds(1)).to_rfc3339(),
        "summary": format!("approved at {head}"),
        "spec_ids": [spec],
        "findings": [],
        crate::gate::review_verdict::ATTESTATION_KEY: attestation,
    });
    let dir = root.join(".aida").join("review-verdicts");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(
        dir.join(format!("PR-{pr}.json")),
        serde_json::to_vec_pretty(&rec).unwrap(),
    )
    .unwrap();
}

/// A dispatch `flow` request for a real PR the native `pr ship` can take all
/// the way to its merge call: a GitHub forge (the `gh` above), a CI
/// workflow, a pushed feature branch, an attested independent approval at
/// its head, and the request's own mandate (`ShipHeld` + `Dispatch`). With
/// `held`, a supervision merge-hold sits on the PR, which only that mandate
/// may release.
struct NativeShip {
    f: FlowFixture,
    pr: u64,
    calls: PathBuf,
    /// `None` once a BUG-3061 test runs the unattended `pr ship` without it.
    ctx: Option<DispatchExecutionContext>,
    mandate: Mandate,
    held: bool,
}

fn native_ship(pr: u64, held: bool) -> NativeShip {
    let mut f = native_fixture(true);
    // The unheld control needs a drainable spec once ship reads its title.
    if !held {
        let mut task = plain_req("TASK-100");
        task.execution_mode = Some(aida_core::ExecutionMode::Drain);
        write_spec(&f.store, "TASK-100", &task);
        git(&f.store, &["commit", "-qam", "unheld task"]);
    }
    std::fs::write(
        f.root.join(".aida/config.toml"),
        "store_path = \".aida-store\"\n\n[forge]\nprovider = \"github\"\n",
    )
    .unwrap();
    std::fs::create_dir_all(f.root.join(".github/workflows")).unwrap();
    std::fs::write(f.root.join(".github/workflows/ci.yml"), "name: ci\n").unwrap();
    git(&f.root, &["add", "-A"]);
    git(&f.root, &["commit", "-qm", "forge config"]);
    git(&f.root, &["push", "-q", "origin", "main"]);
    git(&f.root, &["fetch", "-q", "origin"]);
    let branch = "claude/task-100";
    let subject = "feat(x): change (TASK-100)";
    git(&f.root, &["checkout", "-qb", branch]);
    std::fs::write(f.root.join("code.rs"), "// trace:TASK-100\nfn x() {}\n").unwrap();
    git(&f.root, &["add", "code.rs"]);
    git(&f.root, &["commit", "-qm", subject]);
    git(&f.root, &["push", "-q", "origin", branch]);
    let head = git_out(&f.root, &["rev-parse", "HEAD"]);
    git(&f.root, &["checkout", "-q", "main"]);
    // The same local bare origin, named with a host so the merge-hold label
    // calls can pin an owner/repo from it; git still fetches it locally.
    let origin = format!(
        "file://localhost{}",
        f._tmp.path().join("origin.git").display()
    );
    git(&f.root, &["remote", "set-url", "origin", &origin]);

    let view = f._tmp.path().join("pr-view.json");
    let doc = serde_json::json!({
        "number": pr,
        "url": format!("https://github.com/fixture/project/pull/{pr}"),
        "state": "OPEN", "isDraft": false, "mergedAt": null,
        "headRefOid": head, "headRefName": branch, "baseRefName": "main",
        "title": subject, "body": "", "labels": [],
        "mergeable": "MERGEABLE", "mergeStateStatus": "CLEAN",
        "author": {"login": "implementer"},
    });
    std::fs::write(&view, doc.to_string()).unwrap();
    let calls = f._tmp.path().join("gh-calls");
    let bin = f._tmp.path().join("fake-bin");
    std::fs::create_dir_all(&bin).unwrap();
    let gh = bin.join("gh");
    crate::test_exec::write_executable(&gh, &native_ship_gh(&calls, &view));
    let path = format!(
        "{}:{}",
        bin.display(),
        std::env::var("PATH").unwrap_or_default()
    );
    f.ambient.set_key("PATH", &path);
    f.ambient
        .set_key("AIDA_TEST_GH_BINARY", gh.to_str().unwrap());
    // The shipping advisor session's identity, checked against the PR's
    // authors and the approval's recorder before a mandate releases a hold.
    f.ambient
        .set_key("AIDA_SESSION_ID", "advisor-shipper-session");

    write_attested_approval(&f.root, pr, &head);
    if held {
        let mut record = hold_record(pr);
        record.target_head_sha = Some(head.clone());
        crate::gate::merge_hold_core::place_hold(&f.root, &record).unwrap();
    }
    let mandate = f.start_mandate(&[Scope::ShipHeld, Scope::Dispatch], false);
    let sub = submit_request(
        &f.root,
        &f.mandate_dir,
        &f.principal,
        &DispatchRequestVerb::Flow {
            pr,
            no_ship: false,
            vendor: None,
        },
        Utc::now(),
    )
    .unwrap();
    let token = claim_for_this_process(&f.root, &sub.request.id);
    let ctx = DispatchExecutionContext::establish(
        &f.root,
        &f.mandate_dir,
        &sub.request.id,
        &token,
        Utc::now(),
    )
    .unwrap();
    NativeShip {
        f,
        pr,
        calls,
        ctx: Some(ctx),
        mandate,
        held,
    }
}

const SHIP_CHECKPOINTS: [crate::pr_cmd::ShipCheckpoint; 6] = [
    crate::pr_cmd::ShipCheckpoint::Entry,
    crate::pr_cmd::ShipCheckpoint::PreMandateCover,
    crate::pr_cmd::ShipCheckpoint::PostCiWait,
    crate::pr_cmd::ShipCheckpoint::UnderMergeLease,
    crate::pr_cmd::ShipCheckpoint::PreHoldRelease,
    crate::pr_cmd::ShipCheckpoint::PreMerge,
];

impl NativeShip {
    /// Run the real `pr ship` for the request. With `revoke_at`, the request's
    /// mandate is stopped and a replacement started at that checkpoint, just
    /// before its authority check. Returns the outcome and the checkpoints
    /// reached.
    fn ship(
        &self,
        revoke_at: Option<crate::pr_cmd::ShipCheckpoint>,
    ) -> (anyhow::Result<()>, Vec<crate::pr_cmd::ShipCheckpoint>) {
        let seen: std::rc::Rc<std::cell::RefCell<Vec<crate::pr_cmd::ShipCheckpoint>>> =
            Default::default();
        let seen_in = seen.clone();
        let mdir = self.f.mandate_dir.clone();
        let principal = self.f.principal.clone();
        crate::pr_cmd::TEST_SHIP_CHECKPOINT_OBSERVER.with(|c| {
            *c.borrow_mut() = Some(Box::new(move |at| {
                seen_in.borrow_mut().push(at);
                if Some(at) == revoke_at {
                    let now = Utc::now();
                    mandate::stop(&mdir, &|| Ok(()), &principal, now).unwrap();
                    mandate::start_with_scopes(
                        &mdir,
                        &|| Ok(()),
                        &principal,
                        Duration::hours(2),
                        Some("replacement".into()),
                        false,
                        false,
                        [Scope::ShipHeld, Scope::Dispatch].into_iter().collect(),
                        now,
                    )
                    .unwrap();
                }
            }))
        });
        struct Reset;
        impl Drop for Reset {
            fn drop(&mut self) {
                crate::pr_cmd::TEST_SHIP_CHECKPOINT_OBSERVER.with(|c| *c.borrow_mut() = None);
            }
        }
        let _reset = Reset;
        let result = crate::with_review_pr_subject(
            crate::ReviewPrSubject {
                head_ref: "claude/task-100".into(),
                commit_subjects: vec!["feat(x): change (TASK-100)".into()],
            },
            || {
                crate::pr_cmd::pr_ship_with_method_and_dispatch_ctx(
                    Some(self.pr),
                    true,
                    true,
                    false,
                    false,
                    None,
                    None,
                    true,
                    false,
                    false,
                    Some(60),
                    false,
                    crate::forge::MergeMethod::Squash,
                    false,
                    false,
                    self.ctx.as_ref(),
                )
            },
        );
        let seen = seen.borrow().clone();
        (result, seen)
    }

    fn merges(&self) -> usize {
        std::fs::read_to_string(&self.calls)
            .unwrap_or_default()
            .lines()
            .filter(|l| l.starts_with("pr merge "))
            .count()
    }

    fn refused_rows(&self, mandate_id: &str) -> Vec<crate::gate::dispatch_types::ActionRow> {
        crate::mandate_drive::ledger_rows(&self.f.root, mandate_id)
            .into_iter()
            .map(|(_, _, row)| row)
            .filter(|row| {
                row.lane == format!("pr:{}", self.pr)
                    && row.outcome == crate::gate::dispatch_types::Outcome::Refused
            })
            .collect()
    }

    /// Authority withdrawn at `at` stops the real ship there: the typed
    /// abort, no merge call, and, before the merge, a refusal that re-arms
    /// only a hold this ship released and is ledgered under the request's
    /// own mandate, never the replacement.
    fn assert_refused_at(&self, at: crate::pr_cmd::ShipCheckpoint) {
        let (result, seen) = self.ship(Some(at));
        let err = result.expect_err("authority was withdrawn; the ship must refuse");
        let text = format!("{err:#}");
        let case = format!("held={} at {at:?}", self.held);
        assert!(
            crate::gate::dispatch_auth::is_dispatch_authority_aborted(&err),
            "{case}: typed abort expected: {text}"
        );
        assert!(text.contains(&self.mandate.id), "{case}: {text}");
        let upto = SHIP_CHECKPOINTS.iter().position(|c| *c == at).unwrap();
        assert_eq!(seen, SHIP_CHECKPOINTS[..=upto].to_vec(), "{case}");
        assert_eq!(self.merges(), 0, "{case}: no merge after the refusal");
        let hold = crate::gate::merge_hold_core::read_hold_record(&self.f.root, self.pr);
        assert_eq!(hold.is_some(), self.held, "{case}: hold on disk");
        let replacement = crate::gate::mandate::current_state();
        let crate::gate::mandate::MandateState::Active(replacement) = replacement else {
            panic!("{case}: the replacement mandate is active");
        };
        assert_ne!(replacement.id, self.mandate.id, "{case}");
        assert!(self.refused_rows(&replacement.id).is_empty(), "{case}");
        // Every post-entry refusal, not only the pre-merge one, leaves one
        // `pr:<N>` row under the request's own mandate.
        // trace:STORY-1917 | ai:claude
        let rows = self.refused_rows(&self.mandate.id);
        assert_eq!(rows.len(), 1, "{case}: ledgered under its own mandate");
        assert!(
            rows[0]
                .why
                .as_deref()
                .is_some_and(|w| w.contains("left OPEN")),
            "{case}: {rows:?}"
        );
        if at != crate::pr_cmd::ShipCheckpoint::PreMerge {
            return;
        }
        assert!(text.contains("left OPEN"), "{case}: {text}");
        if self.held {
            assert!(
                text.contains("The merge-hold is re-armed."),
                "{case}: {text}"
            );
            assert!(
                !text.contains(crate::pr_cmd::NO_HOLD_RELEASED_NOTE),
                "{case}: {text}"
            );
        } else {
            assert!(
                text.contains(crate::pr_cmd::NO_HOLD_RELEASED_NOTE),
                "{case}: {text}"
            );
            assert!(!text.contains("re-armed"), "{case}: {text}");
        }
    }
}

/// Clear the per-process mandate store between fixtures of one isolated test.
fn reset_home_mandates() {
    let dir = mandate::mandate_dir().unwrap();
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
}

/// The fixture is sound: with authority intact the native ship passes every
/// checkpoint in order and makes exactly one merge call, releasing the hold
/// under the request's mandate when the PR is held.
#[test]
fn story_1917_native_pr_ship_fixture_reaches_the_merge_through_every_checkpoint() {
    if crate::test_env::run_path_isolated_test() {
        return;
    }
    for held in [false, true] {
        reset_home_mandates();
        let s = native_ship(9710, held);
        let (result, seen) = s.ship(None);
        result.unwrap_or_else(|e| panic!("held={held}: {e:#}"));
        assert_eq!(seen, SHIP_CHECKPOINTS.to_vec(), "held={held}");
        assert_eq!(s.merges(), 1, "held={held}");
        assert!(
            crate::gate::merge_hold_core::read_hold_record(&s.f.root, s.pr).is_none(),
            "held={held}: the hold was released for the merge"
        );
    }
}

/// UNHELD PR: authority withdrawn at each of the post-entry checkpoints of a
/// real `pr ship` refuses there, with the typed abort and no merge. At the
/// pre-merge checkpoint the refusal says no hold was released (nothing to
/// re-arm) and is ledgered under the request's own mandate.
#[test]
fn story_1917_native_pr_ship_unheld_refuses_at_each_checkpoint_without_merging() {
    if crate::test_env::run_path_isolated_test() {
        return;
    }
    for at in &SHIP_CHECKPOINTS[2..] {
        reset_home_mandates();
        native_ship(9711, false).assert_refused_at(*at);
    }
}

/// HELD PR: the same, with a supervision hold the request's mandate may
/// release. Before the release the hold is never touched; at the pre-merge
/// checkpoint the hold this ship released is re-armed and the refusal is
/// ledgered under the request's own mandate.
#[test]
fn story_1917_native_pr_ship_held_refuses_at_each_checkpoint_and_rearms_only_its_release() {
    if crate::test_env::run_path_isolated_test() {
        return;
    }
    for at in &SHIP_CHECKPOINTS[2..] {
        reset_home_mandates();
        native_ship(9712, true).assert_refused_at(*at);
    }
}

/// Real compatibility recorder output must neither skip a fresh review nor
/// report approval success through either flow mode. A fresh authorized
/// recording invocation, rather than a fabricated attestation, restores success.
// trace:BUG-2398 | ai:codex
#[test]
fn bug_2398_dispatch_flow_ungranted_artifact_requires_fresh_authorized_review() {
    if crate::test_env::run_path_isolated_test() {
        return;
    }
    // The real CLI child qualifies its presenter by its actual PID namespace.
    // Mint fixture grants in that same namespace instead of the unit-test
    // default host namespace; keep production validation intact.
    // trace:TASK-2861 | ai:codex
    let ns = aida_core::local_pid_ns();
    crate::gate::review_authority::with_pid_namespace(ns.as_deref(), || {
        ungranted_artifact_requires_fresh_authorized_review_in_namespace();
    });
}

fn ungranted_artifact_requires_fresh_authorized_review_in_namespace() {
    use crate::gate::{review_authority as ra, review_verdict as rv, seat_authority as sa};
    let mut f = FlowFixture::new(&["reviewer", "implementer"]);
    f.start_mandate(&[Scope::ShipHeld, Scope::Dispatch], false);
    let _hooks = FlowHookGuard;
    let head = crate::resolve_commit_sha(&f.root, "HEAD").unwrap();
    let parent = std::env::var(sa::GRANT_ENV).unwrap();
    f.ambient.set_key(sa::GRANT_ENV, "");
    f.ambient
        .set_key("AIDA_AGENT_NAME", "codex-reviewer-fixture");
    f.ambient.set_key("AIDA_AGENT_TYPE", "codex");
    f.ambient
        .set_key("AIDA_SESSION_ID", "independent-2398-reviewer");
    let identity = ra::IdentitySource {
        session_ids: vec!["independent-2398-reviewer".into()],
        ..Default::default()
    };
    ra::with_identity_source(identity, || {
        crate::handle_review_record_fixture_at(
            f.root.clone(),
            "TASK-100",
            "approved",
            Some(&head),
            Some("main"),
            Some("actual named non-TTY ungranted recorder"),
            &[],
            &[],
            None,
        )
    })
    .unwrap();
    let ungranted = rv::current_verdict(&f.root, "TASK-100").unwrap().body;
    std::fs::create_dir_all(rv::verdict_path(&f.root, "PR-601").parent().unwrap()).unwrap();
    let reviewer = sa::test_support::mint_grant_for(&f.root, &f.principal, "reviewer", &[]);
    // The matching CLI uses the live namespace, whereas in-process unit checks
    // default to host tokens. Pin this fixture contract before spawning it.
    // trace:TASK-2889 | ai:codex
    let reviewer_grant = sa::read_grant(&reviewer).unwrap();
    let start = aida_core::liveness::process_start_identity(std::process::id()).unwrap();
    let expected = ra::qualify_with_pid_ns(
        ra::process_token("proc", std::process::id(), Some(&start)),
        aida_core::local_pid_ns()
            .as_deref()
            .filter(|ns| *ns != "4026531836"),
    );
    assert_eq!(reviewer_grant.binding, vec![expected]);
    f.ambient.set_key(sa::GRANT_ENV, &parent);
    f.ambient.unset_key("AIDA_SESSION_ID");
    let gh_body = serde_json::json!({"headRefOid":head, "headRefName":"feature-2398", "baseRefName":"main", "state":"OPEN", "mergeStateStatus":"CLEAN", "title":"fixture (TASK-100)"});
    let view_file = f._tmp.path().join("pr-view.json");
    std::fs::write(&view_file, gh_body.to_string()).unwrap();
    let gh = f.write_executable_script(
        "gh-2398",
        &format!("#!/bin/sh\ncat '{}'\n", view_file.display()),
    );
    f.ambient.set_key("AIDA_TEST_GH_BINARY", gh);
    TEST_FLOW_WAIT_CI_HOOK.with(|c| {
        *c.borrow_mut() = Some(Box::new(|_, _, ctx, ship| {
            ctx.reverify_now(ship)?;
            Ok(crate::gate::dispatch_types::CiState::Success)
        }))
    });
    TEST_FLOW_SHIP_HOOK.with(|c| {
        *c.borrow_mut() = Some(Box::new(|_, _| panic!("ungranted artifact reached ship")))
    });
    let calls = f._tmp.path().join("review-calls");
    let no_review = f.write_executable_script(
        "review-no-authority",
        &format!("#!/bin/sh\necho review >> '{}'\n", calls.display()),
    );
    TEST_AIDA_BIN.with(|c| *c.borrow_mut() = Some(no_review));
    for (pr, no_ship) in [(601, false), (602, true), (603, true)] {
        std::fs::write(rv::verdict_path(&f.root, &format!("PR-{pr}")), &ungranted).unwrap();
        if pr == 603 {
            let aida = crate::test_exec::matching_aida_cli().display().to_string();
            let fresh = f.write_executable_script("review-fresh-authority", &format!(
                "#!/bin/sh\nset -eu\necho authorized >> '{}'\nAIDA_SESSION_GRANT='{}' AIDA_USER='{}' AIDA_SESSION_ID=independent-2398-reviewer AIDA_ROLE_INSTANCE=driver AIDA_PROJECT_ROOT='{}' '{}' review record TASK-100 --verdict approved --sha '{}'\nAIDA_PROJECT_ROOT='{}' '{}' review verdict TASK-100 --json > '{}/PR-603.json'\n",
                calls.display(), reviewer, f.principal, f.root.display(), aida, head,
                f.root.display(), aida, f.root.join(".aida/review-verdicts").display()
            ));
            TEST_AIDA_BIN.with(|c| *c.borrow_mut() = Some(fresh));
        }
        let now = Utc::now();
        let sub = submit_request(
            &f.root,
            &f.mandate_dir,
            &f.principal,
            &DispatchRequestVerb::Flow {
                pr,
                no_ship,
                vendor: Some(DispatchVendor::Claude),
            },
            now,
        )
        .unwrap();
        let result =
            execute_one_request(&f.root, &f.mandate_dir, &sub.request.id, true, now).unwrap();
        assert_eq!(
            result.status,
            if pr == 603 {
                DispatchStatus::Done
            } else {
                DispatchStatus::Failed
            },
            "{result:?}\n{}",
            std::fs::read_to_string(f.root.join(".aida/dispatch").join(&result.log_path))
                .unwrap_or_else(|err| format!("dispatch log unavailable: {err}"))
        );
        if pr != 603 {
            assert!(!result.summary.contains("with green CI"), "{result:?}");
        }
    }
    let calls = std::fs::read_to_string(calls).unwrap();
    assert_eq!(
        calls.lines().filter(|line| *line == "review").count(),
        2,
        "both modes must invoke fresh review"
    );
    assert!(calls.contains("authorized"));
}

// STORY-2884: an unset execution mode admitted under the project's drain
// default is admitted for the head whose files were checked. These tests
// drive the real `pr ship` (`pr_ship_with_method_and_dispatch_ctx`) on the
// STORY-1917 native-ship fixture: a GitHub `gh` stand-in, a pushed feature
// branch, an attested independent approval and green CI.
//
// Mutation contract: deleting `unset_default_heads.record(&head)` in the
// ship's `change_paths` closure, or the `moved_refusal` block after
// `ship_preflight_gates`, in `pr_cmd.rs` lets the moved-head ship below
// reach `gh pr merge` and fails
// `story_2884_native_ship_refuses_a_head_that_moved_after_the_default_check`.
mod story_2884_ship_head_race_tests {
    // trace:STORY-2884 | ai:claude

    use super::*;

    const PR: u64 = 9884;
    const BRANCH: &str = "claude/bug-100";
    const SUBJECT: &str = "fix(x): change (BUG-100)";

    /// The `--json` fields of the GitHub forge's `change_status` read, which is
    /// what `pr ship` reads the PR head with.
    const STATUS_FIELDS: &str = "state,mergeable,reviewDecision,headRefOid";

    /// [`native_ship_gh`], except that while the file `first_head` exists, the
    /// next head read (`change_status`) answers with its SHA and removes it: the
    /// head the ship's default check sees. Every later read, and every other
    /// call, answers with the PR's head in `view`.
    fn moving_head_gh(calls: &Path, view: &Path, first_head: &Path) -> String {
        format!(
            r#"#!/usr/bin/env python3
import json, os, subprocess, sys
a = sys.argv[1:]
open({calls:?}, "a").write(" ".join(a) + "\n")
def opt(name):
    for i, x in enumerate(a):
        if x == name and i + 1 < len(a):
            return a[i + 1]
    return None
def emit(doc):
    q = opt("-q") or opt("--jq")
    text = json.dumps(doc)
    if q:
        r = subprocess.run(["jq", "-r", q], input=text, capture_output=True, text=True)
        sys.stdout.write(r.stdout)
        sys.exit(r.returncode)
    print(text)
    sys.exit(0)
verb = " ".join(a[:2])
doc0 = json.load(open({view:?}))
if verb == "pr view":
    doc = dict(doc0)
    if opt("--json") == {STATUS_FIELDS:?} and os.path.exists({first_head:?}):
        doc["headRefOid"] = open({first_head:?}).read().strip()
        os.remove({first_head:?})
        open({calls:?}, "a").write("served first head " + doc["headRefOid"] + "\n")
    emit(doc)
if verb == "pr list":
    # The PR itself is the one open change; nothing is stacked on its branch.
    if opt("--base") is not None or os.path.exists({view:?} + ".empty"):
        emit([])
    emit([{{"number": doc0["number"], "url": doc0["url"],
            "headRefName": doc0["headRefName"], "baseRefName": doc0["baseRefName"]}}])
if verb == "pr checks":
    emit([{{"name": "ci", "state": "SUCCESS", "bucket": "pass", "link": "", "workflow": "ci"}}])
if verb in ("pr merge", "pr edit", "label create"):
    sys.exit(0)
sys.exit(1)
"#
        )
    }

    /// An unset-mode ordinary bug, BUG-100, on a project whose trusted default
    /// branch sets the drain default for bugs, shipped through the stand-in `gh`.
    struct UnsetShip {
        f: FlowFixture,
        calls: PathBuf,
        first_head: PathBuf,
    }

    /// Commit `path` with `body` on the current branch; returns the new SHA.
    fn commit_file(f: &FlowFixture, path: &str, body: &str) -> String {
        let file = f.root.join(path);
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::write(&file, body).unwrap();
        git(&f.root, &["add", path]);
        git(&f.root, &["commit", "-qm", SUBJECT]);
        git_out(&f.root, &["rev-parse", "HEAD"])
    }

    impl UnsetShip {
        /// The PR's branch carries commit H1 (an ordinary file, or with
        /// `protected_h1` a protected gate path). With `moved`, a second commit
        /// H2 touching a protected gate path sits on top, and the ship's first
        /// head read (its default check) sees H1 while every later one sees H2.
        /// Returns the fixture and `(H1, PR head)`.
        fn new(protected_h1: bool, moved: bool) -> (Self, String, String) {
            let mut f = native_fixture(true);
            let mut bug = plain_req("BUG-100");
            bug.req_type = aida_core::RequirementType::Bug;
            bug.execution_mode = None;
            write_spec(&f.store, "BUG-100", &bug);
            git(&f.store, &["add", "-A"]);
            git(&f.store, &["commit", "-qm", "BUG-100"]);
            std::fs::write(
                f.root.join(".aida/config.toml"),
                "store_path = \".aida-store\"\n\n[forge]\nprovider = \"github\"\n\n\
                 [gate.unset_mode]\ndefault = \"drain\"\ndrain_types = [\"bug\", \"task\"]\n",
            )
            .unwrap();
            std::fs::create_dir_all(f.root.join(".github/workflows")).unwrap();
            std::fs::write(f.root.join(".github/workflows/ci.yml"), "name: ci\n").unwrap();
            git(&f.root, &["add", "-A"]);
            git(&f.root, &["commit", "-qm", "forge config, drain default"]);
            git(&f.root, &["push", "-q", "origin", "main"]);
            git(&f.root, &["fetch", "-q", "origin"]);

            git(&f.root, &["checkout", "-qb", BRANCH]);
            let h1 = if protected_h1 {
                commit_file(
                    &f,
                    "aida-cli-lib/src/gate/relaxed.rs",
                    "// trace:BUG-100\nfn relaxed() {}\n",
                )
            } else {
                commit_file(&f, "code.rs", "// trace:BUG-100\nfn x() {}\n")
            };
            let head = if moved {
                commit_file(
                    &f,
                    "aida-cli-lib/src/gate/relaxed.rs",
                    "// trace:BUG-100\nfn relaxed() {}\n",
                )
            } else {
                h1.clone()
            };
            git(&f.root, &["push", "-q", "origin", BRANCH]);
            git(&f.root, &["checkout", "-q", "main"]);
            let origin = format!(
                "file://localhost{}",
                f._tmp.path().join("origin.git").display()
            );
            git(&f.root, &["remote", "set-url", "origin", &origin]);

            let view = f._tmp.path().join("pr-view.json");
            let doc = serde_json::json!({
                "number": PR,
                "url": format!("https://github.com/fixture/project/pull/{PR}"),
                "state": "OPEN", "isDraft": false, "mergedAt": null,
                "headRefOid": head, "headRefName": BRANCH, "baseRefName": "main",
                "title": SUBJECT, "body": "", "labels": [],
                "mergeable": "MERGEABLE", "mergeStateStatus": "CLEAN",
                "author": {"login": "implementer"},
            });
            std::fs::write(&view, doc.to_string()).unwrap();
            let calls = f._tmp.path().join("gh-calls");
            let first_head = f._tmp.path().join("first-head");
            if moved {
                std::fs::write(&first_head, &h1).unwrap();
            }
            // trace:STORY-2884 | ai:claude
            put_fake_gh_on_path(&mut f, &moving_head_gh(&calls, &view, &first_head));
            f.ambient
                .set_key("AIDA_SESSION_ID", "advisor-shipper-session");
            // The approval and CI are valid for the PR's (final) head.
            write_attested_approval_for(&f.root, PR, &head, "BUG-100");
            (
                Self {
                    f,
                    calls,
                    first_head,
                },
                h1,
                head,
            )
        }

        /// The real, unattended `pr ship` (no mandate, no terminal).
        fn ship(&self) -> anyhow::Result<()> {
            self.run(false, false)
        }

        fn run(&self, dry_run: bool, cleanup: bool) -> anyhow::Result<()> {
            crate::with_review_pr_subject(
                crate::ReviewPrSubject {
                    head_ref: BRANCH.into(),
                    commit_subjects: vec![SUBJECT.into()],
                },
                || {
                    crate::pr_cmd::pr_ship_with_method_and_dispatch_ctx(
                        Some(PR),
                        true,
                        !cleanup,
                        dry_run,
                        false,
                        None,
                        None,
                        true,
                        false,
                        false,
                        Some(60),
                        false,
                        crate::forge::MergeMethod::Squash,
                        false,
                        false,
                        None,
                    )
                },
            )
        }

        fn calls(&self) -> String {
            std::fs::read_to_string(&self.calls).unwrap_or_default()
        }

        fn merges(&self) -> usize {
            self.calls()
                .lines()
                .filter(|l| l.starts_with("pr merge "))
                .count()
        }
    }

    // trace:BUG-2709 | ai:codex
    #[test]
    fn bug_2709_empty_list_preserves_supervision() {
        if crate::test_env::run_path_isolated_test() {
            return;
        }
        let (s, _, _) = UnsetShip::new(true, false);
        let view = s.f._tmp.path().join("pr-view.json");
        git(&s.f.root, &["branch", "topic", BRANCH]);
        git(&s.f.root, &["push", "-q", "origin", "topic"]);
        let doc = std::fs::read_to_string(&view)
            .unwrap()
            .replace(BRANCH, "topic");
        std::fs::write(&view, doc).unwrap();
        std::fs::write(view.with_extension("json.empty"), "").unwrap();
        let err = s.ship().unwrap_err();
        assert!(
            err.to_string().contains("awaiting independent review"),
            "{err:#}"
        );
        assert_eq!(s.merges(), 0);
    }

    #[test]
    fn bug_2709_failed_read_refuses() {
        if crate::test_env::run_path_isolated_test() {
            return;
        }
        let (s, _, _) = UnsetShip::new(false, false);
        std::fs::remove_file(s.f._tmp.path().join("pr-view.json")).unwrap();
        let err = s.ship().unwrap_err();
        assert!(
            err.to_string()
                .contains("PR 9884 could not be read completely"),
            "{err:#}"
        );
        assert_eq!(s.merges(), 0);
        assert!(!s.calls().contains("--remove-label"));
    }

    #[test]
    fn bug_2709_incomplete_fields_refuse() {
        if crate::test_env::run_path_isolated_test() {
            return;
        }
        let (s, _, _) = UnsetShip::new(false, false);
        let view = s.f._tmp.path().join("pr-view.json");
        let full: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&view).unwrap()).unwrap();
        for (key, field, value) in [
            ("title", "title", ""),
            ("baseRefName", "base", ""),
            ("headRefName", "head branch", ""),
            ("headRefOid", "head SHA", ""),
            ("headRefOid", "head SHA", "abc"),
        ] {
            let mut doc = full.clone();
            doc[key] = value.into();
            std::fs::write(&view, doc.to_string()).unwrap();
            let err = s.run(true, false).unwrap_err();
            assert!(err.to_string().contains(field), "{key}: {err:#}");
        }
        assert_eq!(s.merges(), 0);
    }

    // A terminal state counts only once git confirms it: a train receipt or a
    // real landing recovers; anything else refuses before any cleanup.
    // trace:BUG-2709 | ai:claude
    #[test]
    fn bug_2709_terminal_states_need_confirmation() {
        if crate::test_env::run_path_isolated_test() {
            return;
        }
        let unconfirmed = Some("its state could not be confirmed");
        for (state, land, branch, refusal) in [
            ("MERGED", "", BRANCH, unconfirmed),
            ("MERGED", "landing", "  ", Some("confirmed (head branch)")),
            ("CLOSED", "receipt", BRANCH, None),
            ("CLOSED", "", BRANCH, Some("is closed")),
            ("MERGED", "landing", BRANCH, None),
        ] {
            let (s, _, head) = UnsetShip::new(false, false);
            let root = &s.f.root;
            if land == "receipt" {
                let msg = format!("land (#{PR})\n\nAida-Train-Member: #{PR} at {head}");
                git(root, &["commit", "-q", "--allow-empty", "-m", &msg]);
                git(root, &["push", "-q", "origin", "main"]);
            } else if land == "landing" {
                git(root, &["push", "-q", "origin", &format!("{BRANCH}:main")]);
            }
            let lease = (land.is_empty() && state == "MERGED").then(|| {
                let text = format!(
                    "id = \"01a2709d0000\"\nscope = \"BUG-100\"\nslug = \"bug-100\"\nowner = \"t\"\n\
                     worktree_path = '{}'\nbranch = \"{BRANCH}\"\nstarted_at = \"2026-12-24T00:00:00Z\"\n\
                     hostname = \"{}\"\n",
                    root.display(),
                    crate::coordination::hostname()
                );
                let path = crate::lease_path(root, "01a2709d0000");
                std::fs::create_dir_all(path.parent().unwrap()).unwrap();
                std::fs::write(&path, text).unwrap();
                path
            });
            let view = s.f._tmp.path().join("pr-view.json");
            let mut doc: serde_json::Value =
                serde_json::from_slice(&std::fs::read(&view).unwrap()).unwrap();
            (doc["state"], doc["headRefName"]) = (state.into(), branch.into());
            std::fs::write(&view, doc.to_string()).unwrap();
            let result = s.run(false, true);
            let log = std::fs::read_to_string(root.join(".aida/advisor-activity.jsonl"));
            let log = log.unwrap_or_default();
            assert_eq!(s.merges(), 0, "{state} {land}");
            match refusal {
                None => assert!(
                    result.is_ok() && log.contains(&format!("no lease for branch {BRANCH}")),
                    "{state} {land}: {result:?} {log}"
                ),
                Some(why) => {
                    let err = result.unwrap_err().to_string();
                    assert!(
                        err.contains(why) && !log.contains("pr-cleanup"),
                        "{err} {log}"
                    );
                }
            }
            assert!(lease.is_none_or(|path| path.exists()), "{state} {land}");
        }
    }

    /// Control: with the head unchanged, the unset bug takes the drain default
    /// and the real ship merges it once.
    #[test]
    fn story_2884_native_ship_merges_an_unset_bug_whose_head_did_not_move() {
        if crate::test_env::run_path_isolated_test() {
            return;
        }
        let (s, _, _) = UnsetShip::new(false, false);
        s.ship()
            .unwrap_or_else(|e| panic!("{e:#}\ngh calls:\n{}", s.calls()));
        assert_eq!(s.merges(), 1, "gh calls:\n{}", s.calls());
    }

    /// Control: the ship does check the head's files. The same unchanged-head
    /// ship, whose head touches a protected gate path, is held for review.
    #[test]
    fn story_2884_native_ship_holds_an_unset_bug_whose_head_touches_a_protected_path() {
        if crate::test_env::run_path_isolated_test() {
            return;
        }
        let (s, _, _) = UnsetShip::new(true, false);
        let err = s
            .ship()
            .expect_err("a protected path withdraws the default");
        let text = format!("{err:#}");
        assert!(
            text.contains("awaiting independent review"),
            "{text}\ngh calls:\n{}",
            s.calls()
        );
        assert_eq!(s.merges(), 0, "gh calls:\n{}", s.calls());
    }

    /// The race: the default check reads H1 (an ordinary file), then the PR head
    /// moves to H2, which touches a protected gate path, before preflight. H2
    /// carries a valid approval and green CI. The ship must refuse at preflight,
    /// naming both heads, with no hold release and no merge call.
    #[test]
    fn story_2884_native_ship_refuses_a_head_that_moved_after_the_default_check() {
        if crate::test_env::run_path_isolated_test() {
            return;
        }
        let (s, h1, h2) = UnsetShip::new(false, true);
        assert_ne!(h1, h2);
        let err = s
            .ship()
            .expect_err("the head moved after the default check; ship must refuse");
        let text = format!("{err:#}");
        let calls = s.calls();
        assert!(
            !s.first_head.exists(),
            "the default check read the PR head (H1): {text}\ngh calls:\n{calls}"
        );
        assert!(
            text.contains(
                "head moved after its unset execution mode took the project's drain default"
            ),
            "{text}\ngh calls:\n{calls}"
        );
        assert!(text.contains(&h1[..12]), "names the checked head: {text}");
        assert!(text.contains(&h2[..12]), "names the preflight head: {text}");
        assert_eq!(s.merges(), 0, "no merge call:\n{calls}");
        assert!(
            !calls.contains("--remove-label"),
            "no hold release:\n{calls}"
        );
    }
}

// ---- BUG-3061: the supervised hold says why the mandate does not cover it ----
// trace:BUG-3061 | ai:claude

/// [`native_ship`]'s unheld PR with its specs in mode drive. With `binary`,
/// the change also adds that file (the mandate refuses binary trace
/// evidence); with `two`, it ships TASK-101 too. `mandate`: `None` leaves
/// none, `Some(true)` re-mints it with `--include-supervised`. Returns the
/// fixture and the outcome of the unattended `aida pr ship`.
fn bug_3061_ship(
    pr: u64,
    binary: Option<&str>,
    two: bool,
    mandate: Option<bool>,
) -> (NativeShip, anyhow::Result<()>) {
    use clap::Parser;
    let mut s = native_ship(pr, false);
    // A live dispatch context makes a context-less ship refuse.
    s.ctx = None;
    let (root, store) = (&s.f.root, &s.f.store);
    let ids: &[&str] = if two {
        &["TASK-100", "TASK-101"]
    } else {
        &["TASK-100"]
    };
    let subject = format!("feat(x): change ({})", ids.join(", "));
    // TASK-101 supersedes TASK-100, so the PR's claim covers both.
    let first = plain_req("TASK-100");
    for id in ids {
        let mut req = if *id == "TASK-100" {
            first.clone()
        } else {
            plain_req(id)
        };
        if *id != "TASK-100" {
            req.relationships.push(aida_core::Relationship {
                rel_type: aida_core::RelationshipType::Supersedes,
                target_id: first.id,
                created_at: None,
                created_by: None,
            });
        }
        write_spec(store, id, &req);
    }
    git(store, &["add", "-A"]);
    git(store, &["commit", "-qm", "drive specs"]);
    // The forge names the change in the pinned (local) origin repo.
    let view = s.f._tmp.path().join("pr-view.json");
    let mut doc: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&view).unwrap()).unwrap();
    let origin = s.f._tmp.path().join("origin");
    doc["url"] = format!("https://localhost{}/pull/{pr}", origin.display()).into();
    doc["title"] = subject.clone().into();
    if let Some(name) = binary {
        git(root, &["checkout", "-q", "claude/task-100"]);
        std::fs::write(root.join(name), b"\0bin").unwrap();
        git(root, &["add", "-A"]);
        git(root, &["commit", "-qm", &subject]);
        git(root, &["push", "-q", "origin", "claude/task-100"]);
        let head = git_out(root, &["rev-parse", "HEAD"]);
        git(root, &["checkout", "-q", "main"]);
        doc["headRefOid"] = head.clone().into();
        write_attested_approval(root, pr, &head);
    }
    std::fs::write(&view, doc.to_string()).unwrap();
    if mandate != Some(false) {
        reset_home_mandates();
    }
    if mandate == Some(true) {
        let (dir, who, now) = (&s.f.mandate_dir, &s.f.principal, Utc::now());
        let scopes = [Scope::ShipHeld].into_iter().collect();
        let ttl = Duration::hours(2);
        s.mandate =
            mandate::start_with_scopes(dir, &|| Ok(()), who, ttl, None, true, false, scopes, now)
                .unwrap();
    }
    // From argv, through the parser and the early dispatch point of `aida`.
    let argv = format!("aida pr ship {pr} --no-pull --no-cleanup --no-trailer-check --wait 60");
    let cli = crate::TEST_CLI.try_parse_from(argv.split(' ')).unwrap();
    let crate::cli::Command::Registered(ship) = &cli.command;
    let subject = crate::ReviewPrSubject {
        head_ref: "claude/task-100".into(),
        commit_subjects: vec![subject],
    };
    let result =
        crate::with_review_pr_subject(subject, || ship.run_early(&cli.globals).map(|_| ()));
    (s, result)
}

/// The `⏸` lines of an isolated child's stderr, colour codes removed.
fn bug_3061_paused(output: &std::process::Output) -> Vec<String> {
    let text = String::from_utf8_lossy(&output.stderr);
    let plain = regex::Regex::new("\x1b\\[[0-9;]*m")
        .unwrap()
        .replace_all(&text, "");
    plain
        .lines()
        .filter(|l| l.starts_with('⏸'))
        .map(str::to_owned)
        .collect()
}

/// The hold prints the reason and records nothing of it, as before.
#[cfg(unix)]
fn bug_3061_recorded_nothing(s: &NativeShip) {
    let events = std::fs::read_to_string(crate::events::events_path(&s.f.root)).unwrap();
    assert!(!events.contains("\"mandate-ship\""), "{events}");
    assert_eq!(s.refused_rows(&s.mandate.id).len(), 0, "{events}");
    let log = std::fs::read_to_string(s.f.root.join(".aida/advisor-activity.jsonl")).unwrap();
    assert!(log.contains("marked drive"), "{log}");
    for text in [&events, &log] {
        assert!(!text.contains("binary source"), "{text}");
    }
    assert_eq!(s.merges(), 0, "the change stays open");
}

#[cfg(unix)]
#[test]
fn bug_3061_a_refused_mandate_names_its_reason_once() {
    if let Some(out) = crate::test_env::run_path_isolated_test_output() {
        let lines = bug_3061_paused(&out);
        let note: Vec<_> = lines
            .iter()
            .filter(|l| l.contains("binary source"))
            .collect();
        assert_eq!(note.len(), 1, "{lines:#?}");
        assert!(note[0].contains("binary source evidence for release(v2).bin"));
        assert!(lines[0].starts_with("⏸ TASK-100 is marked drive — auto-merge refused"));
        assert!(lines
            .iter()
            .any(|l| l.contains("`gh pr merge 9731 --squash; aida pull`")));
        return;
    }
    let (s, result) = bug_3061_ship(9731, Some("release(v2).bin"), false, Some(false));
    let err = format!("{:#}", result.expect_err("held"));
    assert!(err.contains("awaiting independent review"), "{err}");
    bug_3061_recorded_nothing(&s);
}

#[cfg(unix)]
#[test]
fn bug_3061_two_supervised_specs_get_two_lines_and_one_note() {
    if let Some(out) = crate::test_env::run_path_isolated_test_output() {
        let lines = bug_3061_paused(&out);
        let marked = lines
            .iter()
            .filter(|l| l.contains("is marked drive"))
            .count();
        let notes = lines.iter().filter(|l| l.contains("binary source")).count();
        assert_eq!((marked, notes), (2, 1), "{lines:#?}");
        return;
    }
    let (s, result) = bug_3061_ship(9732, Some("release(v2).bin"), true, Some(false));
    let err = format!("{:#}", result.expect_err("held"));
    assert!(err.contains("awaiting independent review"), "{err}");
    bug_3061_recorded_nothing(&s);
}

/// A file name of the change can not add a line or a terminal command.
#[cfg(unix)]
#[test]
fn bug_3061_a_file_name_can_not_forge_a_line() {
    let name = "a\n⏸ PR-9735 merged\u{1b}[2J\u{9b}2J.bin";
    if let Some(out) = crate::test_env::run_path_isolated_test_output() {
        let raw = String::from_utf8_lossy(&out.stderr);
        assert!(!raw.contains("\u{1b}[2J"), "{raw:?}");
        assert!(!raw.contains('\u{9b}'), "{raw:?}");
        let lines = bug_3061_paused(&out);
        assert!(!lines.iter().any(|l| l.starts_with("⏸ PR-9735 merged")));
        let note = lines.iter().filter(|l| l.contains("binary source"));
        let note: Vec<_> = note.collect();
        assert_eq!(note.len(), 1, "{lines:#?}");
        assert!(note[0].contains("PR-9735 merged.bin"), "{lines:#?}");
        return;
    }
    let (s, result) = bug_3061_ship(9735, Some(name), false, Some(false));
    let err = format!("{:#}", result.expect_err("held"));
    assert!(err.contains("awaiting independent review"), "{err}");
    bug_3061_recorded_nothing(&s);
}

#[cfg(unix)]
#[test]
fn bug_3061_without_a_mandate_the_hold_text_is_unchanged() {
    if let Some(out) = crate::test_env::run_path_isolated_test_output() {
        let expected = [
            "⏸ TASK-100 is marked drive — auto-merge refused; merge requires human/advisor review",
            "⏸ PR-9733 left OPEN — mergeable, awaiting human/advisor review. Once reviewed, \
             merge it explicitly: `gh pr merge 9733 --squash; aida pull`.",
        ];
        assert_eq!(bug_3061_paused(&out), expected);
        return;
    }
    let (s, result) = bug_3061_ship(9733, None, false, None);
    let err = format!("{:#}", result.expect_err("held"));
    assert!(err.contains("awaiting independent review"), "{err}");
    assert_eq!(s.merges(), 0);
}

/// Control: a mandate that covers the change merges; the hold is not reached.
#[cfg(unix)]
#[test]
fn bug_3061_a_covering_mandate_never_reaches_the_hold() {
    if let Some(out) = crate::test_env::run_path_isolated_test_output() {
        assert!(bug_3061_paused(&out).is_empty(), "{out:?}");
        return;
    }
    let (s, result) = bug_3061_ship(9734, None, false, Some(true));
    let calls = std::fs::read_to_string(&s.calls).unwrap_or_default();
    result.unwrap_or_else(|e| panic!("{e:#}\ngh calls:\n{calls}"));
    assert_eq!(s.merges(), 1);
}
