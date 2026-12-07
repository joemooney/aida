/// Preview reclaimable worktree and session data.
#[derive(clap::Parser, Debug)]
#[clap(name = "gc")]
pub(crate) struct GcArgs {
    /// Emit the dry-run report as JSON.
    #[clap(long)]
    pub json: bool,
}
