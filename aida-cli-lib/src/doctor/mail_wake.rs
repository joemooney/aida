// trace:BUG-2909 | ai:codex
use crate::doctor_root::DoctorFinding;
use crate::mailbox_wake_run::{
    enabled_mail_wake_units, mail_wake_restart_command, mail_wake_systemctl, SystemctlRun,
};
use std::path::{Path, PathBuf};

// Add after heal and exit-status evaluation, including in scheduled checks.
pub(super) fn append_warnings(report: &mut super::DoctorReport) {
    let live = crate::home_dir().and_then(|home| home.join(".local/bin/aida").canonicalize().ok());
    report.findings.extend(replaced_programs_with(
        live.as_deref(),
        mail_wake_systemctl(),
        |pid| std::fs::read_link(format!("/proc/{pid}/exe")).ok(),
    ));
    report.total = report.findings.len();
}

fn replaced_programs_with(
    live: Option<&Path>,
    mut run: impl FnMut(&[&str]) -> anyhow::Result<SystemctlRun>,
    mut read_exe: impl FnMut(u32) -> Option<PathBuf>,
) -> Vec<DoctorFinding> {
    let Ok(units) = enabled_mail_wake_units(&mut run) else {
        return Vec::new();
    };
    units
        .into_iter()
        .filter_map(|unit| {
            let active = run(&["is-active", &unit]).ok()?;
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

#[cfg(test)]
mod tests {
    use super::*;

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
            )
        };

        let findings = check(true, "42", Some("/live/aida (deleted)"), None);
        assert_eq!(findings.len(), 1);
        assert!(findings[0].summary.contains(unit));
        assert_eq!(
            findings[0].action,
            format!("systemctl --user restart '{unit}'")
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
            |_| unreachable!()
        )
        .is_empty());
    }
}
