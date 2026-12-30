//! Store-free doctor checks. All fixtures live under temporary HOME/project roots.
// trace:TASK-1544 | ai:codex
use super::*;

fn bad_store() -> tempfile::TempDir {
    let tmp = tempfile::tempdir().unwrap();
    std::fs::write(tmp.path().join(".aida-store"), "not a store").unwrap();
    assert!(Storage::new(&tmp.path().join(".aida-store"))
        .load()
        .is_err());
    tmp
}

#[test]
fn performance_injected_inputs_keep_findings_and_audits() {
    let root = bad_store();
    let now = chrono::Utc::now();
    let budgets = [PerformanceBudget {
        cmd: "show".into(),
        budget_ms: 100,
        ceiling_ms: None,
    }];
    let events = [crate::usage::UsageEvent {
        ts: now.to_rfc3339(),
        cmd: "show".into(),
        args_count: 0,
        exit_code: 0,
        duration_ms: 200,
        binary_sha: None,
        role: None,
        scope: None,
        schedule_source: None,
        phases: Vec::new(),
    }];
    let policy = PerformancePolicy::default();
    let lineage = BinaryLineage::unscoped();
    let report = performance_light_report_with(&events, &budgets, &policy, now, &lineage);
    assert_eq!(report.findings.len(), 1);
    assert_eq!(report.total, 1);
    assert_eq!(report.findings[0].category, "performance");
    assert_eq!(report.performance_audits.len(), 1);
    assert_eq!(report.performance_audits[0].denominator, 1);
    assert!(serde_json::to_value(&report)
        .unwrap()
        .get("performance_audits")
        .is_some());
    assert!(root.path().join(".aida-store").is_file());
}

#[test]
fn remote_drift_injected_scanners_merge_and_sort_without_store() {
    let root = bad_store();
    let finding = |id: &str| DoctorFinding {
        category: "remote-drift".into(),
        id: id.into(),
        summary: id.into(),
        action: "inspect".into(),
        safe_heal: false,
    };
    let report = remote_drift_light_report_with(
        root.path(),
        |_| RemoteDriftScan {
            findings: vec![finding("z")],
            ..Default::default()
        },
        |_| vec![finding("a")],
    );
    assert_eq!(report.total, 2);
    assert_eq!(
        report
            .findings
            .iter()
            .map(|f| f.id.as_str())
            .collect::<Vec<_>>(),
        ["a", "z"]
    );
    assert!(report.performance_audits.is_empty());
}

#[test]
fn performance_real_probe_reads_fixture_config_and_home() {
    let root = bad_store();
    std::fs::create_dir_all(root.path().join(".aida")).unwrap();
    std::fs::write(
        root.path().join(".aida/config.toml"),
        "[performance.budgets]\nshow = 100\n",
    )
    .unwrap();
    // The production report reads telemetry through AIDA_HOME. Route through
    // EnvVarGuard so this override serialises against every other test.
    // trace:TASK-1532 | ai:agy
    let _env = crate::test_env::EnvVarGuard::set("AIDA_HOME", root.path());
    let report = performance_light_report(root.path());
    assert_eq!(
        report.total, 1,
        "configured shape without fixture telemetry is unobserved"
    );
    assert_eq!(report.performance_audits.len(), 1);
    assert_eq!(report.performance_audits[0].denominator, 0);
}

// trace:BUG-2672 | ai:codex
#[test]
fn remote_drift_bridge_cadence_rejects_duration_overflow() {
    let parse = crate::maintenance_schedule::parse_duration;
    assert_eq!(parse("30m").unwrap().num_seconds(), 1800);
    assert!(parse("9223372036854775807w").is_err());
}

#[test]
fn remote_drift_real_probe_classifies_fixture_hubs() {
    let root = bad_store();
    let git_at = |dir: &std::path::Path, args: &[&str], epoch: i64| {
        let date = format!("@{epoch} +0000");
        let output = crate::test_git::git_command()
            .args(args)
            .current_dir(dir)
            .env("HOME", root.path())
            .env("GIT_CONFIG_GLOBAL", root.path().join("gitconfig"))
            .env("GIT_AUTHOR_DATE", &date)
            .env("GIT_COMMITTER_DATE", &date)
            .env("GIT_AUTHOR_NAME", "Fixture")
            .env("GIT_AUTHOR_EMAIL", "fixture@example.invalid")
            .env("GIT_COMMITTER_NAME", "Fixture")
            .env("GIT_COMMITTER_EMAIL", "fixture@example.invalid")
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "git {:?}: {}",
            args,
            String::from_utf8_lossy(&output.stderr)
        );
    };
    let now = chrono::Utc::now().timestamp();
    let git = |dir: &std::path::Path, args: &[&str]| git_at(dir, args, now);
    git(root.path(), &["init", "-q", "-b", "main"]);
    let first = root.path().join("first.git");
    let second = root.path().join("second.git");
    git(
        root.path(),
        &["init", "-q", "--bare", first.to_str().unwrap()],
    );
    git(
        root.path(),
        &["init", "-q", "--bare", second.to_str().unwrap()],
    );
    git(
        root.path(),
        &["remote", "add", "origin", first.to_str().unwrap()],
    );
    git(
        root.path(),
        &["remote", "add", "mirror", second.to_str().unwrap()],
    );
    let observer = tempfile::tempdir().unwrap();
    git(observer.path(), &["init", "-q", "-b", "main"]);
    for (name, remote) in [("origin", &first), ("mirror", &second)] {
        git(
            observer.path(),
            &["remote", "add", name, remote.to_str().unwrap()],
        );
    }
    // The machine-local layer decides whether a bridge will close the gap.
    let aida_home = tempfile::tempdir().unwrap();
    let _home = crate::test_env::EnvVarGuard::set("AIDA_HOME", aida_home.path());
    std::fs::create_dir(aida_home.path().join(".aida")).unwrap();
    let layer = aida_home
        .path()
        .join(".aida")
        .join(crate::store_local::LOCAL_LAYER_FILE);
    let clone_key = crate::store_local::clone_key(observer.path());
    let set_layer = |body: &str| std::fs::write(&layer, body).unwrap();
    let set_bridge = |enabled: bool| {
        set_layer(&format!(
            "[repo.{}]\nbridge = {enabled}\nbridge_every = \"1h\"\n",
            aida_core::toml_quote::toml_key(&clone_key)
        ))
    };
    let report = || remote_drift_light_report(observer.path());
    let publish = |remote, branch| {
        git(
            root.path(),
            &["push", "-q", remote, &format!("HEAD:refs/heads/{branch}")],
        );
    };

    git(root.path(), &["commit", "--allow-empty", "-qm", "base"]);
    git(root.path(), &["branch", "base"]);
    for remote in ["origin", "mirror"] {
        publish(remote, "main");
        publish(remote, "aida-store");
    }
    let equal = report();
    assert_eq!(equal.total, 0);
    assert_eq!(equal.remote_drift_info.len(), 2);
    assert!(equal
        .remote_drift_info
        .iter()
        .all(|info| info.contains("in-sync")));

    // The observer has never fetched either branch. One old missing commit
    // must determine the age even when the newer tip was committed just now.
    git_at(
        root.path(),
        &["commit", "--allow-empty", "-qm", "lag"],
        now - 20 * 60,
    );
    git(root.path(), &["commit", "--allow-empty", "-qm", "recent"]);
    publish("origin", "aida-store");
    // Without a running bridge nothing will close recent lag, so it is a
    // finding at once: the layer absent, unreadable or `bridge = false`.
    // trace:BUG-2672 | ai:claude
    let assert_reported_now = |case: &str| {
        let unbridged = report();
        assert_eq!(
            unbridged.total, 1,
            "{case}: {:?}",
            unbridged.remote_drift_info
        );
        assert_eq!(
            unbridged.findings[0].id, "remote-drift-aida-store",
            "{case}"
        );
        assert!(
            unbridged.findings[0]
                .summary
                .contains("mirror is 2 commit(s) behind origin"),
            "{case}: {}",
            unbridged.findings[0].summary
        );
        assert!(
            !unbridged
                .remote_drift_info
                .iter()
                .any(|info| info.contains("wait for the bridge")),
            "{case}"
        );
    };
    assert_reported_now("absent layer");
    set_bridge(false);
    assert_reported_now("bridge disabled");
    set_layer("[repo.\"unterminated\nbridge = true\n");
    assert_reported_now("unreadable layer");
    std::fs::remove_file(&layer).unwrap();
    std::fs::create_dir(&layer).unwrap();
    assert_reported_now("layer is a directory");
    std::fs::remove_dir(&layer).unwrap();
    set_bridge(true);
    let recent = report();
    assert_eq!(recent.total, 0);
    assert!(recent.remote_drift_info.iter().any(|info| {
        info.contains("mirror is 2 commit(s) behind origin") && info.contains("wait for the bridge")
    }));
    assert!(!observer.path().join(".git/FETCH_HEAD").exists());
    assert!(!observer.path().join(".git/refs/remotes").exists());

    std::fs::create_dir(observer.path().join(".aida")).unwrap();
    let config_path = observer.path().join(".aida/config.toml");
    let set_window = |minutes| {
        std::fs::write(
            &config_path,
            format!("[doctor.remote_drift]\nstore_lag_minutes = {minutes} # minutes\n"),
        )
        .unwrap();
    };
    set_window(15);
    let stale = report();
    assert_eq!(stale.total, 1);
    let finding = &stale.findings[0];
    assert_eq!(finding.id, "remote-drift-aida-store");
    assert!(
        finding.summary.contains("2 commit(s) behind"),
        "{}",
        finding.summary
    );
    assert!(finding.action.contains("aida remote mirror-sync"));
    set_window(120);

    // Fast-forward lag on main earns the same window as the store, while
    // divergence on either branch trips on the first observation.
    publish("origin", "main");
    let main_lag = report();
    assert_eq!(main_lag.total, 0);
    assert!(main_lag.remote_drift_info.iter().any(|info| {
        info.contains("branch `main`")
            && info.contains("mirror is 2 commit(s) behind origin")
            && info.contains("wait for the bridge")
    }));
    git(root.path(), &["checkout", "-q", "base"]);
    git(
        root.path(),
        &["commit", "--allow-empty", "-qm", "other side"],
    );
    publish("mirror", "main");
    let main_only = report();
    assert_eq!(main_only.total, 1);
    assert_eq!(main_only.findings[0].id, "remote-drift-main");
    assert!(main_only.findings[0].summary.contains("diverged"));
    publish("mirror", "aida-store");
    let assert_diverged = |diverged: &DoctorReport| {
        assert_eq!(diverged.total, 2, "{:?}", diverged.findings);
        assert!(diverged.remote_drift_info.is_empty());
        for (finding, id) in diverged
            .findings
            .iter()
            .zip(["remote-drift-aida-store", "remote-drift-main"])
        {
            assert_eq!(finding.id, id);
            assert!(
                finding
                    .summary
                    .contains("diverged (mirror: 1 unique, origin: 2 unique)"),
                "{}",
                finding.summary
            );
            assert!(finding.action.contains("reconcile by hand"));
            assert!(!finding.safe_heal);
        }
    };
    // Recent two-sided drift is never waited out, inside or past the window.
    assert_diverged(&report());
    set_window(15);
    assert_diverged(&report());

    // A transport configured only in the observer's own repository (here an
    // upload-pack that serves the hub from an unreachable URL) must reach the
    // isolated fetch too, or the divergence becomes unverifiable.
    let wrapper = root.path().join("serve-origin.sh");
    crate::test_exec::write_executable(
        &wrapper,
        format!(
            "#!/bin/sh\nexec git-upload-pack '{}'\n",
            first.to_str().unwrap()
        ),
    );
    let missing = root.path().join("moved-away.git");
    git(
        observer.path(),
        &["remote", "set-url", "origin", missing.to_str().unwrap()],
    );
    git(
        observer.path(),
        &[
            "config",
            "remote.origin.uploadpack",
            wrapper.to_str().unwrap(),
        ],
    );
    assert_diverged(&report());
}

// trace:BUG-3066 | ai:codex
mod bug_3066 {
    use super::*;
    use crate::test_git::submodule::git;
    use std::cell::Cell;
    use std::path::{Path, PathBuf};

    thread_local! {
        static DOWNLOADED: Cell<Option<usize>> = const { Cell::new(None) };
    }

    fn objects(repo: &Path) -> usize {
        let counts = git(repo, &["count-objects", "-v"]);
        counts
            .lines()
            .filter_map(|line| {
                let (key, value) = line.split_once(": ")?;
                matches!(key, "count" | "in-pack").then(|| value.parse::<usize>().unwrap())
            })
            .sum()
    }

    pub(in crate::doctor_cmd) fn observe_scratch(scratch: &Path) {
        if DOWNLOADED.get().is_some() {
            DOWNLOADED.set(Some(objects(scratch)));
        }
    }

    struct Hubs {
        _root: tempfile::TempDir,
        checkout: PathBuf,
        writer: PathBuf,
    }

    impl Hubs {
        fn new(format: &str, history: usize) -> Self {
            let root = tempfile::tempdir().unwrap();
            let seed = root.path().join("seed");
            let checkout = root.path().join("checkout");
            let writer = root.path().join("writer");
            std::fs::create_dir(&seed).unwrap();
            git(
                &seed,
                &[
                    "init",
                    "-q",
                    "-b",
                    "main",
                    &format!("--object-format={format}"),
                ],
            );
            git(&seed, &["config", "user.name", "Fixture"]);
            git(&seed, &["config", "user.email", "fixture@example.test"]);
            git(&seed, &["commit", "--allow-empty", "-qm", "seed"]);
            crate::test_git::add_filler_commits(&seed, history);
            git(
                root.path(),
                &["clone", "-q", "--shared", "seed", "checkout"],
            );
            git(
                root.path(),
                &["clone", "-q", "--no-local", "seed", "writer"],
            );
            git(&writer, &["config", "user.name", "Fixture"]);
            git(&writer, &["config", "user.email", "fixture@example.test"]);
            git(&checkout, &["remote", "remove", "origin"]);
            for remote in ["origin", "mirror"] {
                let path = root.path().join(remote);
                git(
                    root.path(),
                    &[
                        "init",
                        "-q",
                        "--bare",
                        &format!("--object-format={format}"),
                        path.to_str().unwrap(),
                    ],
                );
                git(
                    &checkout,
                    &["remote", "add", remote, path.to_str().unwrap()],
                );
                git(
                    &writer,
                    &["push", "-q", path.to_str().unwrap(), "HEAD:aida-store"],
                );
                // What an earlier fetch of this remote leaves behind.
                let tracking = format!("refs/remotes/{remote}/aida-store");
                git(&checkout, &["update-ref", &tracking, "HEAD"]);
            }
            git(
                &checkout,
                &["worktree", "add", "-q", "-b", "aida-store", ".aida-store"],
            );
            Self {
                _root: root,
                checkout,
                writer,
            }
        }

        fn advance(&self, remote: &str, n: usize) {
            for i in 0..n {
                git(
                    &self.writer,
                    &["commit", "--allow-empty", "-qm", &format!("{remote} {i}")],
                );
            }
            let path = self._root.path().join(remote);
            git(
                &self.writer,
                &[
                    "push",
                    "-q",
                    "--force",
                    path.to_str().unwrap(),
                    "HEAD:aida-store",
                ],
            );
        }

        fn check(&self, repo: &Path, expected: Option<usize>, summary: &str) {
            let refs = git(repo, &["show-ref"]);
            let before = objects(repo);
            let fetch_head = repo.join(git(repo, &["rev-parse", "--git-path", "FETCH_HEAD"]));
            assert!(!fetch_head.exists());
            DOWNLOADED.set(Some(usize::MAX));
            let scan = scan_remote_drift(repo);
            let downloaded = DOWNLOADED.take().filter(|n| *n != usize::MAX);
            assert_eq!(objects(repo), before);
            assert_eq!(git(repo, &["show-ref"]), refs);
            assert!(!fetch_head.exists());
            assert_eq!(scan.findings.len(), 1, "{:?}", scan.findings);
            let actual = &scan.findings[0].summary;
            assert!(
                actual.contains(summary) && actual.contains("oldest missing commit"),
                "{actual}"
            );
            assert_eq!(downloaded, expected, "scratch objects");
        }
    }

    #[test]
    fn bug_3066_linked_checkout_borrows_shared_history() {
        let hubs = Hubs::new("sha1", 1000);
        let store = hubs.checkout.join(".aida-store");
        hubs.advance("origin", 1);
        hubs.check(&store, Some(1), "mirror is 1 commit(s) behind origin");
        hubs.advance("origin", 99);
        hubs.check(
            &hubs.checkout,
            Some(100),
            "mirror is 100 commit(s) behind origin",
        );
        git(&hubs.writer, &["reset", "-q", "--hard", "HEAD~100"]);
        hubs.advance("mirror", 2);
        let diverged = "diverged (mirror: 2 unique, origin: 100 unique)";
        hubs.check(&store, Some(102), diverged);
        for remote in ["origin", "mirror"] {
            git(
                &hubs.checkout,
                &["fetch", "-q", "--no-write-fetch-head", remote, "aida-store"],
            );
        }
        hubs.check(&hubs.checkout, None, diverged);
    }

    #[test]
    fn bug_3066_shallow_and_partial_fetch_complete_history() {
        let hubs = Hubs::new("sha1", 4);
        hubs.advance("origin", 1);
        let repo = &hubs.checkout;
        let summary = "mirror is 1 commit(s) behind origin";
        let shallow = repo.join(".git/shallow");
        std::fs::write(&shallow, git(repo, &["rev-parse", "HEAD"]) + "\n").unwrap();
        hubs.check(repo, Some(7), summary);
        std::fs::remove_file(shallow).unwrap();
        git(repo, &["config", "remote.Other.promisor", "true"]);
        hubs.check(repo, Some(7), summary);
        git(repo, &["config", "--unset", "remote.Other.promisor"]);
        git(repo, &["config", "core.repositoryformatversion", "1"]);
        git(repo, &["config", "extensions.partialClone", "origin"]);
        hubs.check(repo, Some(7), summary);
    }

    #[test]
    fn bug_3066_sha256_and_unrelated_histories() {
        let hubs = Hubs::new("sha256", 2);
        hubs.advance("origin", 1);
        hubs.check(
            &hubs.checkout,
            Some(1),
            "mirror is 1 commit(s) behind origin",
        );
        git(&hubs.writer, &["checkout", "-q", "--orphan", "unrelated"]);
        hubs.advance("mirror", 1);
        hubs.check(
            &hubs.checkout,
            Some(2),
            "diverged (mirror: 1 unique, origin: 4 unique)",
        );
    }

    #[test]
    fn bug_3066_cli_accepts_fresh_lag() {
        let hubs = Hubs::new("sha1", 2);
        hubs.advance("origin", 1);
        // Commits no compared remote has seen: one local, one of a third remote.
        let shared = git(&hubs.checkout, &["rev-parse", "HEAD"]);
        let commit = |message: &str| {
            let author = ["-c", "user.name=F", "-c", "user.email=f@example.test"];
            let new = ["commit-tree", "HEAD^{tree}", "-p", "HEAD", "-m", message];
            git(&hubs.checkout, &[&author[..], &new].concat())
        };
        let (local, third) = (commit("local"), commit("third"));
        for (name, id) in [
            ("heads/topic", &local),
            ("remotes/private/aida-store", &third),
        ] {
            let name = format!("refs/{name}");
            git(&hubs.checkout, &["update-ref", &name, id.trim()]);
        }
        let home = tempfile::tempdir().unwrap();
        let layer = home.path().join(".aida");
        std::fs::create_dir(&layer).unwrap();
        let key = crate::store_local::clone_key(&hubs.checkout);
        std::fs::write(
            layer.join(crate::store_local::LOCAL_LAYER_FILE),
            format!(
                "[repo.{}]\nbridge = true\nbridge_every = \"1h\"\n",
                aida_core::toml_quote::toml_key(&key)
            ),
        )
        .unwrap();
        let output = std::process::Command::new(crate::test_exec::matching_aida_cli())
            .env_clear()
            .env("HOME", home.path())
            .env("AIDA_HOME", home.path())
            .env("PATH", "/usr/bin:/bin")
            .env("GIT_TRACE_PACKET", home.path().join("packets"))
            .current_dir(&hubs.checkout)
            .args(["doctor", "check", "remote-drift", "--fail-on-findings"])
            .output()
            .unwrap();
        let packets = std::fs::read_to_string(home.path().join("packets")).unwrap();
        let named = |id: &str| packets.contains(&format!("have {}", id.trim()));
        assert!(named(&shared), "{packets}");
        assert!(!named(&local) && !named(&third), "{packets}");
        assert_eq!(output.status.code(), Some(0), "{output:?}");
        let stdout = String::from_utf8(output.stdout).unwrap();
        assert!(
            stdout.contains("mirror is 1 commit(s) behind origin")
                && stdout.contains("wait for the bridge"),
            "{stdout}"
        );
    }

    // trace:BUG-3066 | ai:claude
    #[test]
    fn bug_3066_mirror_job_earns_the_window() {
        let commit_ago = |hubs: &Hubs, remote: &str, hours: i64| {
            let when = chrono::Utc::now().timestamp() - hours * 3600;
            let made = crate::test_git::git_command()
                .current_dir(&hubs.writer)
                .env("GIT_COMMITTER_DATE", format!("@{when} +0000"))
                .args(["commit", "--allow-empty", "-qm", "dated"])
                .status()
                .unwrap();
            assert!(made.success());
            hubs.advance(remote, 0);
        };
        let run = |hubs: &Hubs, config: &str, layer: &str| {
            let home = tempfile::tempdir().unwrap();
            for (dir, name, body) in [
                (hubs.checkout.as_path(), "config.toml", config),
                (home.path(), crate::store_local::LOCAL_LAYER_FILE, layer),
            ] {
                std::fs::create_dir_all(dir.join(".aida")).unwrap();
                std::fs::write(dir.join(".aida").join(name), body).unwrap();
            }
            let state = || (git(&hubs.checkout, &["show-ref"]), objects(&hubs.checkout));
            let before = state();
            let output = std::process::Command::new(crate::test_exec::matching_aida_cli())
                .env_clear()
                .env("HOME", home.path())
                .env("AIDA_HOME", home.path())
                .env("PATH", "/usr/bin:/bin")
                .current_dir(&hubs.checkout)
                .args(["doctor", "check", "remote-drift", "--fail-on-findings"])
                .output()
                .unwrap();
            assert!(state() == before, "the check wrote into the checkout");
            let stdout = String::from_utf8(output.stdout).unwrap();
            let waits = stdout.contains("wait for the next `remote mirror-sync` job");
            assert_eq!(output.status.success(), waits, "{config}{stdout}");
            (waits, stdout)
        };
        let config = |mirror: &str, enabled: bool, more: &str| {
            format!(
                "[store.sync]\nmirror_remotes = [\"{mirror}\"]\n{more}\n[[schedule.jobs]]\n\
                 name = \"copy\"\ncommand = \"remote mirror-sync\"\nevery = \"1h\"\n\
                 enabled = {enabled}\n"
            )
        };
        let on = config("mirror", true, "");
        let longer = config(
            "mirror",
            true,
            "[doctor.remote_drift]\nstore_lag_minutes = 240",
        );

        let hubs = Hubs::new("sha1", 2);
        commit_ago(&hubs, "origin", 1);
        let (waits, stdout) = run(&hubs, &on, "");
        assert!(waits && stdout.contains("(120m window)"), "{stdout}");
        for (why, config) in [
            ("job disabled", config("mirror", false, "")),
            ("another remote", config("elsewhere", true, "")),
            (
                "another command",
                on.replace(
                    "remote mirror-sync",
                    "doctor check remote-drift --fail-on-findings",
                ),
            ),
            (
                "conditional",
                format!("{on}while = \"dispatch.pending > 0\"\n"),
            ),
            (
                "quiet hours",
                format!("{on}quiet_hours = \"00:00-01:00\"\n"),
            ),
            (
                "no job",
                "[store.sync]\nmirror_remotes = [\"mirror\"]\n".into(),
            ),
        ] {
            assert!(!run(&hubs, &config, "").0, "{why}");
        }
        // The job leaves the store branch alone when the clone's push hubs
        // leave out either side.
        let key = crate::store_local::clone_key(&hubs.checkout);
        let key = aida_core::toml_quote::toml_key(&key);
        for (allowed, waits) in [
            ("\"mirror\"", false),
            ("\"origin\"", false),
            ("\"origin\", \"mirror\"", true),
        ] {
            let layer = format!("[repo.{key}]\npush_hubs = [{allowed}]\n");
            assert_eq!(run(&hubs, &on, &layer).0, waits, "{allowed}");
        }
        // A commit origin no longer has: the histories can not be compared.
        commit_ago(&hubs, "origin", 1);
        let lost = git(&hubs.writer, &["rev-parse", "HEAD~1"]);
        let (dir, file) = lost.trim().split_at(2);
        let objects = hubs._root.path().join("origin/objects");
        std::fs::remove_file(objects.join(dir).join(file)).unwrap();
        let (waits, stdout) = run(&hubs, &on, "");
        assert!(!waits && stdout.contains("could not verify"), "{stdout}");

        let hubs = Hubs::new("sha1", 2);
        commit_ago(&hubs, "origin", 3);
        assert!(!run(&hubs, &on, "").0, "older than twice the interval");
        assert!(run(&hubs, &longer, "").0, "configured window");

        // `main` is copied only while it is the default branch.
        let hubs = Hubs::new("sha1", 2);
        let push = |remote: &str| {
            let path = hubs._root.path().join(remote);
            let path = path.to_str().unwrap();
            git(&hubs.writer, &["push", "-q", path, "HEAD:main"]);
        };
        push("mirror");
        git(&hubs.writer, &["commit", "--allow-empty", "-qm", "moves"]);
        push("origin");
        for (default, waits) in [("main", true), ("trunk", false)] {
            let target = format!("refs/remotes/origin/{default}");
            git(&hubs.checkout, &["update-ref", &target, "HEAD"]);
            let head = "refs/remotes/origin/HEAD";
            git(&hubs.checkout, &["symbolic-ref", head, &target]);
            assert_eq!(run(&hubs, &on, "").0, waits, "default {default}");
        }

        // Only what origin has is copied, not what a third remote is ahead by.
        let hubs = Hubs::new("sha1", 2);
        let third = hubs._root.path().join("third");
        let third = third.to_str().unwrap();
        git(hubs._root.path(), &["init", "-q", "--bare", third]);
        git(&hubs.checkout, &["remote", "add", "third", third]);
        commit_ago(&hubs, "third", 1);
        let (waits, stdout) = run(&hubs, &on, "");
        assert!(!waits && stdout.contains("mirror is 1 commit"), "{stdout}");

        // The job copies origin to the mirror, never back.
        let hubs = Hubs::new("sha1", 2);
        commit_ago(&hubs, "mirror", 1);
        assert!(!run(&hubs, &on, "").0, "origin is behind");

        let hubs = Hubs::new("sha1", 2);
        commit_ago(&hubs, "origin", 1);
        git(&hubs.writer, &["reset", "-q", "--hard", "HEAD~1"]);
        commit_ago(&hubs, "mirror", 2);
        let (waits, stdout) = run(&hubs, &on, "");
        assert!(!waits && stdout.contains("diverged"), "{stdout}");
    }
}

pub(super) use bug_3066::observe_scratch;

// trace:BUG-2672 | ai:claude
#[test]
fn remote_drift_grace_requires_a_configured_bridge() {
    use crate::store_local::StoreLocal;
    let bridge = |enabled| StoreLocal {
        bridge: enabled,
        bridge_every: Some("30m".to_string()),
        ..StoreLocal::default()
    };
    // Unreadable, absent (the default entry) and disabled layers earn no
    // grace, even with an explicit doctor window.
    assert_eq!(lag_window_for(None, Some(15)), None);
    assert_eq!(lag_window_for(Some(StoreLocal::default()), Some(15)), None);
    assert_eq!(lag_window_for(Some(bridge(false)), None), None);
    assert_eq!(lag_window_for(Some(bridge(true)), None), Some(3600));
    assert_eq!(lag_window_for(Some(bridge(true)), Some(15)), Some(15 * 60));
}

// trace:BUG-2672 | ai:claude
#[test]
fn remote_drift_lag_window_is_twice_the_bridge_interval() {
    assert_eq!(lag_window_from(None, None), 2 * 3600);
    assert_eq!(lag_window_from(None, Some("30m")), 3600);
    assert_eq!(lag_window_from(None, Some("2h")), 4 * 3600);
    assert_eq!(lag_window_from(None, Some("bogus")), 2 * 3600);
    assert_eq!(
        lag_window_from(None, Some("9000000000000000s")),
        18_000_000_000_000_000
    );
    assert_eq!(lag_window_from(Some(15), Some("2h")), 15 * 60);
    assert_eq!(lag_window_from(Some(0), Some("30m")), 3600);
    assert_eq!(lag_window_from(Some(i64::MAX), None), 2 * 3600);
}

// trace:BUG-2672 | ai:claude
#[test]
fn remote_drift_forwards_only_source_transport_config() {
    let repo = tempfile::tempdir().unwrap();
    let git = |args: &[&str]| {
        let output = crate::test_git::git_command()
            .args(args)
            .current_dir(repo.path())
            .output()
            .unwrap();
        assert!(output.status.success(), "{args:?}");
    };
    git(&["init", "-q"]);
    git(&["config", "core.sshCommand", "ssh -i \"/k ey\"\\x"]);
    git(&["config", "credential.helper", ""]);
    git(&["config", "--add", "credential.helper", "store"]);
    git(&["config", "http.https://h.example/.extraHeader", "X: y"]);
    git(&["config", "remote.origin.uploadpack", "up"]);
    git(&["config", "remote.origin.proxy", "http://p"]);
    git(&["config", "remote.origin.fetch", "+refs/*:refs/*"]);
    git(&["config", "remote.Origin.uploadpack", "wrong-case"]);
    git(&["config", "remote.mirror.vcs", "hg"]);
    git(&["config", "user.name", "Not Transport"]);
    let text =
        forwarded_transport_config(repo.path(), &[("origin", "o"), ("mirror", "m")]).unwrap();
    let out = repo.path().join("forwarded");
    std::fs::write(&out, &text).unwrap();
    let listed = crate::test_git::git_command()
        .args(["config", "--file"])
        .arg(&out)
        .args(["--list"])
        .output()
        .unwrap();
    assert!(listed.status.success(), "{text}");
    assert_eq!(
        String::from_utf8(listed.stdout).unwrap(),
        "core.sshcommand=ssh -i \"/k ey\"\\x\n\
         credential.helper=\n\
         credential.helper=store\n\
         http.https://h.example/.extraheader=X: y\n\
         remote.o.uploadpack=up\n\
         remote.o.proxy=http://p\n\
         remote.m.vcs=hg\n"
    );
}

// trace:BUG-3102 | ai:codex
#[test]
fn bug_3102_performance_window_and_fallback() {
    let dir = tempfile::tempdir().unwrap();
    let home = Some(dir.path());
    let path = aida_term::usage::log_path(home).unwrap();
    std::fs::create_dir(path.parent().unwrap()).unwrap();
    let now = chrono::DateTime::UNIX_EPOCH + chrono::Duration::days(5);
    let policy = PerformancePolicy::default();
    let edge = now - chrono::Duration::hours(policy.window_hours);
    let row = |ts| {
        serde_json::json!({"ts":ts,"cmd":"show","args_count":0,"duration_ms":200,"exit_code":0})
            .to_string()
    };
    let late = row(edge - chrono::Duration::seconds(2));
    let tail = format!("\n{late}\n{}", row(now));
    let pad = " ".repeat((256 << 10) - tail.len());
    let oldest = row(chrono::DateTime::UNIX_EPOCH);
    let data = format!("{oldest}\n{}{pad}{tail}", row(edge));
    std::fs::write(&path, data).unwrap();
    let whole = aida_term::usage::read_events(home);
    let budgets = [PerformanceBudget {
        cmd: "show".into(),
        budget_ms: 100,
        ceiling_ms: None,
    }];
    let report = |events: &[_]| {
        performance_light_report_with(events, &budgets, &policy, now, &BinaryLineage::unscoped())
    };
    let expected = report(&whole);
    assert_eq!(expected.performance_audits[0].denominator, 2);
    for limit in [256 << 20, 1] {
        let events = performance_events(home, &policy, now, limit);
        assert_eq!(events.len(), if limit == 1 { 4 } else { 2 });
        let actual = report(&events);
        assert_eq!(
            serde_json::to_value(actual.findings).unwrap(),
            serde_json::to_value(&expected.findings).unwrap()
        );
        assert_eq!(actual.performance_audits, expected.performance_audits);
    }
    let other = |seconds| {
        let event = row(edge - chrono::Duration::seconds(seconds)).replace("show", "list");
        format!("{event:<255}\n")
    };
    let sample = row(edge);
    let stray = format!(
        "{oldest}\n{sample:<255}\n{}{}",
        other(61),
        other(-1).repeat(2046)
    );
    let delayed = format!("{sample}\n{}", other(30).repeat(1024));
    let padded = row(now) + &" ".repeat(1 << 20);
    for log in [stray, delayed, padded] {
        std::fs::write(&path, log).unwrap();
        let expected = report(&aida_term::usage::read_events(home));
        assert_eq!(expected.performance_audits[0].denominator, 1);
        assert_eq!(expected.findings.len(), 1);
        let actual = report(&performance_events(home, &policy, now, 256 << 20));
        assert_eq!(
            serde_json::to_value(actual.findings).unwrap(),
            serde_json::to_value(expected.findings).unwrap()
        );
        assert_eq!(actual.performance_audits, expected.performance_audits);
    }
}
