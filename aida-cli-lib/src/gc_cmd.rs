// trace:TASK-HOME-2119 | ai:codex
#[path = "gc_cmd_args.rs"]
mod gc_cmd_args;
use crate::cmdkit::{CmdPolicy, CommandReg, DispatchCtx, Handler, StakeholderAction};
use crate::{session_reap, worktree_lifecycle_gc as worktrees};
use anyhow::{Context, Result};
use clap::{CommandFactory, FromArgMatches};
use gc_cmd_args::GcArgs;
use serde_json::{json, Value};
use std::collections::HashSet;
use std::path::Path;

pub(crate) static GC: CommandReg = CommandReg {
    name: "gc",
    help_after: "worktree",
    command: GcArgs::command,
    policy: |_| CmdPolicy {
        stakeholder: StakeholderAction::Read,
        per_write_auto_push: false,
        skip_role_restore_prompt: true,
        team_identity_write: false,
    },
    run: Handler::Early(run),
};

type Item = (String, bool, String);
fn section(name: &str, items: Vec<Item>, bytes: Option<u64>, deferred: usize, json: bool) -> Value {
    let eligible = items.iter().filter(|(_, eligible, _)| *eligible).count();
    let reclaimable_bytes = bytes.filter(|_| deferred == 0);
    if !json {
        let bytes = reclaimable_bytes.map_or_else(|| "unknown".into(), |n| n.to_string());
        println!("{name} dry run: {eligible} eligible, {bytes} reclaimable bytes");
        if deferred > 0 {
            println!("  {deferred} deferred by scan budget");
        }
        for (id, eligible, reason) in &items {
            let status = if *eligible { "eligible" } else { "kept" };
            let id = id.escape_debug();
            println!("  {status} {id}: {}", reason.escape_debug());
        }
    }
    let rows = items
        .into_iter()
        .map(|(id, eligible, reason)| json!({ "id": id, "eligible": eligible, "reason": reason }));
    let items: Vec<_> = rows.collect();
    json!({ "eligible": eligible, "reclaimable_bytes": reclaimable_bytes, "deferred": deferred, "items": items })
}

fn report(main: &Path, invoking: &Path, budgeted: bool, json: bool) -> Result<Value> {
    let _read_only = crate::forge_calls::scope(crate::forge_calls::READ_ONLY);
    let default =
        crate::resolve_default_branch_ref(main).context("cannot resolve default branch")?;
    let (deferred, rows) = worktrees::plan(main, invoking, &default, budgeted, None)?;
    let mut eligible = rows.iter().filter(|r| r.eligible);
    let bytes = eligible.try_fold(0_u64, |sum, r| {
        sum.checked_add(r.bytes).filter(|_| r.bytes_complete)
    });
    let items = rows
        .into_iter()
        .map(|r| (r.path.display().to_string(), r.eligible, r.reason));
    let worktrees = section("Worktrees", items.collect(), bytes, deferred, json);
    let reap = session_reap::scan_reapable_leases(main);
    let paths = reap.reapable.iter().map(|r| Path::new(&r.worktree));
    let mut seen = HashSet::new();
    let mut paths = paths.filter(|p| !p.as_os_str().is_empty() && seen.insert(*p));
    let bytes = paths.try_fold(0_u64, |sum, path| {
        path.is_absolute().then_some(())?;
        sum.checked_add(worktrees::bytes(path).ok()?)
    });
    let retained = reap
        .skipped
        .into_iter()
        .chain(reap.releasable)
        .chain(reap.unknown_owner);
    let items = reap
        .reapable
        .into_iter()
        .chain(retained)
        .map(|r| (r.session, r.verdict == "reap", r.reason));
    let sessions = section("Sessions", items.collect(), bytes, 0, json);
    Ok(json!({ "worktrees": worktrees, "sessions": sessions }))
}

fn run(matches: &clap::ArgMatches, _ctx: &DispatchCtx) -> Result<()> {
    let json = GcArgs::from_arg_matches(matches)?.json;
    let invoking = crate::find_project_root()?;
    let main = crate::worktree_gc::main_worktree_root_from(&invoking);
    let budgeted = crate::doctor_cmd::doctor_running_autonomously(&main);
    let report = report(&main, &invoking, budgeted, json)?;
    if json {
        println!("{}", serde_json::to_string_pretty(&report)?);
    }
    Ok(())
}

#[cfg(test)]
#[test]
fn dry_run_preserves_worktrees_and_leases() {
    use aida_core::DatabaseBackend;
    use std::fs;
    use worktrees::tests::{fixture, linked};
    let (_tmp, main) = fixture();
    let eligible = linked(&main, "eligible");
    let dirty = linked(&main, "dirty");
    let session = linked(&main, "finished");
    fs::write(dirty.join("untracked"), "keep me").unwrap();
    let backend = crate::test_env::home_fixture_backend(&main.join(".aida-store")).unwrap();
    let mut req = aida_core::Requirement::new("Finished work".into(), "body".into());
    req.status = aida_core::RequirementStatus::Completed;
    let req = backend.add_requirement(req).unwrap();
    let lease = crate::lease_path(&main, "finished");
    fs::create_dir_all(lease.parent().unwrap()).unwrap();
    fs::write(
        main.join(".aida/config.toml"),
        "store_path = '.aida-store'\n",
    )
    .unwrap();
    let contents = format!(
        "id = 'finished'\nscope = '{}'\nslug = 'test'\nowner = 'test'\nworktree_path = '{}'\nbranch = 'finished'\nstarted_at = '2020-01-01T00:00:00Z'\nhostname = '{}'\nactive_pid = 2147483647\n",
        req.display_id(), session.display(), crate::coordination::hostname(), // canonical-id
    );
    fs::write(&lease, &contents).unwrap();
    let report = report(&main, &main, false, true).unwrap();
    assert_eq!(report["worktrees"]["eligible"], 1, "{report}");
    assert_eq!(report["sessions"]["eligible"], 1, "{report}");
    assert_eq!(
        report["worktrees"]["items"][0]["reason"],
        "uncommitted work"
    );
    assert_eq!(report["sessions"]["items"][0]["id"], "finished");
    assert_eq!(fs::read_to_string(lease).unwrap(), contents);
    assert!(eligible.is_dir() && session.is_dir());
}
