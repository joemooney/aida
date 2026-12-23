// trace:BUG-2909 | ai:codex
use crate::doctor_root::DoctorFinding;
use crate::mailbox_wake_run::{
    enabled_mail_wake_units, mail_wake_remove_command, mail_wake_restart_command,
    mail_wake_systemctl, SystemctlRun, PROJECT_GONE,
};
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
    let findings = replaced_programs_with(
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

fn replaced_programs_with(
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
            let active = run(&["is-active", &unit]).ok()?;
            if active.stdout.trim() == "failed" {
                return stopped(unit, &mut run);
            }
            if !active.success || active.stdout.trim() != "active" {
                return None;
            }
            let main = run(&["show", "-p", "MainPID", &unit]).ok()?;
            let pid: u32 = main.stdout.trim().strip_prefix("MainPID=")?.parse().ok()?;
            if !main.success || pid == 0 {
                return None;
            }
            let exe = read_exe(pid)?;
            let deleted = exe.as_os_str().as_encoded_bytes().ends_with(b" (deleted)");
            (deleted || live.is_some_and(|path| path != exe)).then(|| DoctorFinding {
                category: crate::codex_mail_health::CATEGORY.into(),
                summary: format!("Mail-wake service {unit} is running a replaced program"),
                action: mail_wake_restart_command(&unit),
                id: unit,
                safe_heal: false,
            })
        })
        .collect()
}

/// An enabled service that systemd gave up on: its project is gone, or it
/// reached its start limit. Nothing else tells the user that it is down.
// trace:BUG-2995 | ai:claude
fn stopped(
    unit: String,
    mut run: impl FnMut(&[&str]) -> anyhow::Result<SystemctlRun>,
) -> Option<DoctorFinding> {
    let shown = run(&["show", "-p", "ExecMainStatus,NRestarts", &unit]).ok()?;
    let value = |key| shown.stdout.lines().find_map(|l| l.strip_prefix(key));
    let status: Option<i32> = value("ExecMainStatus=").and_then(|v| v.parse().ok());
    // At the start limit systemd 255 keeps the last run's `Result=exit-code`,
    // so the number of restarts is what tells.
    let restarts = value("NRestarts=").filter(|n| *n != "0");
    let gone = status == Some(PROJECT_GONE);
    let why = match restarts {
        _ if gone => "stopped because its project folder is gone".into(),
        Some(n) => format!("kept failing and stopped after {n} automatic restarts"),
        None => "failed and is not running".into(),
    };
    Some(DoctorFinding {
        category: crate::codex_mail_health::CATEGORY.into(),
        summary: format!("Mail-wake service {unit} {why}"),
        action: if gone {
            mail_wake_remove_command(&unit)
        } else {
            mail_wake_restart_command(&unit)
        },
        id: unit,
        safe_heal: false,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    // trace:BUG-2995 | ai:claude
    #[test]
    fn bug_2995_doctor_lists_wake_services_that_stopped() {
        // is-active, then what systemd 255 shows for it.
        let units = [
            ("gone", "failed", "NRestarts=2\nExecMainStatus=79\n"),
            ("limit", "failed", "NRestarts=99\nExecMainStatus=1\n"),
            ("other", "failed", "NRestarts=0\nExecMainStatus=203\n"),
            ("stopped", "inactive", "not read"),
        ]
        .map(|(n, active, shown)| (format!("aida-mail-wake-{n}.service"), active, shown));
        let row = |unit: &str| units.iter().find(|u| u.0 == unit).expect("enabled unit");
        let findings = replaced_programs_with(
            None,
            |args| {
                let stdout = match args {
                    ["list-unit-files", ..] => {
                        let on = units.iter().map(|u| format!("{} enabled\n", u.0));
                        on.collect::<String>() + "aida-mail-wake-off.service disabled\n"
                    }
                    ["is-active", unit] => row(unit).1.into(),
                    ["show", "-p", "ExecMainStatus,NRestarts", unit] => row(unit).2.into(),
                    _ => panic!("unexpected systemctl args {args:?}"),
                };
                Ok(SystemctlRun {
                    // `is-active` exits 3 for all of these.
                    success: args[0] != "is-active",
                    stdout,
                    ..SystemctlRun::default()
                })
            },
            |_| unreachable!(),
            Instant::now() + Duration::from_secs(19),
        );
        assert_eq!(
            findings.len(),
            3,
            "the stopped and disabled ones are not listed"
        );
        for (finding, why) in findings.iter().zip([
            "stopped because its project folder is gone",
            "kept failing and stopped after 99 automatic restarts",
            "failed and is not running",
        ]) {
            let unit = &finding.id;
            assert_eq!(finding.summary, format!("Mail-wake service {unit} {why}"));
            assert!(!finding.safe_heal);
        }
        let (gone, remove) = (&findings[0].id, &findings[0].action);
        assert!(remove.starts_with(&format!("systemctl --user disable --now {gone}; rm ")));
        assert!(
            remove.contains(&format!("/systemd/user/{gone};")),
            "{remove}"
        );
        for restart in &findings[1..] {
            assert_eq!(restart.action, mail_wake_restart_command(&restart.id));
        }
    }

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
                assert_eq!(calls, ["list-unit-files", "is-active"]);
            }
        }
    }

    #[test]
    fn bug_2909_s2a_doctor_replaced_programs() {
        let unit = r"aida-mail-wake-a\x2db.service";
        let live = Path::new("/live/aida");
        let check = |active: bool, pid: &str, exe: Option<&str>, live: Option<&Path>| {
            replaced_programs_with(
                live,
                |args| {
                    let stdout = match args {
                        ["list-unit-files", ..] => format!(
                            "{unit} enabled\n{unit} enabled\naida-mail-wake-off.service disabled\n"
                        ),
                        ["is-active", name] if *name == unit => {
                            if active { "active" } else { "inactive" }.into()
                        }
                        ["show", "-p", "MainPID", name] if *name == unit && active => {
                            format!("MainPID={pid}\n")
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

        let findings = check(true, "42", Some("/live/aida (deleted)"), None);
        assert_eq!(findings.len(), 1);
        assert!(findings[0].summary.contains(unit));
        assert_eq!(
            findings[0].action,
            format!("systemctl --user reset-failed '{unit}'; systemctl --user restart '{unit}'")
        );
        assert!(!findings[0].safe_heal);
        assert_eq!(check(true, "42", Some("/old/aida"), Some(live)).len(), 1);
        assert!(check(true, "42", Some("/live/aida"), Some(live)).is_empty());
        assert!(check(true, "42", None, Some(live)).is_empty());
        assert!(check(true, "0", Some("/old/aida"), Some(live)).is_empty());
        assert!(check(false, "42", Some("/old/aida"), Some(live)).is_empty());
        assert!(replaced_programs_with(
            Some(live),
            |_| anyhow::bail!("no manager"),
            |_| unreachable!(),
            Instant::now() + Duration::from_secs(19),
        )
        .is_empty());
    }
}
