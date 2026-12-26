//! `aida vendor` clap types, owned by `vendor_run.rs`.
// trace:STORY-3966 | ai:claude

/// Model vendors for programs: list them, check one, run one under limits.
#[derive(clap::Parser, Debug)]
#[clap(name = "vendor")]
pub(crate) struct VendorArgs {
    #[clap(subcommand)]
    pub inner: VendorCommand,
}

#[derive(clap::Subcommand, Debug)]
pub(crate) enum VendorCommand {
    /// The vendors and the limits of `run`, as JSON; checks nothing here
    ///
    /// With --format json or --json: schema (1), vendors.
    /// Each vendor has vendor, name, has_sign_in_check and limits
    /// (deadline_ms, stdout_max, stderr_max).
    ///
    /// Default, human and toon: schema, vendors, limits. Each vendor: vendor (the value for a
    /// request), name, efforts, sandboxed, confinement_verified, may_post,
    /// sign_in_checked, sign_in (how to sign in), install. Whether a vendor is
    /// installed or signed in is a question for `check`.
    #[clap(verbatim_doc_comment)]
    List {
        // trace:BUG-2967 | ai:codex
        /// Use the discovery schema with per-vendor limits and sign-in capability.
        #[clap(long)]
        json: bool,
    },
    /// Whether VENDOR can run here: its program, its sandbox, its sign-in
    ///
    /// Answer, exactly one object unless the check was cancelled (as `run`):
    ///   --format json or --json: schema (1), vendor, can_run, program, sandbox, sign_in, reason
    ///   Default, human and toon: schema, ready, vendor, program, sandbox, sign_in, elapsed_ms
    ///   program: state (ok, failed, not_checked), path, detail
    ///            JSON adds program_lossy: true inside program if path decoding replaced bytes.
    ///   sandbox: state (ok, failed, not_needed, not_checked), detail
    ///   sign_in: state (signed_in, signed_out, no_answer, unclear,
    ///            not_checked), detail, how (only when signed_out)
    /// The steps run in that order; after a failed one the rest are not_checked.
    /// `can_run` or `ready` means that nothing that was checked stands against a run; only
    /// codex has a sign-in check, and a run can still fail.
    /// Exit code: 0 ready; 10 a failed program or sandbox, or a bad VENDOR or
    /// checkout; 11 signed out; 14 no answer to the sign-in check after about 20 s.
    #[clap(verbatim_doc_comment)]
    Check {
        /// A vendor as `list` names it, or as a request of `run` would.
        vendor: String,
        /// The `checkout` a run would name, an absolute folder: the vendor
        /// program may not lie in it. It is not read.
        #[clap(long)]
        checkout: Option<std::path::PathBuf>,
        // trace:BUG-2967 | ai:codex
        /// Use the discovery schema with can_run and reason.
        #[clap(long)]
        json: bool,
    },
    // trace:BUG-3001 | ai:codex
    /// Run one prompt: a JSON request on stdin, a JSON answer on stdout
    ///
    /// Request, at most 16 MiB; an unknown field is refused:
    ///   schema (1), vendor, pass (a short label), prompt, deadline_ms
    ///   optional: checkout, stdout_max, stderr_max, model, effort
    /// The vendor is given only `prompt`. It starts in an empty folder and gets no
    /// files, no checkout and no commands that reach the project, so put everything
    /// it needs into the prompt. How strictly a vendor is held to that is in `list`:
    /// sandboxed, confinement_verified.
    /// Limits can only be tightened: at most 900000 ms, counted from the start
    /// of this command, 4194304 bytes of output and 1048576 of error output. A
    /// larger or zero value is refused.
    /// `checkout`, an absolute folder, is not given to the vendor. It names a folder
    /// under review: the vendor program may not lie in it, nor in the repository
    /// this command is started in.
    ///
    /// Answer, exactly one object unless the run was cancelled:
    ///   schema, outcome, text, redacted, vendor, program, detail, stream,
    ///   sign_in, elapsed_ms
    /// `redacted` counts the places in `text` where a secret was replaced.
    ///
    /// Outcome and exit code:
    ///   completed     0   the vendor ended normally and its text is whole;
    ///                     it says nothing about what the text claims
    ///   refused      10   bad request, or no safe program or sandbox
    ///   signed_out   11   `sign_in` says how to sign in
    ///   usage_limit  12   the vendor's usage or rate limit is reached
    ///   timed_out    13   the deadline passed
    ///   vendor_error 14   bad exit, too much output, prompt not read whole,
    ///                     processes left behind, or no answer to the
    ///                     sign-in check
    /// Unless codex runs on an API key alone, it is first asked if it is signed in.
    /// That takes about 20 seconds at worst and counts against the deadline;
    /// stderr_max counts for the run, not for this check. The other vendors have no such check: their sign-in failure shows when they
    /// run.
    ///
    /// To cancel, send TERM, INT or HUP, or use a pipe for stdout and close it.
    /// A file, a terminal or a socket is not watched; some runtimes (Node.js)
    /// give a child a socket when asked for a pipe, so send TERM there. The
    /// vendor ends with its descendants, there is no answer, and this command ends
    ///   by that same signal, or
    ///   with exit code 15 when the reader of stdout is gone, or
    ///   by SIGPIPE when it goes away while the answer is being written.
    /// A cancel during the sandbox check before the start (codex, agy) can take
    /// up to 20 seconds. If this command itself is killed hard, the vendor ends
    /// too, but short-lived helpers it started can live on for a moment.
    ///
    /// AIDA_REVIEW_RUNNER_CMD in your environment replaces the vendor: that
    /// program runs WITHOUT the sandbox, and the answer names vendor "custom".
    ///
    /// This protects against mistakes and against what reviewed content tries.
    /// It does not protect against a hostile program of the same user.
    #[clap(verbatim_doc_comment)]
    Run,
}
