// trace:TASK-4324 | ai:claude
/// Report what cleanup could free. Removes nothing.
///
/// Lists the worktrees and build folders that `aida worktree gc --apply` could
/// remove and counts the finished sessions `aida session reap` could reap,
/// with the reason each other item is kept. Nothing is removed, released,
/// mailed or fetched.
#[derive(clap::Parser, Debug)]
#[clap(name = "gc")]
pub(crate) struct GcArgs {
    /// Print the report as JSON.
    #[clap(long)]
    pub json: bool,
}
