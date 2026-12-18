//! Bounded canonical-store fetch for the train and conditional mandate sync.
// trace:BUG-2750 | ai:codex

use crate::gate::mandate::StoreHeads;
use std::path::Path;
use std::time::{Duration, Instant};

pub(crate) fn pre_pass(root: &Path) {
    if let Err(error) = fetch(root) {
        eprintln!("train: {error}; continuing with cached store");
    }
}

// trace:BUG-2727 | ai:codex
pub(crate) fn fetch(root: &Path) -> anyhow::Result<()> {
    let deadline = Instant::now() + Duration::from_secs(5);
    let root = root.to_owned();
    // The preflight is thread-local. Capture it before spawning the worker.
    let armed = crate::landing_preflight::armed(); // trace:TASK-4367 | ai:codex
    let result = before_deadline(deadline, move || {
        aida_core::git_ops::with_config_read_deadline(Some(deadline), || {
            aida_core::store_locate::detect_distributed_store_from(&root)
                .map_or(Ok(()), |store| refresh(&store, deadline, armed))
        })
    });
    anyhow::ensure!(Instant::now() < deadline, "store refresh timed out");
    result
}

// trace:BUG-2727 | ai:codex
pub(crate) fn heads(store: &Path) -> StoreHeads {
    use aida_core::git_ops;
    let branch = git_ops::current_branch(store).unwrap_or_default();
    let target = format!("refs/remotes/origin/{branch}^{{commit}}");
    let origin = crate::orchestrator_leases::git_output_checked(
        store,
        &["rev-parse", "--verify", "--quiet", &target],
    )
    .ok();
    StoreHeads {
        local: git_ops::head_sha(store).ok(),
        origin,
        branch,
    }
}

// trace:BUG-2727 | ai:codex
pub(crate) fn fast_forward_from_origin(root: &Path) -> Result<StoreHeads, (String, StoreHeads)> {
    use aida_core::git_ops;
    let Some(store) = aida_core::store_locate::detect_distributed_store_from(root) else {
        return Ok(StoreHeads::default());
    };
    let result = (|| {
        if !git_ops::probe_remote(&store, "origin")? {
            return Ok(());
        }
        let branch = git_ops::current_branch(&store)?;
        fetch(root)?;
        aida_core::db::with_store_write_lock(&store, || {
            anyhow::ensure!(
                git_ops::current_branch(&store)? == branch,
                "store branch changed during fetch"
            );
            let target = format!("refs/remotes/origin/{branch}");
            if !git_ops::is_ancestor_with_timeout(&store, &target, "HEAD", Duration::ZERO)? {
                anyhow::ensure!(
                    !git_ops::has_tracked_changes_checked(&store)?,
                    "the store has uncommitted changes"
                );
                git_ops::fast_forward_store(&store, &target)?;
            }
            Ok(())
        })
    })();
    result
        .map(|()| heads(&store))
        .map_err(|error| (format!("{error:#}"), heads(&store)))
}

fn before_deadline(
    deadline: Instant,
    work: impl FnOnce() -> anyhow::Result<()> + Send + 'static,
) -> anyhow::Result<()> {
    let (send, receive) = std::sync::mpsc::channel();
    std::thread::Builder::new().spawn(move || {
        let _ = send.send(work());
    })?;
    receive.recv_timeout(deadline.saturating_duration_since(Instant::now()))?
}

fn refresh(store: &Path, deadline: Instant, armed: bool) -> anyhow::Result<()> {
    anyhow::ensure!(store.join(".git").exists(), "missing store checkout");
    let mut branch = aida_core::git_ops::host_fetch_git_command(store);
    if armed {
        crate::review_watch::forge::clear_routing(&mut branch);
    }
    branch.args(["symbolic-ref", "--quiet", "HEAD"]);
    let head = crate::gate::kernel_deps::output_before(branch, Some(deadline))
        .map_err(|_| anyhow::anyhow!("store refresh timed out"))?;
    anyhow::ensure!(head.status.success(), "store branch unavailable");
    let source = std::str::from_utf8(&head.stdout)?.trim_end_matches('\n');
    let branch = source
        .strip_prefix("refs/heads/")
        .ok_or_else(|| anyhow::anyhow!("unexpected store HEAD"))?;
    let mut cmd = aida_core::git_ops::host_fetch_git_command(store);
    if armed {
        crate::review_watch::forge::clear_routing(&mut cmd);
    }
    aida_core::git_ops::configure_remote_credentials(&mut cmd, store, "origin");
    let destination = format!("refs/remotes/origin/{branch}");
    cmd.args([
        "fetch",
        "--quiet",
        "--no-prune",
        "--no-write-fetch-head",
        "--no-tags",
        "--no-recurse-submodules",
        "--no-auto-maintenance",
        "--refmap=",
        "origin",
        &format!("+{source}:{destination}"),
    ])
    .env("GIT_TERMINAL_PROMPT", "0")
    .stdin(std::process::Stdio::null());
    let remaining = deadline.saturating_duration_since(Instant::now());
    anyhow::ensure!(
        !remaining.is_zero(),
        "store refresh unavailable: store refresh timed out"
    );
    let output = match crate::command_output_with_timeout_capped(cmd, remaining, 64 * 1024) {
        crate::BoundedCommandOutput::Completed(output) => output,
        crate::BoundedCommandOutput::TimedOut => {
            anyhow::bail!("store refresh unavailable: store refresh timed out")
        }
        crate::BoundedCommandOutput::SpawnFailed => anyhow::bail!("store refresh unavailable"),
    };
    anyhow::ensure!(output.status.success(), "store refresh unavailable");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn task_4367_refresh_clears_routing_in_worker() {
        if aida_testkit::test_env::run_path_isolated_test_in_scratch() {
            return;
        }
        use crate::test_git::submodule::git;
        let project = tempfile::tempdir().unwrap();
        let root = project.path();
        let (store, other) = (root.join("store"), root.join("other"));
        std::fs::create_dir(&store).unwrap();
        std::fs::create_dir(&other).unwrap();
        let head = crate::test_git::commit_fixture(&store);
        crate::test_git::commit_fixture(&other);
        git(&other, &["branch", "-m", "other"]);
        git(&store, &["branch", "other"]);
        git(&store, &["remote", "add", "origin", "."]);
        git(
            &other,
            &["remote", "add", "origin", store.to_str().unwrap()],
        );
        std::fs::create_dir(root.join(".aida")).unwrap();
        std::fs::write(root.join(".aida/config.toml"), "store_path = 'store'\n").unwrap();
        crate::landing_preflight::arm_for_test();
        let refs = |repo: &Path| git(repo, &["for-each-ref", "refs/remotes/origin"]);
        {
            let dir = other.join(".git");
            let _env = crate::test_env::AmbientGuard::hermetic_and(
                root,
                None,
                &[("GIT_DIR", dir.to_str())],
            );
            pre_pass(root);
        }
        let tracking = (refs(&store), refs(&other));
        let branch = git(&store, &["branch", "--show-current"]);
        let url = "https://fixture:token@example.test/repo";
        git(&store, &["remote", "set-url", "origin", url]);
        std::fs::write(root.join("git"), r#"#!/bin/sh
    case " $* " in
    *" fetch "*) printf '%s\n' "$GIT_CONFIG_COUNT" "$GIT_CONFIG_KEY_0" "$GIT_CONFIG_KEY_1" "$GIT_CONFIG_KEY_2" > fetch-env
                 export GIT_ALLOW_PROTOCOL= ;;
    esac
    exec /usr/bin/git "$@"
    "#).unwrap();
        std::fs::set_permissions(root.join("git"), std::fs::Permissions::from_mode(0o700)).unwrap();
        let path = format!("{}:/usr/bin:/bin", root.display());
        let _env = crate::test_env::AmbientGuard::hermetic_and(
            root,
            None,
            &[
                ("PATH", Some(&path)),
                ("GIT_CONFIG_COUNT", Some("1")),
                ("GIT_CONFIG_KEY_0", Some("test.injected")),
                ("GIT_CONFIG_VALUE_0", Some("0")),
            ],
        );
        pre_pass(root);
        assert_eq!(
            (tracking, std::fs::read_to_string(store.join("fetch-env")).unwrap()),
            ((format!("{head} commit\trefs/remotes/origin/{branch}"), String::new()),
            "3\nurl.https://example.test/repo.insteadOf\ncredential.https://example.test.helper\ncredential.https://example.test.helper\n".to_owned())
        );
    }

    #[test]
    fn bug2750_blocked_construction_releases_train() {
        let (release, blocked) = std::sync::mpsc::channel::<()>();
        let start = Instant::now();
        let result = before_deadline(start + Duration::from_millis(100), move || {
            blocked.recv_timeout(Duration::from_secs(5))?;
            Ok(())
        });
        assert!(matches!(
            result.unwrap_err().downcast_ref(),
            Some(std::sync::mpsc::RecvTimeoutError::Timeout)
        ));
        assert!(start.elapsed() < Duration::from_secs(2));
        drop(release);
    }

    // trace:BUG-2750.AC1 | trace:BUG-2750.AC2 | ai:codex
    #[test]
    fn bug2750_stalled_store_fetch_has_deadline_and_no_writer_lock() {
        if let Some(out) = crate::test_env::run_path_isolated_test_output() {
            let stderr = String::from_utf8_lossy(&out.stderr);
            let diagnostic = "train: store refresh timed out; continuing with cached store";
            assert_eq!(
                stderr.lines().filter(|line| *line == diagnostic).count(),
                3,
                "{stderr}"
            );
            return;
        }
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        crate::test_git::commit_fixture(root);
        let store = &root.join(".aida-store");
        std::fs::create_dir_all(store.join("objects")).unwrap();
        std::fs::write(store.join("metadata.yaml"), "{}").unwrap();
        std::fs::create_dir(root.join(".aida")).unwrap();
        std::fs::write(
            root.join(".aida/config.toml"),
            "store_path = '.aida-store'\n[forge]\nprovider = \"github\"\n",
        )
        .unwrap();
        let git = |args: &[&str]| {
            assert!(crate::test_git::git_command()
                .current_dir(store)
                .args(args)
                .status()
                .unwrap()
                .success());
        };
        crate::test_git::commit_fixture(store);
        git(&["remote", "add", "origin", "."]);
        let stalled = || {
            let start = Instant::now();
            let error = crate::pr_train::pr_train_handler(&crate::pr_train::TrainOptions {
                prs: &[1],
                all_ready: false,
                dry_run: false,
                local_ci: None,
                max: 1,
                no_pull: true,
            })
            .unwrap_err();
            assert!(
                error
                    .to_string()
                    .contains("could not read origin's default branch"),
                "{error:#}"
            );
            assert!(start.elapsed() < Duration::from_millis(5750));
        };
        std::fs::create_dir(store.join(".aida")).unwrap();
        let shim = root.join("git");
        std::fs::write(&shim, "#!/bin/sh\ncase \" $* \" in *' config --get-regexp '*) if test -f metadata.yaml; then flock -n .aida/store-write.lock touch prep-stalled || exit 1; exec sleep 20; fi;; esac\nexec /usr/bin/git \"$@\"\n").unwrap();
        std::fs::set_permissions(&shim, std::fs::Permissions::from_mode(0o700)).unwrap();
        {
            let path = format!("{}:/usr/bin:/bin", root.display());
            let _env =
                crate::test_env::AmbientGuard::hermetic_and(root, None, &[("PATH", Some(&path))]);
            stalled();
            assert!(store.join("prep-stalled").exists());
        }
        // During command construction the version probe shares the fetch deadline.
        std::fs::write(
            &shim,
            "#!/bin/sh\nif test \"$1\" = --version; then flock -n \"${0%/*}/.aida-store/.aida/store-write.lock\" true || exit 1; touch \"$0.stalled\"; exec sleep 20; fi\nexec /usr/bin/git \"$@\"\n",
        )
        .unwrap();
        {
            let path = format!("{}:/usr/bin:/bin", root.display());
            let _env =
                crate::test_env::AmbientGuard::hermetic_and(root, None, &[("PATH", Some(&path))]);
            let start = Instant::now();
            pre_pass(root);
            assert!(start.elapsed() < Duration::from_millis(5750));
            assert!(root.join("git.stalled").exists());
        }
        pre_pass(root);
        assert!(!std::fs::read_dir(store.join(".git"))
            .unwrap()
            .any(|entry| entry
                .unwrap()
                .file_name()
                .as_encoded_bytes()
                .starts_with(b"aida-store-hooks-")));
        let head = crate::test_git::git_command()
            .current_dir(store)
            .args([
                "rev-list",
                "--left-right",
                "--count",
                "HEAD...refs/remotes/origin/main",
            ])
            .output()
            .unwrap();
        assert!(head.status.success());
        assert_eq!("0\t0", String::from_utf8(head.stdout).unwrap().trim());
        assert!(!store.join(".git/FETCH_HEAD").exists());
        let upload = store.join("upload");
        std::fs::write(&upload, "#!/bin/sh\nflock -n .aida/store-write.lock touch observed-unlocked || exit 1\nexec sleep 20\n").unwrap();
        std::fs::set_permissions(&upload, std::fs::Permissions::from_mode(0o700)).unwrap();
        git(&[
            "config",
            "remote.origin.uploadpack",
            upload.to_str().unwrap(),
        ]);
        let _env = crate::test_env::AmbientGuard::hermetic(root, None);
        stalled();
        assert!(store.join("observed-unlocked").exists());
    }
}
