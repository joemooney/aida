// trace:TASK-4324 | ai:claude
/// Report what worktree cleanup could free. Removes nothing.
///
/// Lists the worktrees and build folders that `aida worktree gc --apply` could
/// remove, with the reason each other item is kept. Sessions are not in this
/// report yet.
#[derive(clap::Parser, Debug)]
#[clap(name = "gc")]
pub(crate) struct GcArgs {
    /// Print the report as JSON.
    #[clap(long)]
    pub json: bool,
}
