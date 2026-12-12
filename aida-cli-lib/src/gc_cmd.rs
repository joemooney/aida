//! `aida gc`: a dry-run report of reclaimable worktrees and build folders.
//! It removes nothing and never reads or moves the scheduled scan cursor.
// trace:TASK-4324 | ai:claude
#[path = "gc_cmd_args.rs"]
mod gc_cmd_args;
use crate::cmdkit::{CmdPolicy, CommandReg, DispatchCtx, Handler};
use crate::worktree_lifecycle_gc::{self as lifecycle, Scan};
use anyhow::{Context, Result};
use clap::{CommandFactory, FromArgMatches};
use gc_cmd_args::GcArgs;
use serde_json::{json, Value};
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

fn report(main: &Path, invoking: &Path) -> Result<Value> {
    let default =
        crate::resolve_default_branch_ref(main).context("cannot resolve default branch")?;
    // Never the scheduled order, so the weekly cursor is neither read nor moved.
    let scan = lifecycle::scan(main, invoking, &default, false)?;
    Ok(json!({ "dry_run": true, "worktrees_and_build_folders": section(&scan) }))
}

fn render(report: &Value) -> String {
    let s = &report["worktrees_and_build_folders"];
    let bytes = s["reclaimable_bytes"]
        .as_u64()
        .map_or_else(|| "unknown".into(), |n| n.to_string());
    let mut out = format!(
        "Worktrees and build folders (dry run: nothing removed; sessions are not in this report yet)\n  {} eligible; {bytes} bytes reclaimable; {} uninspected\n",
        s["eligible"], s["uninspected"]
    );
    for path in s["eligible_items"].as_array().into_iter().flatten() {
        out += &format!("  eligible {}\n", path.as_str().unwrap_or_default());
    }
    for row in s["kept"].as_array().into_iter().flatten() {
        let text = |key: &str| row[key].as_str().unwrap_or_default().to_owned();
        out += &format!("  kept {}: {}\n", text("path"), text("reason"));
    }
    out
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
            assert!(text.contains("sessions are not in this report yet"));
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
}
