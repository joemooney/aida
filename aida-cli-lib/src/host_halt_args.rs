//! `aida host` clap types, owned by `host_halt.rs`. trace:STORY-3537 | ai:claude

/// Halt or clear agent launches on this host or every host, or show the halt.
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
    /// Refuse new agent launches on this host, or on every host with --all.
    // trace:STORY-3537 | ai:claude
    Halt {
        /// Halt every host (the fleet halt) instead of this host.
        #[clap(long)]
        all: bool,
        /// Why launches are halted; shown in every refusal.
        #[clap(long)]
        reason: String,
    },
    /// Clear the halt on this host, or the fleet halt with --all.
    Clear {
        /// Clear the fleet halt instead of this host's.
        #[clap(long)]
        all: bool,
    },
}
