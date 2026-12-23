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
    let mut run = |args: &[&str]| run(args, Some(&mut || Instant::now() < deadline));
    let mut failed = Vec::new();
    let mut findings = replaced_programs_with(
        live.as_deref(),
        &mut run,
        |pid| std::fs::read_link(format!("/proc/{pid}/exe")).ok(),
        deadline,
        &mut failed,
    );
    let mut incomplete = Instant::now() >= deadline;
    if incomplete {
        findings.clear();
    } else {
        // Only now, so that slow details cannot cost a finding from above.
        findings.extend(
            failed
                .into_iter()
                .filter_map(|unit| stopped(unit, &mut run)),
        );
        incomplete = Instant::now() >= deadline;
    }
    if incomplete {
        let _ = writeln!(notes, "Mail-wake check was incomplete (time limit).");
    }
    report.findings.extend(findings);
    report.total = report.findings.len();
}

/// Active services that run a replaced program. Adds the failed ones to
/// `failed`.
fn replaced_programs_with(
    live: Option<&Path>,
    mut run: impl FnMut(&[&str]) -> anyhow::Result<SystemctlRun>,
    mut read_exe: impl FnMut(u32) -> Option<PathBuf>,
    deadline: Instant,
    failed: &mut Vec<String>,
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
                failed.push(unit);
                return None;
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
/// reached its start limit. Nothing else tells the user that it is down, so
/// it is listed even when its details cannot be read.
// trace:BUG-2995 | ai:claude
fn stopped(
    unit: String,
    mut run: impl FnMut(&[&str]) -> anyhow::Result<SystemctlRun>,
) -> Option<DoctorFinding> {
    const DETAILS: &str = "ActiveState,ExecMainStatus,NRestarts,FragmentPath";
    let shown = run(&["show", "-p", DETAILS, &unit])
        .ok()
        .filter(|done| done.success)
        .map(|done| done.stdout)
        .unwrap_or_default();
    let value = |key| shown.lines().find_map(|l| l.strip_prefix(key));
    // It was started again since the scan.
    if value("ActiveState=").is_some_and(|state| state != "failed") {
        return None;
    }
    let status: Option<i32> = value("ExecMainStatus=").and_then(|v| v.parse().ok());
    // At the start limit systemd 255 keeps the last run's `Result=exit-code`,
    // so the number of restarts is what tells.
    let restarts = value("NRestarts=").filter(|n| *n != "0");
    let (why, action) = if status == Some(PROJECT_GONE) {
        let file = Path::new(value("FragmentPath=").unwrap_or_default());
        (
            "stopped because its project is gone".into(),
            mail_wake_remove_command(&unit, file),
        )
    } else {
        let why = match restarts {
            Some(n) => format!("kept failing and stopped after {n} automatic restarts"),
            None => "failed and is not running".into(),
        };
        (why, mail_wake_restart_command(&unit))
    };
    Some(DoctorFinding {
        category: crate::codex_mail_health::CATEGORY.into(),
        summary: format!("Mail-wake service {unit} {why}"),
        action,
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
        use crate::mailbox_wake_run::UNIT_MARKER;
        let dir = tempfile::tempdir().unwrap();
        let ours = dir.path().join("a unit.service");
        std::fs::write(&ours, format!("# {UNIT_MARKER}\n[Unit]\n")).unwrap();
        let foreign = dir.path().join("foreign.service");
        std::fs::write(&foreign, "[Unit]\n").unwrap();
        let pipe = dir.path().join("pipe.service");
        let made = std::process::Command::new("mkfifo").arg(&pipe).status();
        assert!(made.unwrap().success());
        // is-active, then what systemd 255 shows for it.
        let shown = |status: i32, restarts: i32, file: &Path| {
            let file = file.display();
            Some(format!(
                "NRestarts={restarts}\nExecMainStatus={status}\nFragmentPath={file}\nActiveState=failed\n"
            ))
        };
        let units = [
            ("a-gone", "failed", shown(79, 2, &ours)),
            ("b-gone-foreign", "failed", shown(79, 0, &foreign)),
            ("c-limit", "failed", shown(1, 99, &ours)),
            ("d-other", "failed", shown(203, 0, &ours)),
            ("e-unreadable", "failed", None),
            ("f-gone-pipe", "failed", shown(79, 0, &pipe)),
            ("g-back", "failed", Some("ActiveState=active\n".into())),
            ("h-partial", "failed", Some("ExecMainStatus=79\n".into())),
            ("i-stopped", "inactive", None),
        ]
        .map(|(n, active, shown)| (format!("aida-mail-wake-{n}.service"), active, shown));
        // In a thread, so that a scan that waits on the pipe fails the test.
        let (send, answer) = std::sync::mpsc::channel();
        let scanned = units.clone();
        std::thread::spawn(move || {
            let units = scanned;
            let row = |unit: &str| units.iter().find(|u| u.0 == unit).expect("enabled unit");
            let mut report = super::super::DoctorReport::default();
            let mut notes = Vec::new();
            append_warnings_with(
                &mut report,
                Instant::now() + Duration::from_secs(19),
                |args, _| {
                    let stdout = match args {
                        ["list-unit-files", ..] => {
                            let on = units.iter().map(|u| format!("{} enabled\n", u.0));
                            on.collect::<String>() + "aida-mail-wake-off.service disabled\n"
                        }
                        ["is-active", unit] => row(unit).1.into(),
                        ["show", "-p", "ActiveState,ExecMainStatus,NRestarts,FragmentPath", unit] => {
                            row(unit)
                                .2
                                .clone()
                                .ok_or_else(|| anyhow::anyhow!("no answer from systemctl"))?
                        }
                        _ => panic!("unexpected systemctl args {args:?}"),
                    };
                    Ok(SystemctlRun {
                        // `is-active` exits 3 for all of these.
                        success: args[0] != "is-active"
                            && !args[args.len() - 1].contains("h-partial"),
                        stdout,
                        ..SystemctlRun::default()
                    })
                },
                &mut notes,
            );
            send.send((report.findings, notes))
        });
        let answer = answer.recv_timeout(Duration::from_secs(30));
        let (findings, notes) = answer.expect("a scan that does not wait on a pipe");
        assert!(notes.is_empty());
        let [a, b, c, d, e, f, _, h, _] = units.each_ref().map(|u| u.0.as_str());
        let disable = |unit| format!("systemctl --user disable --now {unit}");
        let remove = format!(
            "{} && rm -- '{}' && systemctl --user daemon-reload",
            disable(a),
            ours.display()
        );
        let gone = "stopped because its project is gone";
        let failed = "failed and is not running";
        let limit = "kept failing and stopped after 99 automatic restarts";
        let expected = [
            (a, gone, remove),
            (b, gone, disable(b)),
            (c, limit, mail_wake_restart_command(c)),
            (d, failed, mail_wake_restart_command(d)),
            (e, failed, mail_wake_restart_command(e)),
            (f, gone, disable(f)),
            (h, failed, mail_wake_restart_command(h)),
        ];
        assert_eq!(findings.len(), expected.len());
        for (finding, (unit, why, action)) in findings.iter().zip(expected) {
            assert_eq!(finding.summary, format!("Mail-wake service {unit} {why}"));
            assert_eq!(finding.action, action);
            assert!(!finding.safe_heal);
        }
    }

    /// A failed service whose details take too long hides neither itself nor
    /// the warning about a replaced program.
    // trace:BUG-2995 | ai:claude
    #[test]
    #[cfg(unix)]
    fn bug_2995_the_time_limit_keeps_what_was_found() {
        // A running program whose file is gone, as after an update.
        let dir = tempfile::tempdir().unwrap();
        let program = dir.path().join("program");
        let mut child = std::process::Command::new("/bin/sh")
            // The shell: `sleep` can be a binary that goes by its own name.
            .args(["-c", r#"cp /bin/sh "$0" && exec "$0" -c 'read -r _'"#])
            .arg(&program)
            .stdin(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        let pid = child.id();
        let exe = format!("/proc/{pid}/exe");
        while !std::fs::read_link(&exe).is_ok_and(|exe| exe.file_name() == program.file_name()) {
            let running = child.try_wait().unwrap().is_none();
            assert!(running, "the copy of /bin/sh did not start as {program:?}");
            std::thread::sleep(Duration::from_millis(5));
        }
        std::fs::remove_file(&program).unwrap();
        let mut report = super::super::DoctorReport::default();
        let mut notes = Vec::new();
        let deadline = Instant::now() + Duration::from_secs(2);
        append_warnings_with(
            &mut report,
            deadline,
            |args, _| {
                let stdout = match args {
                    ["list-unit-files", ..] => {
                        "aida-mail-wake-a.service enabled\naida-mail-wake-b.service enabled\n"
                            .into()
                    }
                    ["is-active", "aida-mail-wake-a.service"] => "failed\n".into(),
                    ["is-active", _] => "active\n".into(),
                    ["show", "-p", "MainPID", _] => format!("MainPID={pid}\n"),
                    _ => {
                        std::thread::sleep(deadline.saturating_duration_since(Instant::now()));
                        anyhow::bail!("timed out")
                    }
                };
                Ok(SystemctlRun {
                    success: stdout != "failed\n",
                    stdout,
                    ..SystemctlRun::default()
                })
            },
            &mut notes,
        );
        child.kill().unwrap();
        child.wait().unwrap();
        assert_eq!(notes, b"Mail-wake check was incomplete (time limit).\n");
        let found: Vec<_> = report.findings.iter().map(|f| f.summary.as_str()).collect();
        assert_eq!(
            found,
            [
                "Mail-wake service aida-mail-wake-b.service is running a replaced program",
                "Mail-wake service aida-mail-wake-a.service failed and is not running",
            ]
        );
        assert_eq!(report.total, 2);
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
                &mut Vec::new(),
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
            &mut Vec::new(),
        )
        .is_empty());
    }
}
