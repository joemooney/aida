//! `aida host` clap types, owned by `host_halt.rs`.
// trace:STORY-HOME-909 | ai:claude

/// Halt or resume lane launches on a host (or every host). Launchers check
/// the halt record immediately before each launch and refuse while it holds.
#[derive(clap::Parser, Debug)]
#[clap(name = "host")]
pub(crate) struct HostArgs {
    #[clap(subcommand)]
    pub action: HostAction,
}

#[derive(clap::Subcommand, Debug)]
pub(crate) enum HostAction {
    /// Halt launches on HOST, or on every host with --all.
    Halt {
        /// Host to halt (as `hostname` reports it).
        #[clap(required_unless_present = "all", conflicts_with = "all")]
        host: Option<String>,
        /// Halt every host.
        #[clap(long)]
        all: bool,
        /// Why the host is halted; shown in every refusal.
        #[clap(long, allow_hyphen_values = true)]
        reason: String,
        /// Expire the halt after this long (`90s`, `45m`, `2h`; a bare number is minutes).
        #[clap(long = "for", value_name = "DURATION")]
        for_: Option<String>,
    },
    /// Remove the halt on HOST, or the all-hosts halt with --all.
    Resume {
        /// Host to resume.
        #[clap(required_unless_present = "all", conflicts_with = "all")]
        host: Option<String>,
        /// Remove the all-hosts halt.
        #[clap(long)]
        all: bool,
    },
    /// List halt records. With --check, exit 10 when launches on HOST
    /// (default: this host) are blocked.
    Status {
        /// Exit 0 if HOST (default: this host) may launch, 10 if a halt or bad record blocks it.
        #[clap(long, value_name = "HOST", num_args = 0..=1, default_missing_value = "")]
        check: Option<String>,
    },
}
