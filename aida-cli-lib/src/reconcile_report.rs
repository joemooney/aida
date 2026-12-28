//! The timer tick's reconcile pass, report only: specs left in progress that
//! no lease, shared claim or open PR holds, and shared claims of this host
//! that the existing release check would free. It reads and returns lines;
//! it changes nothing.
// trace:STORY-4063 | ai:claude

use crate::coordination::{self, Claim};
use crate::report_cmd::backlog_report::{self, Signals};
use aida_core::models::{Requirement, RequirementStatus, RequirementType};
use chrono::{DateTime, Duration, Utc};
use std::path::Path;

/// An unheld spec is reported only after this long without activity.
const STUCK_AGE_HOURS: i64 = 2;

/// The report lines for `project_root` at `now`; empty when it has no store.
pub(crate) fn lines(project_root: &Path, now: DateTime<Utc>) -> Vec<String> {
    let Some(store) = aida_core::store_locate::detect_distributed_store_from(project_root) else {
        return Vec::new();
    };
    // trace:STORY-4489 | ai:codex
    let reqs = match in_progress_specs(&store).or_else(|reason| {
        // The full reader warns and skips damaged files. Reject a partial report.
        let count = aida_core::object_store::list_objects(&store.join("objects"))?.len();
        let loaded = aida_core::Storage::new(store.clone()).load_for_read()?;
        anyhow::ensure!(loaded.requirements.len() == count, "{reason}");
        Ok(loaded.requirements)
    }) {
        Ok(reqs) => reqs,
        Err(e) => {
            return vec![format!(
                "reconcile (report only): nothing listed; store: {e}"
            )]
        }
    };
    let open: Vec<&Requirement> = reqs.iter().filter(|r| is_open_work(r)).collect();
    let signals = backlog_report::read_holders(project_root, now);
    report(&open, &signals, read_claims(&store), now)
}

// trace:STORY-4489 | ai:codex
fn in_progress_specs(store: &Path) -> anyhow::Result<Vec<Requirement>> {
    // trace:BUG-3063 | ai:codex — Hand edits to ordinary files change candidate selection only after a commit.
    use aida_core::{object_store, CachedGitBackend, GitBackend};
    let cache = CachedGitBackend::with_inner_cache_snapshot(
        GitBackend::new(store)?,
        &CachedGitBackend::default_cache_path(store),
    )?;
    let head = aida_core::git_ops::head_sha(store).ok();
    let rows = cache.reconcile_candidates()?;
    let expected = rows.len();
    let mut pending: std::collections::HashMap<_, _> = rows
        .into_iter()
        .filter_map(|(id, uuid)| Some((object_store::canonical_spec_id(&id?), uuid)))
        .collect();
    // Match the loader's directory order. A rebuild may skip unreadable YAML.
    let files = object_store::list_objects(&store.join("objects"))?;
    let count = cache.cache().requirement_count()?;
    anyhow::ensure!(files.len() == count, "incomplete store cache");
    let mut specs = Vec::new();
    for (id, path) in files {
        if let Some(uuid) = pending.remove(&id) {
            let req = object_store::read_object_from_path(&path)?;
            anyhow::ensure!(req.id == uuid, "mismatched UUID for {id}");
            specs.push(req);
        }
    }
    anyhow::ensure!(specs.len() == expected, "missing in-progress objects");
    anyhow::ensure!(!cache.cache_snapshot_is_stale()?, "stale store cache");
    let end = aida_core::git_ops::head_sha(store).ok();
    anyhow::ensure!(head == end, "store HEAD moved");
    Ok(specs)
}

// trace:STORY-4063 | ai:codex
fn is_open_work(req: &Requirement) -> bool {
    !req.archived
        && req.status == RequirementStatus::InProgress
        && !crate::status_display::is_deferred(req)
        && req.req_type != RequirementType::Epic
}

/// Every shared claim on the store; one unreadable or unparseable file makes
/// the whole set unknown.
fn read_claims(store: &Path) -> Result<Vec<Claim>, String> {
    let dir = coordination::claim_path(store, "-");
    let Some(dir) = dir.parent() else {
        return Ok(Vec::new());
    };
    let entries = match std::fs::read_dir(dir) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        other => other.map_err(|e| e.to_string())?,
    };
    let mut claims = Vec::new();
    for entry in entries {
        let path = entry.map_err(|e| e.to_string())?.path();
        if path.extension().is_some_and(|x| x == "toml") {
            let raw = std::fs::read_to_string(&path).map_err(|e| e.to_string())?;
            let claim = toml::from_str(&raw).map_err(|_| format!("{} unparseable", path.display()));
            claims.push(claim?);
        }
    }
    Ok(claims)
}

/// A claim from any host holds its spec until its heartbeat passes the
/// cross-host release floor; an unreadable heartbeat holds it.
fn claim_holds(claim: &Claim, now: DateTime<Utc>) -> bool {
    claim
        .heartbeat_age_secs(now)
        .is_none_or(|age| age <= coordination::unbound_release_floor_secs(claim))
}

fn report(
    open: &[&Requirement],
    signals: &Signals,
    claims: Result<Vec<Claim>, String>,
    now: DateTime<Utc>,
) -> Vec<String> {
    // Unknown holders are never read as unheld: list nothing, say why.
    let (held, claims) = match (&signals.held, claims) {
        (None, _) => {
            let why = signals.unavailable.join("; ");
            return vec![format!(
                "reconcile (report only): nothing listed; unreadable: {why}"
            )];
        }
        (_, Err(e)) => {
            return vec![format!(
                "reconcile (report only): nothing listed; shared claims unreadable: {e}"
            )]
        }
        (Some(held), Ok(claims)) => (held, claims),
    };
    let mut held = held.clone();
    held.extend(
        (claims.iter().filter(|c| claim_holds(c, now)))
            .map(|c| c.scope.trim().to_ascii_uppercase()),
    );
    let stuck_age = Duration::hours(STUCK_AGE_HOURS);
    let stuck = backlog_report::stale_claims(open, &held, &signals.activity, now, stuck_age);
    let host = coordination::hostname();
    let releasable: Vec<&Claim> = (claims.iter())
        .filter(|c| c.host == host && coordination::exited_holder_is_dead(c, now))
        .collect();
    let mut out = vec![format!(
        "reconcile (report only): {} stuck spec(s), {} releasable claim(s)",
        stuck.len(),
        releasable.len()
    )];
    for (id, last) in stuck {
        let hours = (now - last).num_hours();
        out.push(format!("  {id} in-progress {hours}h, no lease/claim/PR"));
    }
    for c in releasable {
        let id = c.claim_id.as_deref().unwrap_or("(no id)");
        out.push(format!(
            "  claim {id} for {}: holder on this host has exited",
            c.scope
        ));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::report_cmd::backlog_report::{assemble_signals, BacklogConfig, RawSignals};
    use std::collections::HashMap;

    fn now() -> DateTime<Utc> {
        "2026-12-12T12:00:00Z".parse().unwrap()
    }

    fn in_progress(id: &str, age: Duration) -> Requirement {
        let mut r = Requirement::new("work".into(), String::new());
        r.spec_id = Some(id.into());
        r.status = RequirementStatus::InProgress;
        r.modified_at = now() - age;
        r
    }

    fn signals(prs: Result<Vec<&str>, &str>, leases: Result<Vec<&str>, &str>) -> Signals {
        let change = |title: &str| crate::forge::ChangeRef {
            id: 1,
            url: String::new(),
            branch: "b".into(),
            base: "main".into(),
            title: Some(title.into()),
        };
        let raw = RawSignals {
            events: Vec::new(),
            open_changes: prs
                .map(|t| t.into_iter().map(change).collect())
                .map_err(str::to_string),
            lease_scopes: leases
                .map(|l| l.into_iter().map(str::to_string).collect())
                .map_err(str::to_string),
            churn_log: Ok(String::new()),
            landed_log: (String::new(), Vec::new()),
            opened: Ok(Vec::new()),
            activity: HashMap::new(),
        };
        let cfg = BacklogConfig::from_project_config(None).unwrap();
        assemble_signals(raw, &cfg, &HashMap::new(), now())
    }

    fn claim(scope: &str, host: &str, heartbeat_age: Duration) -> Claim {
        let hb = (now() - heartbeat_age).to_rfc3339();
        Claim {
            pid_namespace: None,
            claim_id: Some(format!("c-{scope}")),
            scope: scope.into(),
            node_id: "n".into(),
            clone_path: "/nonexistent/story-4063/clone".into(),
            checkout_is_primary: Some(false),
            host: host.into(),
            pid: u32::MAX,
            pid_start_time: None,
            agent: "a".into(),
            started_at: hb.clone(),
            heartbeat_at: hb,
            ttl_secs: coordination::DEFAULT_TTL_SECS,
            process_backed: false,
            review_verb: false,
            authorized_by: None,
            lease_id: None,
        }
    }

    #[cfg(unix)]
    mod story_4489 {
        use super::*;
        use crate::test_env::{write_project_config_fixture, EnvVarsGuard};
        use aida_core::{git_ops, object_store, CachedGitBackend};

        fn project() -> (tempfile::TempDir, EnvVarsGuard) {
            let dir = tempfile::tempdir().unwrap();
            let root = dir.path();
            write_project_config_fixture(
                root,
                "store_path = \".aida-store\"\n[forge]\nprovider = \"github\"\n",
            );
            let gh = root.join("gh");
            crate::test_exec::write_executable(&gh, "#!/bin/sh\necho '[]'\n");
            let env = EnvVarsGuard::set(&[("AIDA_TEST_GH_BINARY", gh.to_str().unwrap())]);
            let store = root.join(".aida-store");
            std::fs::create_dir(&store).unwrap();
            git_ops::init(&store).unwrap();
            git_ops::configure_user(&store, "Test", "test@example.com").unwrap();
            crate::test_env::enroll_synthetic_home(&store).unwrap();
            (dir, env)
        }

        fn commit(store: &Path, specs: &[Requirement]) {
            for spec in specs {
                object_store::write_object(&store.join("objects"), spec).unwrap();
            }
            git_ops::add(store, &["objects"]).unwrap();
            git_ops::commit(store, "fixture").unwrap();
        }

        // trace:BUG-3063 | ai:codex
        #[test]
        fn bug_3063_custom_status_and_repaired_report() {
            let (dir, _env) = project();
            let store = dir.path().join(".aida-store");
            let mut spec = in_progress(
                "STORY-b6b1278890774ef993d2ebc327862470-7",
                Duration::hours(3),
            );
            spec.custom_status = Some("release(v2)".into());
            let mut done = in_progress("STORY-1", Duration::hours(3));
            done.status = RequirementStatus::Completed;
            done.custom_status = Some("Released".into());
            commit(&store, &[spec.clone(), done]);
            let path =
                object_store::object_path(&store.join("objects"), &spec.friendly_id()).unwrap();
            let saved = std::fs::read(&path).unwrap();
            std::fs::write(&path, b"[").unwrap();
            assert!(lines(dir.path(), now())[0].contains("incomplete store cache"));
            std::fs::write(path, saved).unwrap();
            assert_eq!(in_progress_specs(&store).unwrap().len(), 2);
            assert_eq!(
                lines(dir.path(), now()),
                [
                    "reconcile (report only): 1 stuck spec(s), 0 releasable claim(s)".to_string(),
                    format!("  {} in-progress 3h, no lease/claim/PR", spec.friendly_id()),
                ]
            );
        }

        #[test]
        fn mixed_store_preserves_report_and_order() {
            let (dir, _env) = project();
            let store = dir.path().join(".aida-store");
            let mut specs: Vec<_> = (1..=6)
                .map(|i| in_progress(&format!("STORY-{i}"), Duration::hours(3)))
                .collect();
            specs[1].spec_id = Some("STORY-b6b1278890774ef993d2ebc327862470-7".into());
            specs[2].deferred = true;
            specs[3].archived = true;
            specs[4].req_type = RequirementType::Epic;
            specs[5].status = RequirementStatus::Completed;
            commit(&store, &specs);
            let ids: Vec<_> = aida_core::Storage::new(store.clone())
                .load_for_read()
                .unwrap()
                .requirements
                .into_iter()
                .filter(is_open_work)
                .map(|r| (r.id, r.friendly_id()))
                .collect();
            let first = specs.iter_mut().find(|s| s.id == ids[0].0).unwrap();
            first.modified_at = now() - Duration::hours(5);
            commit(&store, &specs);
            let expected = [
                "reconcile (report only): 2 stuck spec(s), 0 releasable claim(s)".to_string(),
                format!("  {} in-progress 5h, no lease/claim/PR", ids[0].1),
                format!("  {} in-progress 3h, no lease/claim/PR", ids[1].1),
            ];
            assert_eq!(lines(dir.path(), now()), expected);
            #[cfg(target_os = "linux")]
            let watch = watch_specs(&store);
            assert_eq!(lines(dir.path(), now()), expected);
            #[cfg(target_os = "linux")]
            assert_eq!(
                opened_specs(watch),
                [
                    "STORY-1.yaml",
                    "STORY-3.yaml",
                    "STORY-4.yaml",
                    "STORY-B6B1278890774EF993D2EBC327862470-7.yaml",
                ]
            );
        }

        const ZERO: &str = "reconcile (report only): 0 stuck spec(s), 0 releasable claim(s)";
        const ERROR: &str = "reconcile (report only): nothing listed; store: ";

        #[test]
        fn no_store_returns_no_lines() {
            let dir = tempfile::tempdir().unwrap();
            assert!(lines(dir.path(), now()).is_empty());
        }

        #[test]
        fn cold_old_and_behind_cache() {
            let (dir, _env) = project();
            let store = dir.path().join(".aida-store");
            let cache = CachedGitBackend::default_cache_path(&store);
            let mut spec = in_progress("STORY-1", Duration::hours(3));
            spec.status = RequirementStatus::Completed;
            commit(&store, &[spec.clone()]);
            assert!(!cache.exists());
            assert_eq!(lines(dir.path(), now()), [ZERO]);
            let db = rusqlite::Connection::open(&cache).unwrap();
            db.execute_batch("UPDATE cache_meta SET value = '1' WHERE key = 'schema_version'; DELETE FROM requirements_cache;").unwrap();
            drop(db);
            spec.status = RequirementStatus::InProgress;
            commit(&store, &[spec.clone()]);
            let expected = [
                "reconcile (report only): 1 stuck spec(s), 0 releasable claim(s)",
                "  STORY-1 in-progress 3h, no lease/claim/PR",
            ];
            assert_eq!(lines(dir.path(), now()), expected);
            spec.status = RequirementStatus::Completed;
            commit(&store, &[spec.clone()]);
            assert_eq!(lines(dir.path(), now()), [ZERO]);
            spec.status = RequirementStatus::InProgress;
            commit(&store, &[spec]);
            let _refresh = crate::stale_cache_fixture::hold_foreign_refresh(&cache);
            assert_eq!(lines(dir.path(), now()), expected);
        }

        #[test]
        fn thousand_objects_only_reads_in_progress() {
            let (dir, _env) = project();
            let store = dir.path().join(".aida-store");
            let specs: Vec<_> = (1..=1000)
                .map(|i| {
                    let mut spec = in_progress(&format!("STORY-{i}"), Duration::hours(3));
                    if i > 2 {
                        spec.status = RequirementStatus::Completed;
                    } else if i == 2 {
                        spec.deferred = true;
                    }
                    spec
                })
                .collect();
            commit(&store, &specs);
            let expected = [
                "reconcile (report only): 1 stuck spec(s), 0 releasable claim(s)",
                "  STORY-1 in-progress 3h, no lease/claim/PR",
            ];
            assert_eq!(lines(dir.path(), now()), expected);
            let path = |id| object_store::object_path(&store.join("objects"), id).unwrap();
            std::fs::write(path("STORY-1000"), b"\xff").unwrap();
            #[cfg(target_os = "linux")]
            let watch = watch_specs(&store);
            assert_eq!(lines(dir.path(), now()), expected);
            #[cfg(target_os = "linux")]
            assert_eq!(opened_specs(watch), ["STORY-1.yaml", "STORY-2.yaml"]);
            for id in ["STORY-2", "STORY-1"] {
                std::fs::write(path(id), b"\xff").unwrap();
                let out = lines(dir.path(), now());
                assert_eq!(out.len(), 1);
                assert!(out[0].starts_with(ERROR) && out[0].contains(id), "{out:?}");
                object_store::write_object(
                    &store.join("objects"),
                    &specs[usize::from(id == "STORY-2")],
                )
                .unwrap();
            }
            object_store::write_object(&store.join("objects"), &specs[999]).unwrap();
            let wrong = in_progress("STORY-1", Duration::hours(3));
            std::fs::write(path("STORY-1"), serde_yaml::to_string(&wrong).unwrap()).unwrap();
            assert!(in_progress_specs(&store)
                .unwrap_err()
                .to_string()
                .contains("mismatched UUID"));
            assert_eq!(lines(dir.path(), now()), expected);
            std::fs::rename(
                path("STORY-1"),
                path("STORY-1").with_file_name("STORY-1001.yaml"),
            )
            .unwrap();
            assert_eq!(lines(dir.path(), now()), expected);
        }

        #[cfg(target_os = "linux")]
        fn watch_specs(store: &Path) -> std::os::fd::OwnedFd {
            use rustix::fs::inotify::{add_watch, init, CreateFlags, WatchFlags};
            let watch = init(CreateFlags::NONBLOCK | CreateFlags::CLOEXEC).unwrap();
            for shard in std::fs::read_dir(store.join("objects/STORY")).unwrap() {
                add_watch(&watch, shard.unwrap().path(), WatchFlags::OPEN).unwrap();
            }
            watch
        }

        #[cfg(target_os = "linux")]
        fn opened_specs(watch: std::os::fd::OwnedFd) -> Vec<String> {
            use rustix::fs::inotify::Reader;
            let mut buffer = [std::mem::MaybeUninit::uninit(); 4096];
            let mut events = Reader::new(watch, &mut buffer);
            let mut opened = Vec::new();
            loop {
                match events.next() {
                    Ok(event) => {
                        if let Some(name) = event.file_name() {
                            opened.push(name.to_str().unwrap().to_string());
                        }
                    }
                    Err(rustix::io::Errno::AGAIN) => break,
                    Err(e) => panic!("watch failed: {e}"),
                }
            }
            opened.sort();
            opened
        }

        #[test]
        fn incomplete_rebuild_refuses_zero() {
            let (dir, _env) = project();
            let store = dir.path().join(".aida-store");
            let spec = in_progress("STORY-1", Duration::hours(3));
            commit(&store, &[spec]);
            let path = object_store::object_path(&store.join("objects"), "STORY-1").unwrap();
            let original = std::fs::read(&path).unwrap();
            std::fs::write(&path, b"\xff").unwrap();
            let out = lines(dir.path(), now());
            assert!(out[0].starts_with(ERROR), "{out:?}");
            std::fs::write(path, original).unwrap();
            assert_eq!(
                lines(dir.path(), now())[1],
                "  STORY-1 in-progress 3h, no lease/claim/PR"
            );
        }
    }

    // T1 + T2: an unheld spec idle 3 h is listed; 1 h, or named by an open PR, is not.
    #[test]
    fn story_4063_lists_unheld_idle_spec_only() {
        let (old, fresh) = (
            in_progress("STORY-1", Duration::hours(3)),
            in_progress("STORY-2", Duration::hours(1)),
        );
        let out = report(
            &[&old, &fresh],
            &signals(Ok(vec![]), Ok(vec![])),
            Ok(vec![]),
            now(),
        );
        assert_eq!(
            out,
            [
                "reconcile (report only): 1 stuck spec(s), 0 releasable claim(s)",
                "  STORY-1 in-progress 3h, no lease/claim/PR",
            ]
        );
        let pr = signals(Ok(vec!["feat: x (Refs STORY-1)"]), Ok(vec![]));
        assert_eq!(report(&[&old], &pr, Ok(vec![]), now()).len(), 1);
        let leased = signals(Ok(vec![]), Ok(vec!["story-1"]));
        assert_eq!(report(&[&old], &leased, Ok(vec![]), now()).len(), 1);
    }

    #[test]
    fn story_4063_deferred_specs_and_epics_are_not_stuck() {
        let idle = Duration::hours(3);
        let plain = in_progress("STORY-1", idle);
        let mut deferred = in_progress("STORY-2", idle);
        deferred.deferred = true;
        let mut tagged = in_progress("STORY-3", idle);
        tagged.tags.insert("deferred:later".into());
        let mut epic = in_progress("EPIC-4", idle);
        epic.req_type = RequirementType::Epic;
        let mut archived = in_progress("STORY-5", idle);
        archived.archived = true;

        let specs = [plain, deferred, tagged, epic, archived];
        let open: Vec<_> = specs.iter().filter(|r| is_open_work(r)).collect();
        let out = report(&open, &signals(Ok(vec![]), Ok(vec![])), Ok(vec![]), now());
        assert_eq!(
            out,
            [
                "reconcile (report only): 1 stuck spec(s), 0 releasable claim(s)",
                "  STORY-1 in-progress 3h, no lease/claim/PR",
            ]
        );
    }

    // T3: an unreadable PR or lease source lists nothing and names the source.
    #[test]
    fn story_4063_unreadable_holders_list_nothing() {
        let old = in_progress("STORY-1", Duration::hours(3));
        for (s, source) in [
            (signals(Err("gh down"), Ok(vec![])), "open PRs: gh down"),
            (signals(Ok(vec![]), Err("torn lease")), "leases: torn lease"),
        ] {
            let out = report(&[&old], &s, Ok(vec![]), now());
            assert_eq!(out.len(), 1, "{out:?}");
            assert!(
                out[0].contains("nothing listed") && out[0].contains(source),
                "{out:?}"
            );
        }
    }

    // T4: only this host's releasable claims are listed; an unparseable claim file lists nothing.
    #[test]
    fn story_4063_releasable_claims_this_host_only() {
        let here = coordination::hostname();
        let stale = Duration::days(3);
        let claims = vec![
            claim("TASK-8", &here, stale),
            claim("TASK-9", "other-host", stale),
        ];
        let out = report(&[], &signals(Ok(vec![]), Ok(vec![])), Ok(claims), now());
        assert_eq!(
            out,
            [
                "reconcile (report only): 0 stuck spec(s), 1 releasable claim(s)",
                "  claim c-TASK-8 for TASK-8: holder on this host has exited",
            ]
        );
        let store = tempfile::tempdir().unwrap();
        let dir = coordination::claim_path(store.path(), "x");
        std::fs::create_dir_all(dir.parent().unwrap()).unwrap();
        std::fs::write(&dir, "not = [toml").unwrap();
        let claims = read_claims(store.path());
        assert!(claims.is_err());
        let out = report(&[], &signals(Ok(vec![]), Ok(vec![])), claims, now());
        assert_eq!(out.len(), 1, "{out:?}");
        assert!(out[0].contains("shared claims unreadable"), "{out:?}");
    }

    // T6 (G): a remote claim past its TTL but under the floor still holds the spec.
    #[test]
    fn story_4063_remote_claim_under_floor_holds_spec() {
        let old = in_progress("STORY-1", Duration::hours(3));
        let remote = claim("STORY-1", "dell1", Duration::hours(2));
        let out = report(
            &[&old],
            &signals(Ok(vec![]), Ok(vec![])),
            Ok(vec![remote]),
            now(),
        );
        assert_eq!(
            out,
            ["reconcile (report only): 0 stuck spec(s), 0 releasable claim(s)"]
        );
        let gone = claim("STORY-1", "dell1", Duration::hours(25));
        assert_eq!(
            report(
                &[&old],
                &signals(Ok(vec![]), Ok(vec![])),
                Ok(vec![gone]),
                now()
            )
            .len(),
            2
        );
    }

    // T5: the module writes nothing, and only a non-hook tick calls it.
    #[test]
    fn story_4063_report_writes_nothing_and_hook_ticks_skip_it() {
        let src = include_str!("reconcile_report.rs");
        let body = src.split("#[cfg(test)]").next().unwrap();
        for banned in [
            "fs::write",
            "File::create",
            "OpenOptions",
            "remove_file",
            "rename",
            ".save(",
            "save_",
            "release_claim",
            "release_stale",
            "release_lock",
            "release_lease",
            "heal_",
            "mailbox",
            "send_",
            "create_dir",
            "set_permissions",
        ] {
            assert!(
                !body.contains(banned),
                "reconcile_report must not call {banned}"
            );
        }
        let tick = include_str!("maintenance_schedule.rs");
        assert_eq!(tick.matches("reconcile_report::lines").count(), 1);
        let call = tick.find("reconcile_report::lines").unwrap();
        let guard = tick[..call].rfind("fn full_tick_reads").unwrap();
        assert!(tick[guard..call].contains("if hook {\n        return Vec::new();"));
    }
}
