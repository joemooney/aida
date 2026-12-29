// BUG-3101 step 1 proof (never committed): what the landing paths decide on a
// GitLab root when a verdict lies under MR-<n> and they look under PR-<n>.
// Each path's decision is driven through the functions it calls, with the
// same bare-number argument it passes. trace:BUG-3101 | ai:claude
use super::*;
use crate::gate::merge_hold_core::{corpus_gate_decision, read_hold, CorpusMergeGate};
use crate::gate::review_verdict as rv;
use crate::gate::{approval, canon::GateSpec, ledger};
use std::path::Path;

const N: u64 = 7;
const SPEC: &str = "STORY-9";
const OTHER: &str = "TASK-5";
const HEAD: &str = "cccccccccccccccccccccccccccccccccccccccc";
const OLD: &str = "dddddddddddddddddddddddddddddddddddddddd";

fn root(provider: &str) -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    let ok = std::process::Command::new("git")
        .args(["init", "-q"])
        .current_dir(dir.path())
        .status()
        .unwrap();
    assert!(ok.success());
    std::fs::create_dir_all(dir.path().join(".aida")).unwrap();
    std::fs::write(
        dir.path().join(".aida/config.toml"),
        format!("[forge]\nprovider = \"{provider}\"\n"),
    )
    .unwrap();
    dir
}

/// One verdict on the ledger under `key` (a change or a spec), indexed by
/// `spec` when given, attested by a human receipt of `who`.
fn put(root: &Path, key: &str, spec: Option<&str>, verdict: &str, sha: &str, who: &str, min: u32) {
    let at = format!("2026-12-01T10:{min:02}:00Z");
    let record = serde_json::json!({
        "verdict": verdict, "reviewed_sha": sha, "recorded_by": who, "recorded_at": at,
        "recorder_attestation": {"sha": sha, "human_at_tty": true,
            "receipt_id": format!("rcpt-{who}-{min}"),
            "identity": [format!("session:{who}"), format!("proc:{min}@t0")]},
    });
    let spec = spec.map(|s| GateSpec::with_key(s, None));
    ledger::record_verdict_at(
        &rv::verdict_path(root, key),
        record.as_object().unwrap(),
        spec.as_ref(),
    )
    .unwrap();
}

/// The refusal's merge hold, as the collector arms it (BUG-3020).
fn arm_hold(root: &Path, spec: Option<&str>) {
    let collected = rv::CollectedVerdict {
        verdict: rv::parse_recorded_verdict(
            &serde_json::json!({"verdict":"request-changes","reviewed_sha":HEAD}).to_string(),
        )
        .unwrap(),
        spec_records: spec.into_iter().map(String::from).collect(),
        collected_from_worktree: true,
    };
    assert!(crate::merge_hold::place_collected_refusal(root, N, &collected).unwrap());
}

/// The authority stores stubbed: every attestation found counts as
/// re-validated, so only the key lookup decides.
fn verified(candidates: &[rv::RecordedVerdict]) -> ShipApprovalPolicy {
    let mut policy = ShipApprovalPolicy {
        reviewed_committed_at: Some("2026-12-01T09:00:00Z".parse().unwrap()),
        ..Default::default()
    };
    for v in candidates {
        if let Some(a) = v.attestation.as_ref() {
            if let Some(k) = a.authority_key(v.recorded_at.as_deref()) {
                policy.verified_authority.insert(k, a.identity.clone());
            }
        }
    }
    policy
}

fn short(s: &str) -> String {
    s.chars().take(150).collect()
}

/// Every path's decision for change `N` with spec hints `ids`.
fn decide(label: &str, root: &Path, ids: &[&str]) -> String {
    let ids: Vec<String> = ids.iter().map(|s| s.to_string()).collect();
    // pr_cmd ~240/~1398, land.rs approval_subject, pr_train approval_pin,
    // pr_ship_batch ~550, mandate_ship ~687: all read with the bare number.
    let candidates = merge_gate_verdict_candidates(&[root], N, &ids, Some(HEAD));
    let policy = verified(&candidates);
    let found: Vec<String> = candidates
        .iter()
        .map(|v| format!("{}@{}", v.raw, &v.reviewed_sha.clone().unwrap_or_default()[..4]))
        .collect();
    let approval = match approval::approval_decision(N, &candidates, Some(HEAD), &policy, None) {
        Ok(approval::HeadDecision::Covered(_)) => "PASS".to_string(),
        Ok(approval::HeadDecision::CarriedOver(..)) => "PASS(carried)".to_string(),
        Ok(approval::HeadDecision::Stale { message, .. }) => format!("REFUSE: {}", short(&message)),
        Err(message) => format!("REFUSE: {}", short(&message)),
    };
    let corpus = match corpus_gate_decision(root, N, &ids, None, || Some(HEAD.to_string()), false)
    {
        Ok(CorpusMergeGate::Clear) => "CLEAR".to_string(),
        Ok(CorpusMergeGate::Refuse { message, .. }) => format!("REFUSE: {}", short(&message)),
        Err(e) => format!("ERROR: {}", short(&format!("{e:#}"))),
    };
    let batch = match crate::gate::pr_ship_batch::review_state(N, &candidates, &policy, HEAD) {
        crate::gate::pr_ship_batch::ReviewAtHead::Approved(w) => format!("Approved({w})"),
        crate::gate::pr_ship_batch::ReviewAtHead::Negative(w) => format!("Negative({w})"),
        crate::gate::pr_ship_batch::ReviewAtHead::Awaiting(w) => {
            format!("Awaiting({})", short(&w.unwrap_or_default()))
        }
    };
    // mandate.rs ship_decision ~1813-1820, the approval half it decides on.
    let mandate = match (
        approval_authority_refusal(&candidates, &policy),
        approval_head_refusal(&candidates, Some(HEAD)),
    ) {
        (Some(r), _) => format!("REFUSE: {}", short(&approval_authority_refusal_message(0, &r))),
        (None, Some(r)) => format!("REFUSE: {}", short(&approval_head_refusal_message(0, &r))),
        (None, None) => "PASS".to_string(),
    };
    let hold = read_hold(root, N).map_or("none".to_string(), |h| format!("HOLD: {}", short(&h)));
    let line = format!(
        "BUG3101 | {label} | found=[{}] | approval={approval} | corpus={corpus} | batch={batch} | mandate={mandate} | hold={hold}",
        found.join(",")
    );
    println!("{line}");
    line
}

fn landing(line: &str) -> bool {
    line.contains("approval=PASS") && line.contains("corpus=CLEAR")
}

// A.1: request-changes at the head only under MR-7; an approval of the same
// spec (i) older, at an earlier head, (ii) at the same head, other reviewer.
#[test]
fn a1_refusal_under_mr_beside_an_approval_of_the_spec() {
    for (provider, change) in [("gitlab", "MR-7"), ("github", "PR-7")] {
        for (case, approved_at) in [("i-older", OLD), ("ii-same-head", HEAD)] {
            for bound in [true, false] {
                let dir = root(provider);
                let r = dir.path();
                put(r, SPEC, Some(SPEC), "approved", approved_at, "rev-a", 0);
                put(r, change, bound.then_some(SPEC), "request-changes", HEAD, "rev-b", 1);
                let label = format!(
                    "A1 {provider} {change} {case} refusal-{}",
                    if bound { "indexed-by-spec" } else { "not-indexed" }
                );
                let line = decide(&format!("{label} no-hold"), r, &[SPEC]);
                arm_hold(r, bound.then_some(SPEC));
                let held = decide(&format!("{label} with-hold"), r, &[SPEC]);
                println!("BUG3101 | {label} | LANDS-without-hold={}", landing(&line));
                assert!(held.contains("hold=HOLD"), "{held}");
            }
        }
    }
}

// A.2: approval at the head only under MR-7; the change has no spec, or is
// partial "(Refs ID)" (its id is not a verdict hint).
#[test]
fn a2_approval_under_mr_only() {
    for (provider, change) in [("gitlab", "MR-7"), ("github", "PR-7")] {
        for (case, spec) in [("no-spec", None), ("refs-only", Some(OTHER))] {
            let dir = root(provider);
            let r = dir.path();
            put(r, change, spec, "approved", HEAD, "rev-a", 0);
            let line = decide(&format!("A2 {provider} {change} {case}"), r, &[]);
            println!("BUG3101 | A2 {provider} {case} | LANDS={}", landing(&line));
        }
    }
}

// A.3: on the GitLab root, MR-7 refused at the head beside a stored PR-7
// approval of an unrelated change (another spec).
#[test]
fn a3_bare_number_takes_the_wrong_changes_review() {
    for ids in [&[][..], &[SPEC][..]] {
        let dir = root("gitlab");
        let r = dir.path();
        put(r, "PR-7", Some(OTHER), "approved", HEAD, "rev-a", 0);
        put(r, "MR-7", Some(SPEC), "request-changes", HEAD, "rev-b", 1);
        let line = decide(&format!("A3 gitlab stray-PR-7 ids={ids:?}"), r, ids);
        println!("BUG3101 | A3 ids={ids:?} | LANDS={}", landing(&line));
        // and the reverse: MR-7 approved, stray PR-7 refusal of another change
        let dir = root("gitlab");
        let r = dir.path();
        put(r, "PR-7", Some(OTHER), "request-changes", HEAD, "rev-b", 0);
        put(r, "MR-7", Some(SPEC), "approved", HEAD, "rev-a", 1);
        decide(&format!("A3 gitlab stray-PR-7-refusal ids={ids:?}"), r, ids);
    }
}

// A.4: under which key the recording paths write on a GitLab root.
#[test]
fn a4_recording_keys_on_gitlab() {
    let dir = root("gitlab");
    let r = dir.path();
    let labels = crate::queue_cmd::standalone_record_labels(r, N, &[]);
    println!("BUG3101 | A4 standalone_record_labels (watch/collector draft) = {labels:?}");
    arm_hold(r, None);
    let hold = crate::gate::merge_hold_core::read_hold_record(r, N).unwrap();
    println!(
        "BUG3101 | A4 collector hold: ledger file under {} ; verdict_ref.key={}",
        ledger::ChangeKey::pr(N).as_key(),
        hold.verdict_ref.unwrap().key
    );
}
