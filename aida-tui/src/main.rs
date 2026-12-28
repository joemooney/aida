// trace:STORY-3962 | ai:codex
use aida_tui::{LauncherOptions, TuiConfig, TuiMode, TuiOptions};
use clap::Parser;

// Keep the arguments and mode selection in step with tui_entry.rs until part B.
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

// trace:STORY-3962 | ai:codex
fn record_forge_call() {
    use std::os::unix::fs::OpenOptionsExt;
    use std::{fs::OpenOptions, io::Write, path::PathBuf, time::SystemTime};
    let env = aida_core::exec_context::Environment::capture();
    let home = env.var("AIDA_HOME").ok().filter(|s| !s.is_empty());
    let Some(home) = home.map(PathBuf::from).or_else(aida_core::home::home_dir) else {
        return;
    };
    let dir = home.join(".aida");
    let _ = std::fs::create_dir_all(&dir);
    let mut options = OpenOptions::new();
    options.create(true).append(true);
    options.custom_flags(libc::O_NOFOLLOW);
    if let Ok(mut log) = options.open(dir.join("forge-calls.log")) {
        let elapsed = SystemTime::UNIX_EPOCH.elapsed().unwrap_or_default();
        let _ = log.write(format!("{} tui\n", elapsed.as_secs()).as_bytes());
    }
}

fn main() {
    let args = TuiArgs::parse();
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
