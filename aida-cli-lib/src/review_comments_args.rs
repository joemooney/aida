// trace:STORY-4170 | ai:codex
#[derive(clap::Subcommand, Debug)]
pub enum ReviewCommentsCommand {
    /// Post line comments on a GitHub pull request.
    #[command(
        long_about = "Post line comments on a GitHub pull request (GitHub only for now).\n\nEach comment carries a hidden fingerprint. Only comments from the signed-in account count as duplicates.\n\nExit codes: 0 done, 1 error, 2 invalid input, 42 batch refused, 43 at least one comment refused or unknown. An unknown result means the comment may exist, so do not resend it blindly.\n\nTwo publishes at the same moment can both post.\nAn input declaring external_work_items: [] even though private text was used is not detected.\nThe work-item check sees this machine's configuration and the current title, so work items given by hand, from another machine or from an older title are covered only by external_work_items."
    )]
    Publish {
        /// Read the comments JSON from FILE or use - for stdin.
        #[arg(long, value_name = "FILE")]
        input: std::path::PathBuf,
        /// Show what would happen without posting.
        #[arg(long)]
        dry_run: bool,
        /// Emit the result as JSON.
        #[arg(long)]
        json: bool,
    },
}
