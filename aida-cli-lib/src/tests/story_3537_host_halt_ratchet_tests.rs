//! STORY-3537 ratchet: the agent constructor checks the host halt before
//! anything else (rule 1), and every legacy vendor site still in the
//! STORY-2326 ledger names the functions that check it (rule 2).
// trace:STORY-3537 | ai:claude
use super::story_2326_launch_ratchet_tests::{markers, production, LEDGER};
use std::path::Path;

const CHECK: &str = "host_halt::refuse_launch";

/// (2326 ledger file, its marker count when reviewed, the functions in it
/// that build a vendor agent child and must check the halt, why the rest
/// need none). A marker count that moves fails until the row is reviewed.
#[rustfmt::skip]
const HALT_SITES: &[(&str, usize, &[&str], &str)] = &[
    ("aida-cli-lib/src/agent_codex_background.rs", 8, &["build_worker_exec"], "helpers are aida children"),
    ("aida-cli-lib/src/agent_launch.rs", 6, &[], "env writes; a version probe"),
    ("aida-cli-lib/src/bounded_process.rs", 1, &[], "a version probe"),
    ("aida-cli-lib/src/claude_agents.rs", 1, &[], "a vendor query"),
    ("aida-cli-lib/src/codex_tool_env.rs", 2, &[], "a probe; a cfg(test) shell"),
    ("aida-cli-lib/src/compete_cmd.rs", 1, &[], "an env write"),
    ("aida-cli-lib/src/containment/supervisor.rs", 3, &[], "containment probes"),
    ("aida-cli-lib/src/criteria_red_run.rs", 1, &[], "generic helper"),
    ("aida-cli-lib/src/deputy/worker.rs", 3, &[], "generic helper"),
    ("aida-cli-lib/src/init_bootstrap.rs", 1, &[], "generic helper"),
    ("aida-cli-lib/src/init_cmd.rs", 4, &[], "vendor MCP queries"),
    ("aida-cli-lib/src/lane_env.rs", 1, &[], "not a spawn"),
    ("aida-cli-lib/src/review_commands.rs", 1, &[], "a vendor adapter query"),
    ("aida-cli-lib/src/mailbox_wake_run.rs", 1, &[], "mail to a running thread"),
    ("aida-cli-lib/src/mandate_drive.rs", 1, &[], "generic helper"),
    ("aida-cli-lib/src/phase_driver.rs", 4, &["build_phase_driver_advisor_command"], "aida children"),
    ("aida-cli-lib/src/phase_driver_trait.rs", 3, &["build_phase_driver_ci_fix_command"], "aida children"),
    ("aida-cli-lib/src/session/containment.rs", 3, &[], "env exports"),
    ("aida-cli-lib/src/session/headless.rs", 14, &["spawn_claude_headless_resume_granted",
        "spawn_vendor_headless_resume_granted"], "a fork probe"),
    ("aida-cli-lib/src/session/interactive.rs", 24, &["build_contained_resume_command",
        "spawn_claude_resume_with_grant", "build_codex_resume_command",
        "build_claude_resume_exec_command"], "fresh launches use spawn_agent"),
    ("aida-cli-lib/src/shift.rs", 2, &[], "generic helper"),
    ("aida-testkit/src/test_exec.rs", 1, &[], "test support"),
    ("aida-core/src/ai/client.rs", 1, &[], "an AI request, below this crate"),
    ("aida-core/src/proc_identity.rs", 1, &[], "a pre_exec receipt"),
    ("aida-tui/src/actions.rs", 1, &[], "generic helper"),
    ("aida-tui/src/dispatch.rs", 1, &[], "generic helper"),
];

fn source(rel: &str) -> String {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap();
    std::fs::read_to_string(root.join(rel)).unwrap()
}

/// The body of `fn name(` in production `code`, braces matched.
fn body<'a>(code: &'a str, name: &str) -> Option<&'a str> {
    let at = code.find(&format!("fn {name}("))?;
    let open = at + code[at..].find('{')?;
    let mut depth = 0usize;
    for (i, c) in code[open..].char_indices() {
        match c {
            '{' => depth += 1,
            '}' if depth == 1 => return Some(&code[open + 1..open + i]),
            '}' => depth -= 1,
            _ => {}
        }
    }
    None
}

/// Rule 1: `spawn_agent`'s first statement is the halt check.
fn constructor_checks_first(src: &str) -> bool {
    body(&production(src), "spawn_agent")
        .is_some_and(|b| b.trim_start().starts_with(&format!("crate::{CHECK}(")))
}

#[test]
fn story_3537_spawn_agent_checks_the_host_halt_first() {
    let src = source("aida-cli-lib/src/launch/spawn.rs");
    assert!(
        constructor_checks_first(&src),
        "spawn_agent must call {CHECK} first"
    );
    let call = "crate::host_halt::refuse_launch(ctx.host_main().unwrap_or(ctx.cwd()))?;";
    assert!(src.contains(call));
    let removed = src.replacen(call, "", 1);
    let after_return = src
        .replacen(call, "return Ok(Command::new(ctx.program()));\n", 1)
        .replacen(
            "let mut cmd = Command::new(ctx.program());",
            &format!("{call}\nlet mut cmd = Command::new(ctx.program());"),
            1,
        );
    let commented = src.replacen(call, &format!("// {call}"), 1);
    for (name, mutant) in [
        ("removed", removed),
        ("after a return", after_return),
        ("in a comment", commented),
    ] {
        assert!(!constructor_checks_first(&mutant), "mutant passed: {name}");
    }
}

#[test]
fn story_3537_legacy_vendor_sites_check_the_host_halt() {
    let mut expected: Vec<&str> = LEDGER
        .iter()
        .filter(|(_, _, why)| !why.starts_with("not a vendor child"))
        .map(|(file, _, _)| *file)
        .collect();
    expected.sort_unstable();
    let mut listed: Vec<&str> = HALT_SITES.iter().map(|s| s.0).collect();
    listed.sort_unstable();
    assert_eq!(
        listed, expected,
        "every vendor row of the 2326 ledger needs a HALT_SITES row"
    );
    for (file, count, fns, why) in HALT_SITES {
        assert!(!why.is_empty());
        let src = source(file);
        assert_eq!(
            markers(&src),
            *count,
            "{file}: launch markers moved; review its HALT_SITES row"
        );
        let code = production(&src);
        for name in *fns {
            let found = body(&code, name).unwrap_or_else(|| panic!("{file}: no fn {name}"));
            assert!(
                found.contains(CHECK),
                "{file}: {name} builds a vendor child without {CHECK}"
            );
        }
    }
}
