// trace:STORY-3321 | ai:codex
use std::io::{self, BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};

pub(crate) fn path(project_root: &Path, job: &str) -> PathBuf {
    project_root
        .join(".aida/schedule-reports")
        .join(format!("{}.txt", crate::schedule_ledger::sanitize(job)))
}

pub(crate) fn write(project_root: &Path, job: &str, trip_id: &str, stdout: &str) -> io::Result<()> {
    let target = path(project_root, job);
    let dir = target.parent().expect("report path has a parent");
    std::fs::create_dir_all(dir)?;
    if !std::fs::symlink_metadata(dir)?.is_dir() {
        return Err(io::Error::other("not a real schedule report directory"));
    }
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

pub(crate) fn note(project_root: &Path, job: &str, trip_id: &str) -> Option<String> {
    let relative = path(Path::new(""), job);
    let target = project_root.join(&relative);
    target.is_file().then_some(())?;
    let file = std::fs::File::open(target).ok()?;
    let mut line = Vec::new();
    BufReader::new(file.take(4096))
        .read_until(b'\n', &mut line)
        .ok()?;
    let stored = std::str::from_utf8(line.strip_prefix(b"trip: ")?.strip_suffix(b"\n")?).ok()?;
    let matches = if stored == trip_id {
        true
    } else {
        let (stored_job, stored_time) = stored.rsplit_once('@')?;
        let (routed_job, routed_time) = trip_id.rsplit_once('@')?;
        stored_job == routed_job
            && chrono::DateTime::parse_from_rfc3339(stored_time).ok()?
                >= chrono::DateTime::parse_from_rfc3339(routed_time).ok()?
    };
    matches.then(|| {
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
    fn story_3321_note_matches_a_later_trip_of_the_same_job() {
        let tmp = tempfile::tempdir().unwrap();
        let job = "team@check";
        write(tmp.path(), job, "team@check@2026-09-11T10:00:00Z", "").unwrap();
        let note_for = |trip| note(tmp.path(), job, trip);
        let latest = note_for("team@check@2026-09-11T10:30:00+01:00").unwrap();
        assert!(latest.starts_with("Latest report of team@check on "));
        assert!(note_for("team@check@2026-09-11T11:00:00Z").is_none());
        assert!(note_for("other@2026-09-11T09:00:00Z").is_none());
        assert!(note_for("team@check").is_none());
    }

    #[test]
    fn story_3321_report_refuses_symlinked_folder() {
        let tmp = tempfile::tempdir().unwrap();
        let other = tempfile::tempdir().unwrap();
        std::fs::create_dir(tmp.path().join(".aida")).unwrap();
        std::os::unix::fs::symlink(other.path(), tmp.path().join(".aida/schedule-reports"))
            .unwrap();
        let existing = other.path().join("check.txt");
        std::fs::write(&existing, b"keep these bytes").unwrap();
        assert!(write(tmp.path(), "check", "new", "finding").is_err());
        assert_eq!(std::fs::read(existing).unwrap(), b"keep these bytes");
        assert_eq!(other.path().read_dir().unwrap().count(), 1);
    }
    #[test]
    fn story_3321_report_keeps_dotted_and_underscored_jobs_distinct() {
        let tmp = tempfile::tempdir().unwrap();
        write(tmp.path(), "check.a", "check.a", "check.a").unwrap();
        write(tmp.path(), "check_a", "check_a", "check_a").unwrap();
        let dir = tmp.path().join(".aida/schedule-reports");
        for job in ["check.a", "check_a"] {
            let text = std::fs::read_to_string(dir.join(format!("{job}.txt"))).unwrap();
            assert_eq!(text, format!("trip: {job}\n\n{job}"));
        }
    }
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
