//! `aida host` clap types, owned by `host_halt.rs`. trace:STORY-3537 | ai:claude

/// Show whether agent launches on this host are halted by a shared-store record.
#[derive(clap::Parser, Debug)]
#[clap(name = "host")]
pub(crate) struct HostArgs {
    #[clap(subcommand)]
    pub(crate) inner: HostCommand,
}

#[derive(clap::Subcommand, Debug, Clone)]
pub(crate) enum HostCommand {
    /// Show whether agent launches on this host are halted.
    Status {
        /// Exit 0 when launches may run, and 38 when they are refused.
        #[clap(long)]
        check: bool,
    },
}
