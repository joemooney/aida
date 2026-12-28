// trace:STORY-3962 | ai:codex
use aida_cmdkit::stakeholder_role::{
    active_stakeholder_role, stakeholder_action_allowed, stakeholder_action_label,
    stakeholder_refusal, StakeholderAction,
};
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
    options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    if let Ok(mut log) = options.open(dir.join("forge-calls.log")) {
        if !log.metadata().is_ok_and(|m| m.is_file()) {
            return;
        }
        let elapsed = SystemTime::UNIX_EPOCH.elapsed().unwrap_or_default();
        let _ = log.write(format!("{} tui\n", elapsed.as_secs()).as_bytes());
    }
}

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

#[cfg(test)]
#[cfg(target_os = "linux")]
#[test]
fn story_3962_recorder_fifo_without_reader() {
    use std::process::{Command, Stdio};
    use std::time::{Duration, Instant};

    const CHILD: &str = "STORY_3962_RECORDER_CHILD";
    if aida_core::exec_context::Environment::capture()
        .var(CHILD)
        .is_ok()
    {
        record_forge_call();
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let logs = dir.path().join(".aida");
    std::fs::create_dir(&logs).unwrap();
    let fifo = logs.join("forge-calls.log");
    assert!(Command::new("mkfifo")
        .arg(&fifo)
        .stdin(Stdio::null())
        .status()
        .unwrap()
        .success());
    let mut child = Command::new("/proc/self/exe")
        .args(["--exact", "story_3962_recorder_fifo_without_reader"])
        .env(CHILD, "1")
        .env("AIDA_HOME", dir.path())
        .stdin(Stdio::null())
        .spawn()
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(2);
    loop {
        if let Some(status) = child.try_wait().unwrap() {
            assert!(status.success());
            break;
        }
        if Instant::now() >= deadline {
            child.kill().unwrap();
            child.wait().unwrap();
            panic!("recorder blocked on FIFO");
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}
