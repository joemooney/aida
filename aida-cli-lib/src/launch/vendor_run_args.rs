//! `aida vendor` clap types, owned by `vendor_run.rs`.
// trace:STORY-3966 | ai:claude

/// Run a model vendor under fixed limits, for programs.
#[derive(clap::Parser, Debug)]
#[clap(name = "vendor")]
pub(crate) struct VendorArgs {
    #[clap(subcommand)]
    pub inner: VendorCommand,
}

#[derive(clap::Subcommand, Debug)]
pub(crate) enum VendorCommand {
    /// Run one prompt: a JSON request on stdin, a JSON answer on stdout
    ///
    /// Request, at most 16 MiB; an unknown field is refused:
    ///   schema (1), vendor, pass (a short label), prompt, deadline_ms
    ///   optional: checkout, stdout_max, stderr_max, model, effort
    /// Limits can only be tightened: at most 900000 ms, counted from the start
    /// of this command, 4194304 bytes of output and 1048576 of error output. A
    /// larger or zero value is refused.
    /// The vendor program may not lie in the repository this command is started
    /// in, nor in `checkout`, an absolute folder.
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
    /// That takes up to 20 seconds at worst and counts against the deadline. The
    /// other vendors have no such check: their sign-in failure shows when they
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
