//! `aida review comments` clap types, owned by `review_comments.rs`.
// trace:STORY-4170 | ai:claude

use std::path::PathBuf;

/// Post and read the Review Workbench's line comments on a pull request.
#[derive(clap::Args, Debug)]
pub struct ReviewCommentsArgs {
    #[clap(subcommand)]
    pub cmd: ReviewCommentsCommand,
}

#[derive(clap::Subcommand, Debug)]
pub enum ReviewCommentsCommand {
    /// Post line comments from a JSON file on the pull request it names.
    ///
    /// Each comment carries a hidden fingerprint, so a comment already posted
    /// from this account is skipped. Nothing is posted when the pull request
    /// head is not the input's `head_sha`. Exit codes: 0 done, 1 error, 2 bad
    /// input, 42 batch refused (nothing posted), 43 some comments refused.
    Publish {
        /// The comments file (`aida.review.comments.input/v1`), or `-` for stdin.
        #[clap(long, value_name = "FILE")]
        input: PathBuf,
        /// Report what would be posted, skipped or refused; post nothing.
        #[clap(long)]
        dry_run: bool,
        /// Emit the result as JSON (`aida.review.comments.publish/v1`).
        #[clap(long)]
        json: bool,
    },
}
