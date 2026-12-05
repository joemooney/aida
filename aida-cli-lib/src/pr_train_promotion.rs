//! Store-backed promotion holds for fresh automatic train admission.
// trace:TASK-4027 | ai:codex
use super::*;
use aida_core::{fs_atomic, git_ops, store_locate};
use chrono::{DateTime, Utc};

fn writer_subject(seat: &str, subject: String) -> Option<String> {
    matches!(seat, "advisor" | "integrator").then_some(subject)
}

pub(crate) fn enabled_store(root: &Path) -> Result<Option<PathBuf>> {
    use crate::landing_policy::{self, Origin};
    let policy = landing_policy::load_checked(root).map_err(anyhow::Error::msg)?;
    if policy.origin("promotion_holds") == Origin::Invalid {
        anyhow::bail!("[landing] promotion_holds must be true or false");
    }
    if !policy.promotion_holds {
        return Ok(None);
    }
    let store = store_locate::detect_distributed_store_from(root)
        .context("promotion hold store unavailable")?;
    anyhow::ensure!(store.join(".git").exists(), "store has no Git checkout");
    Ok(Some(store))
}

fn record_path(pr: u64) -> String {
    format!("promotion-holds/{pr}.json")
}

pub(crate) fn reason(store: Option<&Path>, pr: u64) -> Result<Option<String>> {
    let Some(store) = store else { return Ok(None) };
    let path = record_path(pr);
    let git = |args: &[&str]| {
        let mut cmd = git_ops::host_fetch_git_command(store);
        cmd.env("GIT_NO_REPLACE_OBJECTS", "1")
            .env("GIT_NO_LAZY_FETCH", "1")
            .args(args);
        let out = crate::forge_lookup::deadline_output(cmd, std::process::Command::output)?;
        anyhow::ensure!(out.status.success(), "cannot read committed {path}");
        Ok::<_, anyhow::Error>(out.stdout)
    };
    let entry = git(&["ls-tree", "HEAD", "--", &path])?;
    if entry.is_empty() {
        return Ok(None);
    }
    let oid = std::str::from_utf8(&entry)?
        .strip_prefix("100644 blob ")
        .and_then(|entry| entry.split_once('\t'))
        .map(|(oid, _)| oid)
        .context("promotion hold must be a regular committed record")?;
    let bytes = git(&["cat-file", "blob", oid])?;
    let hold: Option<(String, DateTime<Utc>)> =
        serde_json::from_slice(&bytes).with_context(|| format!("reading committed {path}"))?;
    Ok(hold.map(|(who, at)| format!("promotion held by {who} since {}", at.to_rfc3339())))
}

pub(crate) fn deferred(
    store: Option<&Path>,
    pr: u64,
    mut log: impl std::io::Write,
) -> Result<bool> {
    if let Some(why) = reason(store, pr)? {
        writeln!(log, "auto-train: PR #{pr} deferred: {why}")?;
        return Ok(true);
    }
    Ok(false)
}

pub(crate) fn change(pr: u64, hold: bool) -> Result<()> {
    let root = crate::main_worktree_root_from(&crate::find_project_root()?);
    let store = enabled_store(&root)?.context("[landing] promotion_holds is off")?;
    aida_core::db::with_store_write_lock(&store, || {
        let subject = crate::gate::seat_authority::current_grant(&root)
            .and_then(|g| writer_subject(&g.seat, g.subject))
            .context("a promotion hold requires an advisor or integrator seat grant")?;
        anyhow::ensure!(pr > 0, "expected a positive PR number");
        anyhow::ensure!(
            !git_ops::store_commit_deferred_to_host(&store),
            "store history is read-only"
        );
        let rel = record_path(pr);
        let dir = store.join("promotion-holds");
        std::fs::create_dir_all(&dir)?;
        anyhow::ensure!(
            dir.symlink_metadata()?.is_dir(),
            "promotion-holds must be a directory"
        );
        let record = hold.then(|| (subject, Utc::now()));
        fs_atomic::write_atomic(&store.join(&rel), serde_json::to_vec(&record)?)?;
        git_ops::add(&store, &[&rel])?;
        let diff = git_ops::host_git_command(&store)
            .args(["diff", "--cached", "--quiet", "--", &rel])
            .status();
        let result = match diff.map(|status| status.code()) {
            Ok(Some(0)) => Ok(()),
            Ok(Some(1)) => git_ops::commit_paths(&store, "train: update promotion hold", &[&rel]),
            _ => Err(anyhow::anyhow!("cannot compare staged {rel}")),
        };
        if result.is_err() {
            let _ = git_ops::host_git_command(&store)
                .args(["restore", "-SW", "--", &rel])
                .status();
        }
        result
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn task_4027_admission_uses_committed_holds() {
        let repo = tempfile::tempdir_in(crate::test_home::test_home()).unwrap();
        let store = repo.path();
        crate::test_git::commit_fixture(store);
        let git = |args: &[&str]| {
            let mut cmd = crate::test_git::git_command();
            cmd.current_dir(store)
                .args(args)
                .status()
                .unwrap()
                .success()
        };
        std::fs::create_dir(store.join("promotion-holds")).unwrap();
        let path = store.join(record_path(41));
        let mut log = Vec::new();
        let mut admits = |store, pr| !deferred(store, pr, &mut log).unwrap();
        std::fs::write(&path, br#"["advisor-123","2026-12-01T19:03:00Z"]"#).unwrap();
        assert!(git(&["add", "."]));
        let fail = ["commit", "--author=no-such-user", "-qm", "refused"];
        assert!(!git(&fail));
        assert!(admits(Some(store), 41));
        assert!(git(&["commit", "-qm", "hold"]));
        assert!(!admits(Some(store), 41));
        assert!(admits(Some(store), 42));
        assert!(!crate::landing_policy::LandingPolicy::default().promotion_holds);
        assert!(admits(None, 41));
        std::fs::write(&path, b"null").unwrap();
        assert!(git(&["add", "."]));
        assert!(!git(&fail));
        assert!(!admits(Some(store), 41));
        assert!(git(&["commit", "-qm", "release"]));
        assert!(admits(Some(store), 41));
        assert!(String::from_utf8(log).unwrap().contains(
            "PR #41 deferred: promotion held by advisor-123 since 2026-12-01T19:03:00+00:00"
        ));
        assert!(writer_subject("reviewer", "reviewer-123".into()).is_none());
    }
}
