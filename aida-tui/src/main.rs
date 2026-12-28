// trace:STORY-3962 | ai:codex
use aida_cmdkit::stakeholder_role::{
    active_stakeholder_role, stakeholder_action_allowed, stakeholder_action_label,
    stakeholder_refusal, StakeholderAction,
};
use aida_tui::{LauncherOptions, TuiConfig, TuiMode, TuiOptions};
use clap::Parser;

// The arguments and mode selection are those `aida tui` had in the core.
#[derive(Parser)]
#[command(name = "aida-tui", version)]
struct TuiArgs {
    /// Scope for the first tab or launcher dashboard
    scope: Option<String>,
    /// Skip crash recovery and discard stale TUI state in PTY-host mode
    #[clap(long)]
    no_recover: bool,
    /// Force launcher mode when using the legacy TUI
    #[clap(long)]
    launcher: bool,
    /// Emit one launcher intent to this descriptor and exit
    #[clap(long, value_name = "FD", hide = true)]
    intent_fd: Option<u32>,
}

// The TUI is not shipped: its GitHub calls are not counted in the call
// budget, so the forge-call callback does nothing. trace:STORY-3962 | ai:claude
fn record_forge_call() {}

fn main() {
    let args = TuiArgs::parse();
    if let Some(role) = active_stakeholder_role() {
        let action = StakeholderAction::Write;
        if !stakeholder_action_allowed(&role, action) {
            let error = stakeholder_refusal(&role, stakeholder_action_label(action));
            eprintln!("aida-tui: {error}");
            std::process::exit(2);
        }
    }
    if let Err(error) = aida_tui::use_sibling_aida() {
        eprintln!("aida-tui: {error}");
        std::process::exit(2);
    }
    let cwd = std::env::current_dir().unwrap_or_else(|_| ".".into());
    let cfg = TuiConfig::load(&cwd);
    let result =
        if !aida_tui::redesign_enabled() && (args.launcher || cfg.mode == TuiMode::Launcher) {
            aida_tui::run_launcher(LauncherOptions {
                scope: args.scope,
                intent_fd: args.intent_fd,
                record_forge_call,
            })
        } else {
            aida_tui::run(TuiOptions {
                scope: args.scope,
                no_recover: args.no_recover,
                record_forge_call,
            })
        };
    if let Err(error) = result {
        eprintln!("aida-tui: {error}");
        std::process::exit(2);
    }
}
