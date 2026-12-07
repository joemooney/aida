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

// trace:TASK-4027 | ai:codex
pub(crate) fn automatic_candidates<'a>(
    store: Option<&'a Path>,
    candidates: Vec<u64>,
    mut log: impl std::io::Write + 'a,
) -> impl Iterator<Item = Result<u64>> + 'a {
    candidates
        .into_iter()
        .filter_map(move |pr| match deferred(store, pr, &mut log) {
            Ok(true) => None,
            Ok(false) => Some(Ok(pr)),
            Err(error) => Some(Err(error)),
        })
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
        update_record(&store, &rel, hold.then(|| (subject, Utc::now())))
    })
}

// trace:TASK-4027 | ai:codex
fn update_record(store: &Path, rel: &str, record: Option<(String, DateTime<Utc>)>) -> Result<()> {
    use crate::gate::review_freshness::git;
    use std::os::unix::fs::PermissionsExt;
    let path = store.join(rel);
    let worktree = || match path.symlink_metadata() {
        Ok(meta) if meta.is_file() => Ok(Some((std::fs::read(&path)?, meta.permissions().mode()))),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(None),
        _ => anyhow::bail!("cannot snapshot regular promotion hold {rel}"),
    };
    let index = || git(store, &["ls-files", "--stage", "--", rel]);
    let prior_file = worktree()?;
    let prior_index = index()?;
    let head = git(store, &["rev-parse", "HEAD"])?;
    let source = format!("--source={}", git(store, &["write-tree"])?.trim());

    fs_atomic::write_atomic(&path, serde_json::to_vec(&record)?)?;
    let result = (|| {
        git_ops::add(store, &[rel])?;
        match git_ops::host_git_command(store)
            .args(["diff", "--cached", "--quiet", "--", rel])
            .status()?
            .code()
        {
            Some(0) => Ok(()),
            Some(1) => git_ops::commit_paths(store, "train: update promotion hold", &[rel]),
            _ => anyhow::bail!("cannot compare staged {rel}"),
        }
    })();
    if let Err(error) = result {
        let rollback = (|| -> Result<()> {
            let current_head = git(store, &["rev-parse", "HEAD"])?;
            anyhow::ensure!(current_head == head, "store HEAD moved");
            match &prior_file {
                Some((bytes, mode)) => fs_atomic::write_atomic_mode(&path, bytes, *mode)?,
                None => std::fs::remove_file(&path)?,
            }
            if index()? != prior_index {
                git(store, &["restore", "--staged", &source, "--", rel])?;
            }
            let restored = worktree()? == prior_file && index()? == prior_index;
            anyhow::ensure!(restored, "state differs");
            Ok(())
        })();
        rollback.with_context(|| format!("{error:#}; could not verify rollback of {rel}"))?;
        return Err(error).with_context(|| format!("restored and verified {rel}"));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    // trace:TASK-4027 | ai:codex
    #[test]
    fn task_4027_admission_uses_committed_holds() {
        if let Some(out) = crate::test_env::run_path_isolated_test_output() {
            assert!(String::from_utf8_lossy(&out.stderr).contains(
                "PR #41 deferred: promotion held by advisor-123 since 2026-12-01T19:03:00+00:00"
            ));
            return;
        }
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
        let mut admits = |store, pr| {
            automatic_candidates(store, vec![pr], &mut log)
                .next()
                .transpose()
                .unwrap()
                == Some(pr)
        };
        std::fs::write(&path, br#"["advisor-123","2026-12-01T19:03:00Z"]"#).unwrap();
        assert!(git(&["add", "."]));
        let fail = ["commit", "--author=no-such-user", "-qm", "refused"];
        assert!(!git(&fail));
        assert!(admits(Some(store), 41));
        assert!(git(&["commit", "-qm", "hold"]));
        assert!(!admits(Some(store), 41));
        assert!(admits(Some(store), 42));
        assert!(!crate::landing_policy::LandingPolicy::default().promotion_holds);
        assert!(enabled_store(store).unwrap().is_none());
        assert!(admits(None, 41));
        std::fs::create_dir(store.join(".aida")).unwrap();
        let commit_policy = |enabled| {
            let config = format!(
                "store_path = \".\"\n[forge]\nprovider = \"github\"\n[landing]\npromotion_holds = {enabled}\n"
            );
            std::fs::write(store.join(".aida/config.toml"), config).unwrap();
            assert!(git(&["add", ".aida/config.toml"]));
            assert!(git(&["commit", "-qm", "set promotion hold policy"]));
        };
        commit_policy(false);
        assert!(git(&["remote", "add", "origin", "."]));
        let bin = store.join(".git");
        crate::test_exec::write_executable(&bin.join("gh"), "#!/bin/sh\ncase \"$1 $2 $3\" in\n'pr list --base') printf '41\\tu\\tpr41\\tmain\\n42\\tu\\tpr42\\tmain\\n';;\n'pr list --state') echo '[]';;\n'--version  ') echo 'gh version 2.60.0';;\n*) exit 1;;\nesac\n");
        let search = format!("{}:/usr/bin:/bin", bin.display());
        let env =
            crate::test_env::AmbientGuard::hermetic_and(store, None, &[("PATH", Some(&search))]);
        let pass = || {
            TEST_PROMOTION_ADMISSION.replace(Some(Vec::new()));
            advisor_train_handler().unwrap();
            TEST_PROMOTION_ADMISSION.take().unwrap()
        };
        assert_eq!(pass(), [41, 42], "disabled policy must admit held PR #41");
        commit_policy(true);
        assert_eq!(pass(), [42]);
        std::fs::write(&path, b"null").unwrap();
        assert!(git(&["add", &record_path(41)]));
        assert!(!git(&fail));
        assert!(!admits(Some(store), 41));
        assert!(git(&["commit", "-qm", "release"]));
        assert!(admits(Some(store), 41));
        assert!(String::from_utf8(log).unwrap().contains(
            "PR #41 deferred: promotion held by advisor-123 since 2026-12-01T19:03:00+00:00"
        ));
        assert_eq!(pass(), [41, 42]);
        drop(env);
        let rel = record_path(41);
        std::fs::write(&path, b"staged").unwrap();
        assert!(git(&["add", &rel]));
        std::fs::write(&path, b"unstaged").unwrap();
        assert!(git(&["config", "commit.gpgSign", "true"]));
        assert!(git(&["config", "gpg.program", "/bin/false"]));
        let error = update_record(store, &rel, Some(("test".into(), Utc::now()))).unwrap_err();
        assert!(format!("{error:#}").contains("restored and verified"));
        assert_eq!(std::fs::read(&path).unwrap(), b"unstaged");
        use crate::gate::review_freshness::git as git_read;
        assert_eq!(
            git_read(store, &["show", &format!(":{rel}")]).unwrap(),
            "staged"
        );
        assert!(writer_subject("reviewer", "reviewer-123".into()).is_none());
    }
}
