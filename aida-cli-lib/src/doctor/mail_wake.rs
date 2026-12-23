// trace:BUG-2909 | ai:codex
use crate::doctor_root::DoctorFinding;
use crate::mailbox_wake_run::{
    enabled_mail_wake_units, mail_wake_disable_command, mail_wake_restart_command,
    mail_wake_systemctl, SystemctlRun, PROJECT_GONE,
};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

// Add after heal and exit-status evaluation, including in scheduled checks.
pub(super) fn append_warnings(report: &mut super::DoctorReport) {
    append_warnings_with(
        report,
        Instant::now() + Duration::from_secs(19),
        mail_wake_systemctl(),
        &mut std::io::stderr(),
    );
}

fn append_warnings_with(
    report: &mut super::DoctorReport,
    deadline: Instant,
    mut run: impl FnMut(&[&str], Option<&mut dyn FnMut() -> bool>) -> anyhow::Result<SystemctlRun>,
    notes: &mut dyn std::io::Write,
) {
    let live = crate::home_dir().and_then(|home| home.join(".local/bin/aida").canonicalize().ok());
    let findings = service_warnings_with(
        live.as_deref(),
        |args| run(args, Some(&mut || Instant::now() < deadline)),
        |pid| std::fs::read_link(format!("/proc/{pid}/exe")).ok(),
        deadline,
    );
    if Instant::now() >= deadline {
        let _ = writeln!(notes, "Mail-wake check was incomplete (time limit).");
        return;
    }
    report.findings.extend(findings);
    report.total = report.findings.len();
}

// trace:BUG-2995 | ai:codex
fn service_warnings_with(
    live: Option<&Path>,
    mut run: impl FnMut(&[&str]) -> anyhow::Result<SystemctlRun>,
    mut read_exe: impl FnMut(u32) -> Option<PathBuf>,
    deadline: Instant,
) -> Vec<DoctorFinding> {
    let Ok(units) = enabled_mail_wake_units(&mut run) else {
        return Vec::new();
    };
    units
        .into_iter()
        .take_while(|_| Instant::now() < deadline)
        .filter_map(|unit| {
            let state = run(&[
                "show",
                &unit,
                "--property=LoadState,ActiveState,MainPID,ExecMainStatus,NRestarts",
            ])
            .ok()?;
            if !state.success {
                return None;
            }
            let fields: BTreeMap<_, _> = state
                .stdout
                .lines()
                .filter_map(|line| line.split_once('='))
                .collect();
            if fields.get("LoadState") != Some(&"loaded") {
                return None;
            }
            let active = *fields.get("ActiveState")?;
            let mut action = mail_wake_restart_command(&unit);
            let summary = match active {
                "active" => {
                    let pid: u32 = fields.get("MainPID")?.parse().ok()?;
                    let exe = (pid != 0).then(|| read_exe(pid)).flatten()?;
                    let deleted = exe.as_os_str().as_encoded_bytes().ends_with(b" (deleted)");
                    if !deleted && live.is_none_or(|path| path == exe) {
                        return None;
                    }
                    format!("Mail-wake service {unit} is running a replaced program")
                }
                "failed" | "inactive" => {
                    let mut summary = format!("Mail-wake service {unit} is stopped");
                    // systemd 255 can retain Result=exit-code even after reaching the limit.
                    if let Some(count) = fields.get("NRestarts").and_then(|n| n.parse::<u64>().ok()) {
                        if count > 0 {
                            summary.push_str(&format!(" after {count} automatic restarts"));
                        }
                    }
                    if active == "failed"
                        && fields.get("ExecMainStatus").and_then(|s| s.parse().ok()) == Some(PROJECT_GONE)
                    {
                        summary.push_str(" because its AIDA project is gone");
                        action = format!(
                            "Disable with `{}`. If the project is restored, restart with `{action}`.",
                            mail_wake_disable_command(&unit)
                        );
                    }
                    summary
                }
                _ => return None,
            };
            Some(DoctorFinding {
                category: crate::codex_mail_health::CATEGORY.into(),
                summary,
                action,
                id: unit,
                safe_heal: false,
            })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[cfg(unix)]
    fn bug_2909_s2a_r2_probe_bounds_hanging_systemctl() {
        for listing_hangs in [true, false] {
            let mut report = super::super::DoctorReport::default();
            let base = serde_json::to_value(&report).unwrap();
            let mut notes = Vec::new();
            let mut calls = Vec::new();
            let start = Instant::now();
            append_warnings_with(
                &mut report,
                start + Duration::from_millis(400),
                |args, heartbeat| {
                    calls.push(args[0].to_owned());
                    let script = if !listing_hangs && args[0] == "list-unit-files" {
                        "printf '%s\\n' 'aida-mail-wake-a.service enabled' 'aida-mail-wake-b.service enabled'"
                    } else {
                        "exec sleep 2"
                    };
                    let mut child = std::process::Command::new("/bin/sh");
                    child.args(["-c", script]);
                    crate::mailbox_wake_run::systemctl_capture_command(child, args, heartbeat)
                },
                &mut notes,
            );
            assert!(start.elapsed() < Duration::from_secs(1), "{calls:?}");
            assert_eq!(serde_json::to_value(&report).unwrap(), base);
            assert_eq!(notes, b"Mail-wake check was incomplete (time limit).\n");
            if !listing_hangs {
                assert_eq!(calls, ["list-unit-files", "show"]);
            }
        }
    }

    #[test]
    fn bug_2909_s2a_doctor_replaced_programs() {
        let unit = r"aida-mail-wake-a\x2db.service";
        let live = Path::new("/live/aida");
        let check = |active: &str, pid: &str, exe: Option<&str>, live: Option<&Path>| {
            service_warnings_with(
                live,
                |args| {
                    let stdout = match args {
                        ["list-unit-files", ..] => format!(
                            "{unit} enabled\n{unit} enabled\naida-mail-wake-off.service disabled\n"
                        ),
                        ["show", name, _] if *name == unit => {
                            format!("MainPID={pid}\nLoadState=loaded\nActiveState={active}\n")
                        }
                        _ => panic!("unexpected systemctl args {args:?}"),
                    };
                    Ok(SystemctlRun {
                        success: true,
                        stdout,
                        ..SystemctlRun::default()
                    })
                },
                |pid| {
                    assert_eq!(pid, 42);
                    exe.map(PathBuf::from)
                },
                Instant::now() + Duration::from_secs(19),
            )
        };

        let findings = check("active", "42", Some("/live/aida (deleted)"), None);
        assert_eq!(findings.len(), 1);
        assert!(findings[0].summary.contains(unit));
        assert_eq!(
            findings[0].action,
            format!("systemctl --user reset-failed '{unit}'; systemctl --user restart '{unit}'")
        );
        assert!(!findings[0].safe_heal);
        assert_eq!(
            check("active", "42", Some("/old/aida"), Some(live)).len(),
            1
        );
        assert!(check("active", "42", Some("/live/aida"), Some(live)).is_empty());
        assert!(check("active", "42", None, Some(live)).is_empty());
        assert!(check("active", "0", Some("/old/aida"), Some(live)).is_empty());
        assert!(check("activating", "42", Some("/old/aida"), Some(live)).is_empty());
        assert!(service_warnings_with(
            Some(live),
            |_| anyhow::bail!("no manager"),
            |_| unreachable!(),
            Instant::now() + Duration::from_secs(19),
        )
        .is_empty());
    }
}
