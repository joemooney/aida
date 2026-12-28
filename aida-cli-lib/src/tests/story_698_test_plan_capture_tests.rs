use super::*;
use crate::plan_followups::{read_test_plan_steps, test_plan_saved};
use std::io::{self, BufRead};

// trace:BUG-3009 | ai:codex
#[test]
fn load_error_refuses_capture() {
    assert!(test_plan_saved(Err(anyhow::anyhow!("load failed")), Uuid::nil()).is_err());
}

#[test]
fn missing_spec_refuses_capture() {
    assert!(test_plan_saved(Ok(RequirementsStore::new()), Uuid::nil()).is_err());
}

#[test]
fn only_nonblank_notes_count_as_saved() {
    for (notes, saved) in [("step", true), ("", false), (" \t\n", false)] {
        let mut spec = aida_core::Requirement::new("Test".into(), String::new());
        let id = spec.id;
        let info = spec.implementation_info.get_or_insert_default();
        info.test_coverage_notes = Some(notes.into());
        let mut store = RequirementsStore::new();
        store.add_requirement(spec);
        assert_eq!(test_plan_saved(Ok(store), id).unwrap(), saved);
    }
}

struct FailingReader(&'static [u8]);

impl io::Read for FailingReader {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.fill_buf()?;
        self.0.read(buf)
    }
}

impl io::BufRead for FailingReader {
    fn fill_buf(&mut self) -> io::Result<&[u8]> {
        if self.0.is_empty() {
            return Err(io::Error::other("read failed"));
        }
        Ok(self.0)
    }

    fn consume(&mut self, amount: usize) {
        self.0 = &self.0[amount..];
    }
}

#[test]
fn read_error_discards_partial_steps() {
    assert!(read_test_plan_steps(FailingReader(b"first\nsecond\n")).is_err());
}

#[test]
fn eof_and_blank_line_finish_steps() {
    for input in ["first\nsecond", "first\nsecond\n\nthird"] {
        let lines = read_test_plan_steps(input.as_bytes()).unwrap();
        assert_eq!(lines, ["first", "second"]);
    }
}

#[test]
fn queue_done_rejects_combined_test_plan_flags() {
    let parse = |flags: &[&str]| {
        crate::TEST_CLI.try_parse_from(
            ["aida", "queue", "done", "X"]
                .into_iter()
                .chain(flags.iter().copied()),
        )
    };
    assert!(parse(&["--no-test-plan"]).is_ok());
    assert!(parse(&["--test-plan", "Y"]).is_ok());
    let error = parse(&["--no-test-plan", "--test-plan", "Y"]).unwrap_err();
    assert_eq!(error.kind(), clap::error::ErrorKind::ArgumentConflict);
}

fn steps(v: &[&str]) -> Vec<String> {
    v.iter().map(|s| s.to_string()).collect()
}

#[test]
fn flags_win_and_join_steps_skipping_the_prompt() {
    // Acceptance: `--test-plan STEP` (repeatable) records exactly those
    // steps, joined newline-separated, and never prompts — even at a TTY.
    let d = decide_test_plan_capture(
        &steps(&["cargo test -p aida-cli", "manual: aida queue done"]),
        /* no_test_plan = */ false,
        /* interactive = */ true,
        /* at_tty = */ true,
        /* disabled = */ false,
        /* already_set = */ false,
    );
    assert_eq!(
        d,
        TestPlanCapture::Record("cargo test -p aida-cli\nmanual: aida queue done".to_string())
    );
}

#[test]
fn flag_overrides_an_already_set_value() {
    // A `--test-plan` flag is explicit intent — it overwrites even when
    // notes already exist (the "no flag overrides" carve-out is #6).
    let d = decide_test_plan_capture(
        &steps(&["new step"]),
        false,
        true,
        true,
        false,
        /* already_set = */ true,
    );
    assert_eq!(d, TestPlanCapture::Record("new step".to_string()));
}

#[test]
fn no_test_plan_flag_skips_the_prompt() {
    // Acceptance: `--no-test-plan` skips the interactive prompt and records
    // nothing, leaving any existing value untouched.
    let d = decide_test_plan_capture(
        &[],
        /* no_test_plan = */ true,
        true,
        true,
        false,
        false,
    );
    assert_eq!(d, TestPlanCapture::Skip);
}

#[test]
fn non_interactive_no_flag_is_a_silent_skip() {
    // Acceptance: non-interactive (`--yes`) with no flag ⇒ leave
    // test_coverage_notes untouched and print no prompt.
    let d = decide_test_plan_capture(
        &[],
        false,
        /* interactive = */ false,
        true,
        false,
        false,
    );
    assert_eq!(d, TestPlanCapture::Skip);
}

#[test]
fn no_tty_never_prompts() {
    // A non-TTY interactive invocation (piped stdin) must not block on a
    // prompt that nobody can answer.
    let d = decide_test_plan_capture(&[], false, true, /* at_tty = */ false, false, false);
    assert_eq!(d, TestPlanCapture::Skip);
}

#[test]
fn env_opt_out_skips_the_prompt() {
    // Acceptance: `AIDA_AUTO_TEST_PLAN_CAPTURE=false` disables the capture.
    let d = decide_test_plan_capture(&[], false, true, true, /* disabled = */ true, false);
    assert_eq!(d, TestPlanCapture::Skip);
}

#[test]
fn already_set_leaves_the_value_unchanged_on_the_prompt_path() {
    // Acceptance #6: with a value already captured and no flag override,
    // the interactive path skips (never re-prompts, never clobbers).
    let d = decide_test_plan_capture(&[], false, true, true, false, /* already_set = */ true);
    assert_eq!(d, TestPlanCapture::Skip);
}

#[test]
fn tty_interactive_first_time_prompts() {
    // The one path that reaches the prompt: TTY + interactive + not opted
    // out + nothing captured yet + no flags.
    let d = decide_test_plan_capture(&[], false, true, true, false, false);
    assert_eq!(d, TestPlanCapture::Prompt);
}

#[test]
fn env_disabled_predicate_matches_falsey_values() {
    // Shared env lock for the whole test; prior value restored on drop.
    // trace:BUG-1666 | ai:claude
    let mut env = crate::test_env::EnvVarGuard::unset("AIDA_AUTO_TEST_PLAN_CAPTURE");
    for (val, want) in [
        ("0", true),
        ("false", true),
        ("no", true),
        ("FALSE", true),
        ("1", false),
        ("true", false),
        ("", false),
    ] {
        env.reset(val);
        assert_eq!(
            capture_test_plan_disabled(),
            want,
            "AIDA_AUTO_TEST_PLAN_CAPTURE={val:?}"
        );
    }
}
