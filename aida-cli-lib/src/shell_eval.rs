//! The dedicated channel for shell code the `aida()` wrapper evals.
//!
//! # The problem
//!
//! A handful of subcommands mutate the CALLING shell — `role enter` / `role
//! end`, `dev activate` / `dev deactivate`, `worktree enter` / `worktree exit`,
//! `session start` / `session end`. A subprocess cannot do that, so they print
//! shell code and the `aida()` wrapper function eval's it.
//!
//! Historically the contract was "stdout IS the shell code": the wrapper eval'd
//! the whole captured stdout. That made ordinary human-facing stdout an eval
//! candidate — when one of these commands failed, its error text was eval'd and
//! the operator saw a burst of `command not found` instead of the real message
//! (BUG-779). The first fix was exit-code discipline: eval only on exit 0. That
//! closes the observed symptom but leaves the *shape* wrong — any success path
//! that prints prose to stdout still leaks it into the eval.
//!
//! # The fix
//!
//! Shell code gets its own channel: a marker-delimited block inside stdout.
//!
//! ```text
//! Entered worktree for TASK-1171          <- ordinary stdout, DISPLAYED
//! #aida:eval:begin
//! cd '/home/joe/ai/aida-task-1171'        <- the payload, EVAL'D
//! export CARGO_TARGET_DIR='…'
//! #aida:eval:end
//! ```
//!
//! The wrapper slices the block out, evals ONLY that, and prints everything
//! else. Human output can never be eval'd again, no matter which path a
//! subcommand takes.
//!
//! # Version skew (the reason this is negotiated, not unconditional)
//!
//! An operator upgrading the binary still has the OLD wrapper sourced in the
//! shell they are standing in — it evals whole stdout and knows nothing about
//! markers. Emitting a marked block unconditionally would, at best, feed it two
//! extra lines; at worst mean a new verb's prose reaches its eval.
//!
//! So the block is **negotiated**, using the capability list the wrapper
//! already exports as `AIDA_SHELL_WRAPPER`:
//!
//! | wrapper | binary | behaviour |
//! |---------|--------|-----------|
//! | old (no `eval-block`) | new | bare payload — byte-identical to today |
//! | new (`eval-block`)    | old | no markers found → display only; update the binary for shell mutations |
//! | new                   | new | marked block: payload eval'd, prose displayed |
//! | none (raw `eval "$(aida …)"`) | new | bare payload — unchanged |
//!
//! Both markers are shell COMMENTS (`#…`), so even a naive whole-stdout eval of
//! a marked payload is inert rather than an error.
// trace:TASK-1171 | ai:claude

use std::sync::atomic::{AtomicUsize, Ordering};

// trace:BUG-3026 | ai:codex
pub(crate) fn prints_shell_code(command: &str, sub: Option<&str>) -> bool {
    matches!(
        (command, sub),
        ("dev", Some("activate" | "deactivate"))
            | ("role", Some("enter" | "end" | "add"))
            | ("session", Some("start" | "end"))
            | ("worktree", Some("enter" | "exit"))
    )
}

/// Opening marker of the eval block. A shell comment, so a legacy
/// whole-stdout eval treats it as a no-op line.
pub(crate) const EVAL_BEGIN: &str = "#aida:eval:begin";

/// Closing marker of the eval block.
pub(crate) const EVAL_END: &str = "#aida:eval:end";

/// The capability token a wrapper advertises in `AIDA_SHELL_WRAPPER` when it
/// knows how to slice the marked block out of stdout.
pub(crate) const EVAL_BLOCK_CAP: &str = "eval-block";

/// The capability token a wrapper advertises when its `init` case branch can
/// consume a marked `cd` block from `aida init <DIR>` (STORY-780). Distinct
/// from `eval-block`: a wrapper may speak the channel for the legacy verbs
/// yet not route `init` through it at all — emitting markers at such a
/// wrapper would print them as inert comment noise.
// trace:STORY-780 | ai:claude
pub(crate) const INIT_CD_CAP: &str = "init-cd";

/// The capability token a wrapper advertises when its `init` case branch reads
/// the `cd` block from the SIDE-CHANNEL FILE named by [`INIT_CD_FILE_ENV`]
/// instead of capturing stdout. Distinct from `init-cd`, and the two are not
/// advertised together: a wrapper speaking this token leaves the child's
/// stdout attached to the terminal, so stdout markers aimed at it would print
/// as inert comment noise and the `cd` would be lost. A binary that predates
/// the file channel sees neither `init-cd` nor a meaningful env var and prints
/// the plain copy-paste hint, which is the correct degradation.
// trace:BUG-b6b1278890774ef993d2ebc327862470-149 | ai:claude
pub(crate) const INIT_CD_FILE_CAP: &str = "init-cd-file";

/// The capability token a wrapper advertises in `AIDA_SHELL_WRAPPER` when its
/// option scoping is safe for zsh (`setopt localoptions` rather than the
/// leaking bare `local -`).
// trace:BUG-2005 | ai:antigravity
pub(crate) const ZSH_LOCALOPTS_CAP: &str = "zsh-localopts";

/// The capability token of a caller that captures stdout and evaluates nothing
/// after a failure: it gets the refusal of a shell-code command on stdout. The
/// `aida()` shell function does not advertise it.
// trace:BUG-3026 | ai:claude
pub(crate) const REFUSAL_ON_STDOUT_CAP: &str = "refusal-on-stdout";

/// Environment variable the wrapper sets on the `aida init` child, naming the
/// private file that receives the marker-delimited `cd` block. Set per
/// invocation (never exported into the shell), so the child's stdout stays its
/// own: an interactive init renders human output and shows its prompts live
/// instead of being buffered inside a command substitution.
// trace:BUG-b6b1278890774ef993d2ebc327862470-149 | ai:claude
pub(crate) const INIT_CD_FILE_ENV: &str = "AIDA_INIT_CD_FILE";

/// The side-channel path the wrapper handed THIS process, captured once by
/// [`take_init_cd_file_from_env`]. `None` until captured or when unset.
// trace:BUG-1960 | ai:claude
static INIT_CD_FILE: std::sync::OnceLock<Option<std::ffi::OsString>> = std::sync::OnceLock::new();

/// Read [`INIT_CD_FILE_ENV`] once and remove it from the process environment,
/// so no process this one spawns (git, forge CLIs, extensions, a nested
/// `aida`) inherits it. A nested `aida init` that saw the outer wrapper's path
/// would overwrite the outer `cd` block with its own. Must run at a
/// single-threaded point (the top of `main_entry`), because mutating the
/// environment while other threads read it is unsound.
// trace:BUG-1960 | ai:claude
pub(crate) fn take_init_cd_file_from_env() {
    let value = std::env::var_os(INIT_CD_FILE_ENV);
    if value.is_some() {
        std::env::remove_var(INIT_CD_FILE_ENV);
    }
    let _ = INIT_CD_FILE.set(value);
}

/// The side-channel path captured at process entry, if the wrapper set one.
// trace:BUG-1960 | ai:claude
pub(crate) fn init_cd_file() -> Option<&'static std::ffi::OsStr> {
    INIT_CD_FILE.get().and_then(|v| v.as_deref())
}

/// Write `payload` to the side-channel file at `path` as a marker-delimited
/// block. The wrapper applies the same exactly-one-marker-pair validation to
/// the file that it applies to stdout for the legacy verbs, so a file that was
/// never written, was truncated mid-write, or holds anything outside the
/// markers is never eval'd.
// trace:BUG-b6b1278890774ef993d2ebc327862470-149 | ai:claude
pub(crate) fn write_init_cd_file(path: &std::path::Path, payload: &str) -> std::io::Result<()> {
    std::fs::write(path, format!("{EVAL_BEGIN}\n{payload}\n{EVAL_END}\n"))
}

/// Nesting depth, so an outer emitter that internally calls another one still
/// produces exactly ONE block (a nested pair of markers would end the block
/// early and leak the tail into ordinary stdout).
static DEPTH: AtomicUsize = AtomicUsize::new(0);

/// Whole-token, case-insensitive probe over the comma-separated
/// `AIDA_SHELL_WRAPPER` capability marker. Pure, so the parsing is testable
/// without mutating the process-global env.
// trace:BUG-654 trace:TASK-1160 trace:TASK-1171 | ai:claude
pub(crate) fn marker_has_cap(marker: Option<&str>, cap: &str) -> bool {
    marker
        .map(|caps| caps.split(',').any(|c| c.trim().eq_ignore_ascii_case(cap)))
        .unwrap_or(false)
}

/// Pure decision half of [`wrapper_speaks_eval_block`]: given the caller's
/// `AIDA_SHELL_WRAPPER` value (`None` when no wrapper is installed), does that
/// wrapper know how to read a marked eval block?
// trace:TASK-1171 | ai:claude
pub(crate) fn marker_speaks_eval_block(marker: Option<&str>) -> bool {
    marker_has_cap(marker, EVAL_BLOCK_CAP)
}

/// Pure decision for whether the caller's wrapper advertises `zsh-localopts`.
// trace:BUG-2005 | ai:antigravity
pub(crate) fn marker_speaks_zsh_localopts(marker: Option<&str>) -> bool {
    marker_has_cap(marker, ZSH_LOCALOPTS_CAP)
}

/// Does the wrapper in the CALLER's shell speak the dedicated-channel protocol?
/// `false` for a stale wrapper and for no wrapper at all — both get the bare
/// (unmarked) payload, which is exactly what they have always consumed.
// trace:TASK-1171 | ai:claude
pub(crate) fn wrapper_speaks_eval_block() -> bool {
    caller_has_cap(EVAL_BLOCK_CAP)
}

/// Does the caller advertise `cap` in `AIDA_SHELL_WRAPPER`?
pub(crate) fn caller_has_cap(cap: &str) -> bool {
    marker_has_cap(std::env::var("AIDA_SHELL_WRAPPER").ok().as_deref(), cap)
}

/// Scope guard around a region of stdout that is SHELL CODE, not prose.
///
/// Open one before printing an eval payload and hold it until the last payload
/// line is out; the closing marker is emitted on drop, so an early `return` or
/// `?` inside the region still terminates the block correctly.
///
/// ```ignore
/// let _eval = shell_eval::EvalBlock::open();
/// println!("export AIDA_SESSION_ROLE='{}'", role);
/// ```
// trace:TASK-1171 | ai:claude
pub(crate) struct EvalBlock {
    /// Did THIS guard print the opening marker (outermost + wrapper-capable)?
    emitted: bool,
}

impl EvalBlock {
    /// Open a block. A no-op — bare payload, byte-identical to the legacy
    /// contract — when the caller's wrapper doesn't advertise the capability.
    pub(crate) fn open() -> Self {
        Self::open_with(wrapper_speaks_eval_block())
    }

    /// Testable core: `capable` is the negotiated protocol decision.
    pub(crate) fn open_with(capable: bool) -> Self {
        let outermost = DEPTH.fetch_add(1, Ordering::SeqCst) == 0;
        let emitted = capable && outermost;
        if emitted {
            println!("{EVAL_BEGIN}");
        }
        Self { emitted }
    }
}

impl Drop for EvalBlock {
    fn drop(&mut self) {
        DEPTH.fetch_sub(1, Ordering::SeqCst);
        if self.emitted {
            println!("{EVAL_END}");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bug_3026_shell_commands_match_helper() {
        let (_, cases) = crate::shell_wrapper::SHELL_HELPERS
            .split_once("case \"$_aida_cmd\" in")
            .unwrap();
        let (arm, _) = cases.split_once(')').unwrap();
        let pairs = arm.trim().split('|');
        assert_eq!(pairs.clone().count(), 9);
        for pair in pairs {
            let (command, sub) = pair.trim_matches('"').split_once(' ').unwrap();
            assert!(prints_shell_code(command, Some(sub)), "{pair}");
        }
        assert!(!prints_shell_code("add", None));
        assert!(!prints_shell_code("list", None));
        assert!(!prints_shell_code("role", Some("list")));
        assert!(!prints_shell_code("role", Some("status")));
        assert!(!prints_shell_code("session", Some("leases")));
    }

    #[test]
    fn cap_probe_is_whole_token_and_case_insensitive() {
        assert!(marker_has_cap(
            Some("role,session,eval-block"),
            "eval-block"
        ));
        assert!(marker_has_cap(Some("role, Eval-Block ,dev"), "eval-block"));
        // A substring of another token must never count.
        assert!(!marker_has_cap(Some("role,eval-blockish"), "eval-block"));
        assert!(!marker_has_cap(Some(""), "eval-block"));
        assert!(!marker_has_cap(None, "eval-block"));
    }

    /// The version-skew matrix, on the binary's side of the negotiation.
    #[test]
    fn stale_or_absent_wrapper_gets_the_bare_payload() {
        // Wrapper installed before the dedicated channel existed.
        assert!(!marker_speaks_eval_block(Some(
            "role,session,dev,worktree,worktree-exit,worktree-stale"
        )));
        // No wrapper at all (raw `eval "$(aida …)"`).
        assert!(!marker_speaks_eval_block(None));
        // Current wrapper.
        assert!(marker_speaks_eval_block(Some(
            "role,session,dev,worktree,worktree-exit,worktree-stale,eval-block"
        )));
    }

    /// Markers must be shell comments: a legacy whole-stdout eval of a marked
    /// payload has to be inert, not a syntax error.
    #[test]
    fn markers_are_shell_comments() {
        assert!(EVAL_BEGIN.starts_with('#'));
        assert!(EVAL_END.starts_with('#'));
    }

    /// Nested opens collapse into one block — a second pair of markers would
    /// close the block early and leak the remaining payload into prose.
    #[test]
    fn nested_blocks_emit_a_single_marker_pair() {
        let outer = EvalBlock::open_with(true);
        assert!(outer.emitted, "the outermost guard owns the markers");
        {
            let inner = EvalBlock::open_with(true);
            assert!(!inner.emitted, "a nested guard must stay silent");
        }
        drop(outer);
        assert_eq!(DEPTH.load(Ordering::SeqCst), 0, "depth unwinds on drop");
    }

    /// The side-channel file carries exactly one marker pair around the
    /// payload and nothing else, so the wrapper's strict validation accepts it.
    // trace:BUG-b6b1278890774ef993d2ebc327862470-149 | ai:claude
    #[test]
    fn init_cd_file_holds_exactly_one_marked_block() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("cd-file");
        write_init_cd_file(&path, "cd '/srv/proj'").unwrap();
        let body = std::fs::read_to_string(&path).unwrap();
        assert_eq!(body, format!("{EVAL_BEGIN}\ncd '/srv/proj'\n{EVAL_END}\n"));
        assert_eq!(body.matches(EVAL_BEGIN).count(), 1);
        assert_eq!(body.matches(EVAL_END).count(), 1);
    }

    /// The file channel and the stdout channel are different capabilities and
    /// neither token is a substring match for the other.
    // trace:BUG-b6b1278890774ef993d2ebc327862470-149 | ai:claude
    #[test]
    fn init_cd_file_cap_is_distinct_from_init_cd() {
        assert!(marker_has_cap(
            Some("eval-block,init-cd-file"),
            INIT_CD_FILE_CAP
        ));
        assert!(!marker_has_cap(
            Some("eval-block,init-cd-file"),
            INIT_CD_CAP
        ));
        assert!(!marker_has_cap(
            Some("eval-block,init-cd"),
            INIT_CD_FILE_CAP
        ));
    }
}
