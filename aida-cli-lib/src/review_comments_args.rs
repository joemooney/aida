// trace:STORY-4170 | ai:codex
#[derive(clap::Subcommand, Debug)]
pub enum ReviewCommentsCommand {
    /// Post line comments on a GitHub pull request or GitLab merge request.
    #[command(
        long_about = "Post line comments on a GitHub pull request or GitLab merge request.\n\nEach comment carries a hidden fingerprint. Only comments from the signed-in account count as duplicates.\n\nExit codes: 0 done, 1 error, 2 invalid input, 42 batch refused, 43 at least one comment refused or unknown. An unknown result means the comment may exist, so do not resend it blindly.\n\nOn GitLab an SSH alias that looks like a host name must not point to another machine. aida names the host of origin to glab. How glab reaches the API of that host is your glab configuration (api_host).\nOn GitLab a comment with a line that starts with / and a letter is refused, because GitLab could run it as a command.\nA dry run does not read the diff, so it can say would_post for a line that the real run refuses.\n\nTwo publishes at the same moment can both post.\nAn input declaring external_work_items: [] even though private text was used is not detected.\nThe work-item check sees this machine's configuration and the current title, so work items given by hand, from another machine or from an older title are covered only by external_work_items."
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
    /// Check workbench comments on a GitHub pull request or GitLab merge request.
    #[command(
        long_about = "Check workbench comments on a GitHub pull request or GitLab merge request. Only comments from the signed-in account count. Deleted comments and comments edited to remove their marker count as absent.\n\nOn GitLab an SSH alias that looks like a host name must not point to another machine. aida names the host of origin to glab. How glab reaches the API of that host is your glab configuration (api_host).\n\nIf publish returned an unknown result and status now says absent, the comment is not there now. You can run publish again with the same input.\n\nExit codes: 0 done (including absent comments), 1 error, 2 invalid arguments."
    )]
    Status {
        /// Pull request or merge request number.
        #[arg(long, value_name = "N", value_parser = clap::value_parser!(u64).range(1..))]
        pr: u64,
        /// Check this fingerprint. Repeat to check several.
        #[arg(long, value_name = "FP")]
        fingerprint: Vec<String>,
        /// Emit the result as JSON.
        #[arg(long)]
        json: bool,
    },
}
