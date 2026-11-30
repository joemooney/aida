//! A single-user project with no upstream: `aida add` explains its long ID in
//! one plain sentence (no node-local / upstream jargon), and the next-step
//! commands after `add` and `show` repeat the ID exactly as `Added:` printed
//! it, not a lower-cased stored form.
// trace:TASK-3671 | ai:claude

use crate::help_next::{render_human_add_footer, show_spec_next, spec_next};
use crate::requirements_cli::id_downgrade_notice;
use aida_core::allocation_lineage::Unusable;
use aida_core::Requirement;

const STORED: &str = "task-10d80fb9bdd94e83a14e570a311ac5a5-001";

#[test]
fn no_upstream_notice_has_no_node_or_upstream_jargon() {
    let note = id_downgrade_notice(&Unusable::NoUpstream.to_string());
    let lower = note.to_ascii_lowercase();
    assert!(!lower.contains("node-local"), "{note}");
    assert!(!lower.contains("upstream"), "{note}");
    assert!(note.contains("Long IDs"), "{note}");
}

#[test]
fn other_downgrade_reasons_keep_their_detail() {
    let reason = Unusable::NoBlock("BUG".into()).to_string();
    let note = id_downgrade_notice(&reason);
    assert!(note.contains("Issuing a node-local ID"), "{note}");
    assert!(note.contains("holds no BUG block"), "{note}");
}

fn local_only_spec() -> Requirement {
    let mut req = Requirement::new("Greet by name".into(), String::new());
    req.spec_id = Some(STORED.into());
    req.agreed_id = None;
    req
}

#[test]
fn next_commands_use_the_id_as_added_printed_it() {
    let req = local_only_spec();
    let added =
        aida_core::node_alias::agreed_and_local(req.agreed_id.as_deref(), req.spec_id.as_deref());
    assert_ne!(
        added, STORED,
        "the Added: form differs from the stored form"
    );
    let add_next = spec_next("draft", &req.friendly_id());
    let show_next = show_spec_next("draft", "draft", &req.friendly_id());
    for step in add_next.iter().chain(show_next.iter()) {
        assert!(step.cmd.contains(&added), "{} lacks {added}", step.cmd);
        assert!(!step.cmd.contains(STORED), "{}", step.cmd);
    }
    assert!(!add_next.is_empty() && !show_next.is_empty());
    let footer = render_human_add_footer("draft", &req.friendly_id(), STORED);
    assert!(
        footer.contains(&format!("aida edit {added} --status approved")),
        "{footer}"
    );
    assert!(footer.contains(&format!("// trace:{STORED}")), "{footer}");
}
