//! `aida gc`: a dry-run report of reclaimable worktrees, build folders and
//! finished sessions. It removes, releases, mails and fetches nothing and
//! never reads or moves the scheduled scan cursor.
// trace:TASK-4324 | ai:claude
#[path = "gc_cmd_args.rs"]
mod gc_cmd_args;
use crate::cmdkit::{CmdPolicy, CommandReg, DispatchCtx, Handler};
use crate::session_reap::ReapReport;
use crate::worktree_lifecycle_gc::{self as lifecycle, Scan};
use anyhow::{Context, Result};
use clap::{CommandFactory, FromArgMatches};
use gc_cmd_args::GcArgs;
use serde_json::{json, Value};
use std::collections::BTreeSet;
use std::path::Path;

pub(crate) static GC: CommandReg = CommandReg {
    name: "gc",
    help_after: "worktree",
    command: GcArgs::command,
    policy: |_| CmdPolicy {
        stakeholder: crate::stakeholder_role::StakeholderAction::Read,
        per_write_auto_push: false,
        skip_role_restore_prompt: true,
        team_identity_write: false,
    },
    run: Handler::Early(run),
};

/// The byte total is known only when every eligible size is complete and
/// nothing was left uninspected; a partial sum is never a total.
fn section(scan: &Scan) -> Value {
    let eligible: Vec<_> = scan.rows.iter().filter(|r| r.eligible).collect();
    let bytes = (scan.remaining == 0)
        .then(|| {
            eligible.iter().try_fold(0_u64, |sum, r| {
                sum.checked_add(r.bytes).filter(|_| r.bytes_complete)
            })
        })
        .flatten();
    let kept = scan.rows.iter().filter(|r| !r.eligible);
    json!({
        "eligible": eligible.len(),
        "reclaimable_bytes": bytes,
        "uninspected": scan.remaining,
        "eligible_items": eligible.iter().map(|r| r.path.display().to_string()).collect::<Vec<_>>(),
        "kept": kept.map(|r| json!({ "path": r.path.display().to_string(), "reason": r.reason })).collect::<Vec<_>>(),
    })
}

/// The reap scan's verdicts as the report shows them. A row whose PR state
/// would have decided it is kept: the preview never asks the forge (that can
/// fetch). The reap report has no sizes, so reclaimable bytes are unknown
/// (`null`), never estimated.
// trace:TASK-4324 | ai:claude
fn sessions_section(report: &ReapReport, asked: &BTreeSet<u32>) -> Value {
    let unknown_pr = |scope: &str| {
        crate::status_prs::parse_pr_scope(scope)
            .and_then(|pr| u32::try_from(pr).ok())
            .is_some_and(|pr| asked.contains(&pr))
    };
    let kept = report.skipped.iter().chain(&report.unknown_owner).map(|r| {
        let reason = match unknown_pr(&r.scope) {
            true => "PR state unknown (no fetch in preview)",
            false => r.reason.as_str(),
        };
        json!({ "session": r.session, "reason": reason })
    });
    json!({
        "reapable": report.reapable.len(),
        "releasable": report.releasable.len(),
        // trace:TASK-4324 | ai:claude
        "reclaimable_bytes": Value::Null,
        "kept": kept.collect::<Vec<_>>(),
        "unshipped_work": report.unshipped_work.iter()
            .map(|w| json!({ "spec": w.spec_id, "branch": w.branch })).collect::<Vec<_>>(),
    })
}

// trace:TASK-4324 | ai:claude
fn sessions(main: &Path, scan: impl FnOnce(&Path) -> (ReapReport, BTreeSet<u32>)) -> Value {
    let leases = aida_core::liveness::leases_dir(main);
    let scanned = match leases.exists() {
        true => std::fs::read_dir(&leases).map(drop),
        false => Ok(()),
    }
    .map_err(|e| format!("cannot read {}: {e}", leases.display()))
    .and_then(|()| {
        std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| scan(main)))
            .map_err(|_| "the session scan stopped unexpectedly".to_owned())
    });
    match scanned {
        Ok((report, asked)) => sessions_section(&report, &asked),
        Err(reason) => json!({ "unavailable": reason }),
    }
}

fn report(main: &Path, invoking: &Path) -> Result<Value> {
    let default =
        crate::resolve_default_branch_ref(main).context("cannot resolve default branch")?;
    // Never the scheduled order, so the weekly cursor is neither read nor moved.
    let scan = lifecycle::scan(main, invoking, &default, false)?;
    let sessions = sessions(main, crate::session_reap::scan_reapable_preview);
    Ok(
        json!({ "dry_run": true, "worktrees_and_build_folders": section(&scan), "sessions": sessions }),
    )
}

// trace:TASK-4324 | ai:claude
fn render_sessions(s: &Value) -> String {
    let head = "Sessions (dry run: nothing reaped, released or mailed)";
    if let Some(reason) = s["unavailable"].as_str() {
        return format!("{head}\n  unavailable: {reason}\n");
    }
    let bytes = s["reclaimable_bytes"]
        .as_u64()
        .map_or_else(|| "unknown".into(), |n| n.to_string());
    let mut out = format!(
        "{head}\n  {} reapable; {} releasable; {bytes} bytes reclaimable\n",
        s["reapable"], s["releasable"]
    );
    let text = |row: &Value, key: &str| row[key].as_str().unwrap_or_default().to_owned();
    for row in s["kept"].as_array().into_iter().flatten() {
        out += &format!("  kept {}: {}\n", text(row, "session"), text(row, "reason"));
    }
    for row in s["unshipped_work"].as_array().into_iter().flatten() {
        out += &format!(
            "  unshipped {} on {}\n",
            text(row, "spec"),
            text(row, "branch")
        );
    }
    out
}

fn render(report: &Value) -> String {
    let s = &report["worktrees_and_build_folders"];
    let bytes = s["reclaimable_bytes"]
        .as_u64()
        .map_or_else(|| "unknown".into(), |n| n.to_string());
    let mut out = format!(
        "Worktrees and build folders (dry run: nothing removed)\n  {} eligible; {bytes} bytes reclaimable; {} uninspected\n",
        s["eligible"], s["uninspected"]
    );
    for path in s["eligible_items"].as_array().into_iter().flatten() {
        out += &format!("  eligible {}\n", path.as_str().unwrap_or_default());
    }
    for row in s["kept"].as_array().into_iter().flatten() {
        let text = |key: &str| row[key].as_str().unwrap_or_default().to_owned();
        out += &format!("  kept {}: {}\n", text("path"), text("reason"));
    }
    out + &render_sessions(&report["sessions"])
}

fn run(matches: &clap::ArgMatches, _ctx: &DispatchCtx) -> Result<()> {
    let args = GcArgs::from_arg_matches(matches)?;
    let invoking = crate::find_project_root()?;
    let main = crate::worktree_gc::main_worktree_root_from(&invoking);
    let report = report(&main, &invoking)?;
    let pinned = crate::output_format_override();
    if args.json || matches!(pinned, Some(crate::OutputFormat::Json)) {
        println!("{}", serde_json::to_string_pretty(&report)?);
    } else {
        print!("{}", render(&report));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::worktree_lifecycle_gc::tests::{fixture, git_ok, lease, linked};

    fn state(main: &Path) -> Vec<String> {
        let mut sessions: Vec<String> = std::fs::read_dir(aida_core::liveness::leases_dir(main))
            .unwrap()
            .map(|e| e.unwrap().path())
            .map(|p| format!("{}={:?}", p.display(), std::fs::read_to_string(&p).ok()))
            .collect();
        sessions.sort();
        vec![
            git_ok(main, &["for-each-ref"]),
            git_ok(main, &["worktree", "list", "--porcelain"]),
            sessions.join("\n"),
            format!(
                "{:?}",
                std::fs::read_to_string(main.join(".aida/worktree-gc-cursor.json")).ok()
            ),
        ]
    }

    // trace:TASK-4324 | ai:claude
    #[test]
    fn gc_cmd_reports_eligible_and_kept_and_writes_nothing() {
        let (_tmp, main) = fixture();
        let clean = linked(&main, "clean");
        let dirty = linked(&main, "dirty");
        std::fs::write(dirty.join("untracked"), "keep me").unwrap();
        lease(&main, "elsewhere", &main.with_file_name("elsewhere"));
        let cursor = main.join(".aida/worktree-gc-cursor.json");
        std::fs::write(&cursor, serde_json::to_vec(&clean).unwrap()).unwrap();
        for scheduled in [None, Some("1")] {
            let _env = crate::test_env::EnvVarsGuard::apply(&[("AIDA_SCHEDULE_CHILD", scheduled)]);
            let before = state(&main);
            let report = report(&main, &main).unwrap();
            assert_eq!(state(&main), before, "aida gc wrote state");
            let s = &report["worktrees_and_build_folders"];
            assert_eq!(s["eligible"], 1, "{report}");
            assert_eq!(s["eligible_items"][0], clean.display().to_string());
            assert_eq!(s["kept"][0]["path"], dirty.display().to_string());
            assert_eq!(s["kept"][0]["reason"], "uncommitted work", "{report}");
            let bytes = s["reclaimable_bytes"].as_u64().expect("complete total");
            let text = render(&report);
            assert!(
                text.contains(&format!(
                    "1 eligible; {bytes} bytes reclaimable; 0 uninspected"
                )),
                "{text}"
            );
            assert!(text.contains(&format!("kept {}: uncommitted work", dirty.display())));
            assert!(text.contains("Sessions (dry run: nothing reaped, released or mailed)"));
            assert!(clean.is_dir() && dirty.is_dir());
        }
    }

    // trace:TASK-4324 | ai:claude
    #[test]
    fn gc_cmd_incomplete_or_uninspected_total_is_unknown() {
        let (_tmp, main) = fixture();
        let default = "origin/main";
        linked(&main, "clean");
        let complete = lifecycle::scan(&main, &main, default, false).unwrap();
        assert!(section(&complete)["reclaimable_bytes"].is_u64());
        let mut incomplete = lifecycle::scan(&main, &main, default, false).unwrap();
        incomplete.rows[0].bytes_complete = false;
        let mut uninspected = lifecycle::scan(&main, &main, default, false).unwrap();
        uninspected.remaining = 1;
        for scan in [incomplete, uninspected] {
            let report = json!({ "worktrees_and_build_folders": section(&scan) });
            assert!(report["worktrees_and_build_folders"]["reclaimable_bytes"].is_null());
            assert!(
                render(&report).contains("unknown bytes reclaimable"),
                "{report}"
            );
        }
    }

    /// Every file under `root` with its bytes. Git's index stat cache is left
    /// out: `git status` may refresh it, which changes no content.
    fn tree(root: &Path) -> std::collections::BTreeMap<std::path::PathBuf, Vec<u8>> {
        let mut out = std::collections::BTreeMap::new();
        let mut dirs = vec![root.to_path_buf()];
        while let Some(dir) = dirs.pop() {
            for path in std::fs::read_dir(&dir).unwrap().map(|e| e.unwrap().path()) {
                if path.is_dir() {
                    dirs.push(path);
                } else if path.file_name().is_some_and(|n| n != "index") {
                    out.insert(path.clone(), std::fs::read(&path).unwrap_or_default());
                }
            }
        }
        out
    }

    fn write_lease(main: &Path, id: &str, scope: &str, tree: &Path, extra: Value) {
        let mut v = json!({
            "id": id, "scope": scope, "slug": id, "owner": "test", "worktree_path": tree,
            "branch": "", "started_at": "2026-10-03T00:00:00Z",
            "hostname": crate::coordination::hostname(),
            "pid_namespace": aida_core::pid_observer::current_pid_namespace(),
        });
        extra
            .as_object()
            .unwrap()
            .iter()
            .for_each(|(k, x)| v[k] = x.clone());
        let lease: crate::SessionLease = serde_json::from_value(v).unwrap();
        std::fs::create_dir_all(aida_core::liveness::leases_dir(main)).unwrap();
        let text = toml::to_string_pretty(&lease).unwrap();
        std::fs::write(crate::lease_path(main, id), text).unwrap();
    }

    fn dead_pid() -> Value {
        let mut child = std::process::Command::new("sleep")
            .arg("30")
            .spawn()
            .unwrap();
        let (pid, identity) = (
            child.id(),
            crate::process_probe::process_start_identity(child.id()),
        );
        child.kill().unwrap();
        child.wait().unwrap();
        json!({ "active_pid": pid, "active_pid_start_time": identity,
                "creator_pid": pid, "creator_pid_start_time": identity })
    }

    /// One reapable session (finished spec, merged, dead), one live session,
    /// one dead lease on the main checkout, and an ended reviewer whose PR
    /// state only the forge could tell: counted and explained, nothing changed.
    // trace:TASK-4324 | ai:claude
    #[cfg(unix)]
    #[test]
    fn gc_cmd_sessions_section_counts_and_explains_and_changes_nothing() {
        let (tmp, main) = fixture();
        let store = main.join(".aida-store");
        std::fs::create_dir_all(&store).unwrap();
        aida_core::git_ops::init(&store).unwrap();
        aida_core::git_ops::configure_user(&store, "Test", "test@example.com").unwrap();
        std::fs::write(main.join(".git/info/exclude"), "/.aida-store/\n").unwrap();
        std::fs::create_dir_all(main.join(".aida")).unwrap();
        std::fs::write(
            main.join(".aida/config.toml"),
            "store_path = \".aida-store\"\n",
        )
        .unwrap();
        let mut done = aida_core::Requirement::new("done".into(), "body".into());
        done.spec_id = Some("TASK-1".into());
        done.status = aida_core::RequirementStatus::Completed;
        let backend = crate::test_env::home_fixture_backend(&store).unwrap();
        aida_core::DatabaseBackend::add_requirement(&backend, done).unwrap();
        let finished = linked(&main, "finished");
        let mut ended = dead_pid();
        ended["branch"] = json!("finished");
        write_lease(&main, "a0000000dead", "TASK-1", &finished, ended);
        let busy = linked(&main, "busy");
        let me = std::process::id();
        let alive = json!({ "branch": "busy", "active_pid": me,
            "active_pid_start_time": crate::process_probe::process_start_identity(me) });
        write_lease(&main, "a000000a11fe", "TASK-2", &busy, alive);
        let mut protected = dead_pid();
        protected["branch"] = json!("main");
        write_lease(&main, "a0000000aa1a", "harness", &main, protected);
        let review = linked(&main, "review/pr-7");
        let mut reviewer = dead_pid();
        for (k, x) in [
            ("branch", json!("review/pr-7")),
            ("role", json!("reviewer")),
            ("review_verb", json!(true)),
            (
                "pr_head_sha",
                json!(git_ok(&review, &["rev-parse", "HEAD"])),
            ),
        ] {
            reviewer[k] = x;
        }
        write_lease(&main, "a00000000007", "PR-7", &review, reviewer);

        // Any store read builds the store's read cache and id dispenser on
        // first use; build them first so only what gc itself changes shows.
        crate::status_prs::all_requirement_summaries(&main);
        crate::session_reap::finished_scopes(&main, &["TASK-1".into()]);
        let before = tree(tmp.path());
        let report = report(&main, &main).unwrap();
        let after = tree(tmp.path());
        let changed: Vec<_> = after
            .iter()
            .filter(|(p, b)| before.get(*p) != Some(b))
            .map(|(p, _)| p)
            .chain(before.keys().filter(|p| !after.contains_key(*p)))
            .collect();
        assert!(changed.is_empty(), "aida gc wrote {changed:?}");
        let s = &report["sessions"];
        assert_eq!(
            (s["reapable"].clone(), s["releasable"].clone()),
            (json!(1), json!(1)),
            "{report}"
        );
        let reason = |id: &str| {
            let rows = s["kept"].as_array().unwrap();
            let row = rows.iter().find(|r| r["session"] == id);
            row.map(|r| r["reason"].as_str().unwrap().to_owned())
                .unwrap_or_else(|| panic!("{id} kept: {report}"))
        };
        assert!(reason("a000000a11fe").contains("still running"), "{report}");
        assert_eq!(
            reason("a00000000007"),
            "PR state unknown (no fetch in preview)"
        );
        assert!(report["worktrees_and_build_folders"].is_object());
        let text = render(&report);
        assert_eq!(s.get("reclaimable_bytes"), Some(&Value::Null), "{report}");
        assert!(
            text.contains("  1 reapable; 1 releasable; unknown bytes reclaimable\n"),
            "{text}"
        );
        assert!(
            text.contains("  kept a00000000007: PR state unknown (no fetch in preview)\n"),
            "{text}"
        );
        assert!(finished.is_dir() && busy.is_dir() && review.is_dir());
    }

    /// A session scan that cannot run says so; the worktree section stays.
    // trace:TASK-4324 | ai:claude
    #[test]
    fn gc_cmd_sessions_unavailable_keeps_worktree_section() {
        let (_tmp, main) = fixture();
        let leases = aida_core::liveness::leases_dir(&main);
        std::fs::create_dir_all(leases.parent().unwrap()).unwrap();
        std::fs::write(&leases, "not a directory").unwrap();
        let report = report(&main, &main).unwrap();
        let why = report["sessions"]["unavailable"]
            .as_str()
            .expect("unavailable");
        assert!(why.starts_with("cannot read "), "{report}");
        assert!(
            report["worktrees_and_build_folders"]["eligible"].is_u64(),
            "{report}"
        );
        assert!(render(&report).contains(&format!("  unavailable: {why}\n")));
        std::fs::remove_file(&leases).unwrap();
        let panicked = sessions(&main, |_| panic!("scan failed"));
        assert_eq!(
            panicked["unavailable"],
            "the session scan stopped unexpectedly"
        );
    }

    /// Spec-linked work ahead of main is listed by spec and branch.
    // trace:TASK-4324 | ai:claude
    #[test]
    fn gc_cmd_sessions_lists_unshipped_work_by_spec_and_branch() {
        let (_tmp, main) = fixture();
        let item = crate::awaiting_you::UnshippedWorkItem {
            spec_id: "TASK-9".into(),
            branch: "task-9-wip".into(),
            commits_ahead: 2,
            age: "1d".into(),
            recovery: String::new(),
            pr_state: "none".into(),
            pushed: false,
        };
        let report = ReapReport {
            unshipped_work: vec![item],
            ..Default::default()
        };
        let s = sessions(&main, |_| (report, BTreeSet::new()));
        assert_eq!(
            s["unshipped_work"],
            json!([{ "spec": "TASK-9", "branch": "task-9-wip" }])
        );
        assert!(
            render_sessions(&s).contains("  unshipped TASK-9 on task-9-wip\n"),
            "{s}"
        );
    }
}
