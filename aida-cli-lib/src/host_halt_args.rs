//! `aida host` clap types, owned by `host_halt.rs`. trace:STORY-3537 | ai:claude

/// Halt agent launches on a host or on every host, clear a halt, or show
/// whether this host is halted. The halt is stored in the shared store.
#[derive(clap::Parser, Debug)]
#[clap(name = "host")]
pub(crate) struct HostArgs {
    #[clap(subcommand)]
    pub(crate) inner: HostCommand,
}

#[derive(clap::Subcommand, Debug, Clone)]
pub(crate) enum HostCommand {
    /// Refuse every new agent launch on HOST (default: this host), or on every host with --all.
    Halt {
        #[clap(flatten)]
        target: HostTarget,
        /// Why launches are halted; shown in every refusal.
        #[clap(long)]
        reason: String,
    },
    /// Clear the halt on HOST (default: this host), or the fleet halt with --all.
    Clear {
        #[clap(flatten)]
        target: HostTarget,
    },
    /// Show whether agent launches on this host are halted.
    Status {
        /// Exit 0 when launches may run, and 38 when they are refused.
        #[clap(long)]
        check: bool,
    },
}

#[derive(clap::Args, Debug, Clone)]
pub(crate) struct HostTarget {
    /// Host name (default: this host).
    #[clap(value_name = "HOST")]
    pub(crate) host: Option<String>,
    /// Every host (the fleet halt).
    #[clap(long, conflicts_with = "host")]
    pub(crate) all: bool,
}
