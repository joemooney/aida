// trace:STORY-3321 | ai:codex
use std::io::{self, Write};
use std::path::{Path, PathBuf};

pub(crate) fn path(project_root: &Path, job: &str) -> PathBuf {
    project_root
        .join(".aida/schedule-reports")
        .join(format!("{}.txt", crate::mailbox_store::sanitize_id(job)))
}

pub(crate) fn write(project_root: &Path, job: &str, trip_id: &str, stdout: &str) -> io::Result<()> {
    let target = path(project_root, job);
    let dir = target.parent().expect("report path has a parent");
    std::fs::create_dir_all(dir)?;
    let mut file = tempfile::NamedTempFile::new_in(dir)?;
    writeln!(file, "trip: {trip_id}\n")?;
    let limit = stdout.floor_char_boundary(8 * 1024);
    if stdout.is_empty() {
        writeln!(file, "(the check printed nothing)")?;
    }
    let report = &stdout[..limit];
    file.write_all(report.as_bytes())?;
    if limit < stdout.len() {
        let separator = if report.ends_with('\n') { "" } else { "\n" };
        writeln!(file, "{separator}[cut at 8 KiB]")?;
    }
    file.persist(target)?;
    Ok(())
}

pub(crate) fn note(project_root: &Path, job: &str) -> Option<String> {
    let relative = path(Path::new(""), job);
    project_root.join(&relative).is_file().then(|| {
        format!(
            "Latest report of {job} on {}: {}",
            crate::coordination::hostname(),
            relative.display()
        )
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn story_3321_report_is_cut_private_and_replaced() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let stdout = format!("{}é{}", "x".repeat(8191), "y".repeat(807));
        let target = root.join(".aida/schedule-reports/check_a.txt");
        write(root, "check/a", "first", &stdout).unwrap();
        let first = std::fs::read_to_string(&target).unwrap();
        let expected = format!("trip: first\n\n{}\n[cut at 8 KiB]\n", "x".repeat(8191));
        assert_eq!(first, expected);
        let mode = target.metadata().unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
        write(root, "check/a", "second", "").unwrap();
        let second = std::fs::read_to_string(&target).unwrap();
        assert_eq!(second, "trip: second\n\n(the check printed nothing)\n");
        assert_eq!(target.parent().unwrap().read_dir().unwrap().count(), 1);
    }
}
