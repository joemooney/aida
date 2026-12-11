//! `aida pr lane` clap types, owned by `pr_lane.rs`. trace:STORY-3530 | ai:claude

#[derive(clap::Args, Debug)]
pub struct LaneArgs {
    /// Pull request (or merge request) number.
    #[arg(value_name = "N")]
    pub n: u64,
    /// Emit the report as JSON.
    #[arg(long)]
    pub json: bool,
}
