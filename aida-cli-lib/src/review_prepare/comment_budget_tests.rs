// trace:BUG-2960 | ai:codex
use super::{CommentTier::*, *};

fn fixture(
    count: usize,
    full: bool,
    mut message: impl FnMut(usize) -> String,
) -> ReviewPreparationBundle {
    use serde_json::json;
    serde_json::from_value(json!({
        "mode": "range", "batches": [], "playbooks": [],
        "linked_specs": if full { json!([{"spec_id": "BUG-2960", "title": "Review",
            "status": "Open", "acceptance_markdown": "Keep criteria."}]) } else { json!([]) },
        "inventory": {"excluded_files": [], "inventory_sha256": "",
            "reviewable_files": (0..if full { 300 } else { 0 }).map(|i| json!({
                "path": format!("{i}/{}.rs", "dir/".repeat(990)), "kind": "modified",
                "additions": 1, "deletions": 0, "estimated_tokens": 1,
                "playbook_id": "default", "has_trace_comment": false,
            })).collect::<Vec<_>>()},
        "adversarial": {"challenger_unavailable": "authentication required", "refuted": [], "ai_authors": [],
            "unchallenged": (0..count).map(|i| serde_json::json!({
                "path": format!("f{i}{}.rs", "x".repeat(if i == 20 { 200 } else { 0 })),
                "severity": "high", "category": "bug", "message": message(i)
            })).collect::<Vec<_>>()},
        "waivers": {"new_pr_waivers": [{"path": "w.rs", "line": 1, "category": "bug", "reason": "audit me"}],
            "malformed_waivers": if full { json!([{"path": "w.rs", "line": 2,
                "raw_text": "bad marker", "problem": "missing reason"}]) } else { json!([]) } }
    }))
    .unwrap()
}

fn note(total: usize) -> impl Fn(usize) -> String {
    move |kept| {
        let omitted = total - kept;
        format!("\n---\n\ntruncated: {omitted} findings omitted; full report at `report.md`\n")
    }
}

fn checked(pieces: &[ReportPiece], cap: usize) -> (String, String) {
    let main = || pieces.iter().filter(|p| p.tier != Skip);
    let note = note(main().map(|p| p.findings).sum());
    let body = allocate(pieces, cap, &note);
    let floor = if main().map(|p| p.text.len()).sum::<usize>() <= cap {
        main().map(|p| p.text.as_str()).collect()
    } else {
        legacy_cut(main(), cap, &note).0
    };
    let mut remaining = floor.as_str();
    for p in main() {
        let (kept, rest) = remaining.split_at(p.text.len().min(remaining.len()));
        remaining = rest;
        if p.findings > 0 {
            // Exclude the synthetic closer when comparing original finding bytes.
            let len = p
                .text
                .bytes()
                .zip(kept.bytes())
                .take_while(|(a, b)| a == b)
                .count();
            assert!(
                body.contains(&p.text[..len]),
                "missing finding bytes at {cap}"
            );
        }
    }
    assert!(body.len() <= cap);
    (body, floor)
}

// trace:BUG-2960 | ai:codex
#[test]
fn bug_2960_comment_budget_matrix() {
    let bundle = fixture(40, true, |i| {
        let separator = if i == 19 { '\n' } else { 'm' };
        format!("{i:02}{}{separator}{}", "m".repeat(698), "m".repeat(149))
    });
    let mut pieces = report_pieces(&bundle);
    let at = pieces.iter().position(|p| p.tier == Audit).unwrap();
    let audit = pieces[at].text.clone();
    // Synthetic skip pieces at dff1ed75's document position.
    let rows = &bundle.adversarial.as_ref().unwrap().unchallenged[1..];
    let details = rows
        .iter()
        .map(|f| format!("- skip {}\n", code_span(&f.message)));
    let skips = std::iter::once("\n**Skipped (39)**\n\n".into()).chain(details);
    pieces.splice(at..at, skips.map(|text| ReportPiece::new(text, 0, Skip)));
    let note40 = note(40);
    let old_cut = |cap, tier, include| {
        legacy_cut(
            pieces.iter().filter(|p| (p.tier == tier) == include),
            cap,
            &note40,
        )
        .0
    };
    let (body, _) = checked(&pieces, COMMENT_CAP); // Row 1
    assert_eq!(body.matches("- **Unchallenged**").count(), 40);
    for section in [
        audit.as_str(),
        "bad marker",
        "Keep criteria.",
        "**Skipped (39)**",
    ] {
        assert!(body.contains(section));
    }
    assert!((1..39).contains(&body.matches("- skip ").count()));
    let dff = old_cut(COMMENT_CAP - audit.len(), Audit, false);
    assert!(!dff.contains("bad marker") && !dff.contains("Keep criteria."));

    let twentieth = pieces
        .iter()
        .enumerate()
        .filter(|(_, p)| p.findings > 0)
        .nth(19)
        .unwrap()
        .0;
    let bytes: usize = pieces[..=twentieth].iter().map(|p| p.text.len()).sum();
    let c1 = note40(0).len() + 20 + bytes;
    let finding20 = &pieces[twentieth].text;
    for (cap, whole) in [(c1, true), (c1 - 1, false), (c1 + audit.len(), true)] {
        // Rows 2–4
        let (body, floor) = checked(&pieces, cap);
        let left = cap - note40(0).len() - floor.len();
        assert_eq!(floor.contains(finding20), whole);
        assert_eq!(body.contains(&audit), audit.len() <= left);
        assert!(!body.contains("- skip "));
        if cap < c1 + audit.len() {
            // f6e6a3a3 spent higher claims before findings and stopped at the cut.
            let prior: usize = pieces
                .iter()
                .filter(|p| matches!(p.tier, Audit | Waivers | Acceptance))
                .map(|p| p.text.len())
                .sum();
            let r1 = old_cut(cap + 20 - prior, Findings, true);
            let prefix = finding20.lines().nth(2).unwrap();
            assert!(floor.contains(prefix));
            assert!(!r1.contains(if whole { finding20.as_str() } else { prefix }));
        } else {
            assert!(!floor.contains(&audit) && body.contains(&audit));
            assert_eq!(body.matches("- **Unchallenged**").count(), 20);
        }
    }

    let available = COMMENT_CAP - note(0)(0).len();
    for extra in 0..=1 {
        // Rows 5–6
        let text = format!(
            "audit\n```text\n{}\n```\n",
            "a".repeat(available + extra - 19)
        );
        assert_eq!(text.len(), available + extra);
        let pieces = [
            ReportPiece::new(text, 0, Audit),
            ReportPiece::new("inventory\n".repeat(10), 0, Other),
        ];
        let (body, floor) = checked(&pieces, COMMENT_CAP);
        assert_eq!(body.contains(&pieces[0].text), extra == 0);
        assert!(!floor.contains(&pieces[0].text)); // Main and dff1ed75 both used the 20-byte margin.
        assert_eq!(body.len() == COMMENT_CAP, extra == 0);
        super::tests::prose_outside_code(&body);
    }
    let small = fixture(1, false, |_| "small".into()); // Row 8
    let (body, _) = checked(&report_pieces(&small), COMMENT_CAP);
    // SHA-256 of the complete small report rendered by main.
    use sha2::{Digest, Sha256};
    assert_eq!(
        format!("{:x}", Sha256::digest(body.as_bytes())),
        "f2a846299d8d9b53e4bd333a86eb8b2846b1089e185ea7b512b9b9b448a42275"
    );
    assert_eq!(render_bundle_markdown(&small), body);

    let large = fixture(1, false, |_| "é long line\n".repeat(6_000)); // Row 9
    let (body, _) = checked(&report_pieces(&large), COMMENT_CAP);
    assert!(!body.contains("audit me") && body.contains(&note(1)(0)));
    super::tests::prose_outside_code(&body);
}

// trace:BUG-2960 | ai:codex
#[test]
fn bug_2960_comment_budget_preserves_oracle_bytes() {
    for seed in 0..64_u64 {
        let mut state = seed;
        let pieces = report_pieces(&fixture(seed as usize, false, |i| {
            state = state.wrapping_mul(6364136223846793005).wrapping_add(1);
            let lines = "é ~ ```\n".repeat((state >> 32) as usize % 350);
            format!("finding {i}\n{lines}")
        }));
        for cap in (1024..=60 * 1024).step_by(997) {
            checked(&pieces, cap);
        }
    }
}

// trace:BUG-2960 | ai:codex
#[test]
fn bug_2960_skip_identity_matrix_row_7() {
    let mut bundle = fixture(1, false, |_| "same message\n`literal`".into());
    let adv = bundle.adversarial.as_mut().unwrap();
    let original = adv.unchallenged[0].clone();
    for pair in 0..100 {
        let mut first = original.clone();
        first.start_line = Some(pair + 1);
        first.end_line = Some(pair + 1);
        let mut second = first.clone();
        match pair % 4 {
            0 => second.category = "correctness".into(),
            1 => second.severity = "low".into(),
            2 => second.suggestion_code = Some("fix".into()),
            _ => second.end_line = Some(pair + 2),
        }
        adv.skipped_after_stop.extend([first, second]);
    }
    adv.skipped_after_stop
        .push(adv.skipped_after_stop[0].clone());
    adv.unchallenged.extend_from_slice(&adv.skipped_after_stop);
    let pieces = report_pieces(&bundle);
    let (body, _) = checked(&pieces, COMMENT_CAP);
    assert_eq!(body.matches("- skip ").count(), 200, "unique skip identity");
    assert!(body.contains("**Skipped (201) after Challenger dispatch stopped**"));
    assert_eq!(body.matches("(×2)").count(), 1);
    assert!(body.contains(":1–1 [high/correctness]"));
    assert!(body.contains("same message `literal`"));
    assert!(body.contains("audit me"));
}
