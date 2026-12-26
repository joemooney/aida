//! `aida agent new <vendor> --rotate --resume <target> --no-exec`: the checks
//! of a restore, through the command. trace:STORY-HOME-1158 | ai:claude

use super::tests::{store, talking};
use crate::agent_launch::{dispatch_agent_new, AgentArgs};
use crate::{agent_registry::AgentRegistryEntry, gate::test_support::AmbientGuard};
use aida_core::proc_identity::Verdict::Alive;
use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
};

const CONV: &str = "018f0000-0000-7000-8000-000000000001";

#[rustfmt::skip]
struct Fx { _tmp: tempfile::TempDir, project: PathBuf, wt: PathBuf, path: String }

/// A project with a seat directory `wt`, run from another directory of it;
/// none in the parent of the isolated test.
#[rustfmt::skip]
fn fixture() -> Option<Fx> {
    if aida_testkit::test_env::run_path_isolated_test_in_scratch() {
        return None;
    }
    let tmp = tempfile::tempdir().unwrap();
    let (base, mkdir) = (tmp.path().canonicalize().unwrap(), |dir| std::fs::create_dir_all(dir).unwrap());
    let (project, wt) = (base.join("project"), base.join("project/wt"));
    [project.join(".aida"), wt.clone(), project.join("other")].map(mkdir);
    std::fs::write(project.join(".aida/config.toml"), "").unwrap();
    std::env::set_current_dir(project.join("other")).unwrap(); // trace:STORY-HOME-1158 | ai:claude
    ["claude", "codex"].map(|v| crate::test_exec::write_executable(&base.join(v), "#!/bin/sh\nexit 0\n"));
    Some(Fx { _tmp: tmp, project, wt, path: format!("{}:/usr/bin:/bin", base.display()) })
}

/// The parent grant: `delegable` from a fresh operator grant, or none. The
/// isolated test runs under its own temporary HOME.
#[rustfmt::skip]
fn grant(fx: &Fx, delegable: Option<&[&str]>) -> AmbientGuard {
    let extra = [("PATH", Some(fx.path.as_str())), ("AIDA_QUIET", Some("1"))];
    delegable.map_or_else(|| AmbientGuard::hermetic_and(&fx.project, None, &extra), |seats| AmbientGuard::hermetic_with_seat_and(&fx.project, "operator", seats, &extra))
}

/// A crashed advisor seat `adv-1` of `vendor` in `wt`.
fn seat(fx: &Fx, vendor: &str, id: &str, pid: u32, secs: i64) -> AgentRegistryEntry {
    let mut row = talking(id, pid, "adv-1", "advisor", secs);
    (row.agent_type, row.worktree_path) = (vendor.into(), fx.wt.clone());
    row.native_session_id = Some(CONV.into());
    row
}

/// `aida agent new <vendor> --rotate --no-exec <args>`, parsed and
/// dispatched: what the dry restore printed, or the refusal.
#[rustfmt::skip]
fn dry(vendor: &str, args: &str) -> Result<Vec<String>, String> {
    super::PRINTED.with(|p| p.borrow_mut().clear());
    let argv = format!("aida agent new {vendor} --rotate --no-exec {args}");
    let cli = crate::TEST_CLI.try_parse_from(argv.split_whitespace()).map_err(|e| e.to_string())?;
    let AgentArgs { inner: crate::cli::AgentCommand::New { command: Some(command), .. } } = cli.command.registered::<AgentArgs>() else {
        panic!("expected agent new");
    };
    dispatch_agent_new(&command, false).map(|()| super::PRINTED.with(|p| p.take())).map_err(|e| format!("{e:#}"))
}

/// Every file under `dir`, with its contents.
#[rustfmt::skip]
fn files(dir: &Path) -> BTreeMap<PathBuf, Vec<u8>> {
    let entries = std::fs::read_dir(dir).into_iter().flatten().map(Result::unwrap);
    entries.flat_map(|e| match e.file_type().unwrap().is_dir() {
        true => files(&e.path()),
        false => BTreeMap::from([(e.path(), std::fs::read(e.path()).unwrap())]),
    }).collect()
}

/// `--resume latest` without `--role`, from another directory of an
/// operator shell with a pipe as stdin: a dry restore names the row's handle, role,
/// vendor, last activity and directory, and says it starts nothing.
#[test]
#[rustfmt::skip]
fn story_1158_the_dry_restore_names_the_rows_seat_and_directory() {
    let Some(fx) = fixture() else { return };
    let _env = grant(&fx, Some(&["advisor"]));
    let transcripts = crate::session::claude_project_dir(&fx.wt).unwrap();
    std::fs::create_dir_all(&transcripts).unwrap();
    std::fs::write(transcripts.join(format!("{CONV}.jsonl")), "{}\n").unwrap();
    let got = ["codex", "claude"].map(|vendor| {
        let row = seat(&fx, vendor, "r1", 11, 0);
        store(&fx.project, std::slice::from_ref(&row), &[]);
        let seen = row.last_active_at.to_rfc3339();
        (dry(vendor, "--resume latest"), vec![format!("restoring adv-1 (advisor, {vendor}), last seen {seen}, in {}", fx.wt.display()), "the checks passed; this version does not start a restore yet".into()])
    });
    got.into_iter().for_each(|(got, want)| assert_eq!(got, Ok(want)));
}

/// Each refusal of a restore, through the command, leaves every file
/// under `.aida` as it was.
#[test]
#[rustfmt::skip]
fn story_1158_every_refusal_of_a_restore_writes_nothing() {
    let Some(fx) = fixture() else { return };
    let (old, new) = (seat(&fx, "codex", "r1", 11, 0), seat(&fx, "codex", "r2", 12, 60));
    let gone = AgentRegistryEntry { worktree_path: fx.project.join("gone"), ..old.clone() };
    let delegating = AgentRegistryEntry { delegate_seats: vec!["reviewer".into()], ..old.clone() };
    let advisor: Option<&[&str]> = Some(&["advisor"]);
    let cases: [(&str, Option<&[&str]>, Vec<AgentRegistryEntry>, &str, &str); 9] = [
        ("codex", advisor, vec![old.clone(), new], "--resume latest", "agent adv-1 (pid 12) is the holder to restore and is still running"),
        ("codex", advisor, vec![old.clone()], "--resume adv-1", "1 agent registry file(s) could not be read"),
        ("codex", advisor, vec![old.clone()], "--resume adv-1 --role product", "drop `--role` and `--seat`"),
        ("codex", None, vec![gone.clone()], "--resume adv-1", "cannot launch child seat `advisor`"),
        ("codex", Some(&["product"]), vec![old.clone()], "--resume adv-1", "cannot launch child seat `advisor`"),
        ("codex", advisor, vec![gone], "--resume adv-1", "is gone, so it is not restored"),
        ("claude", advisor, vec![seat(&fx, "claude", "r3", 13, 0)], "--resume adv-1", CONV),
        ("codex", advisor, vec![delegating], "--resume adv-1", "reviewer"),
        ("codex", advisor, vec![old.clone()], "", "`--rotate` takes `--no-exec` only with `--resume`"),
    ];
    for (i, (vendor, delegable, rows, args, want)) in cases.into_iter().enumerate() {
        let _ = std::fs::remove_dir_all(crate::agent_registry::agents_dir(&fx.project));
        store(&fx.project, &rows, &[(12, Alive)]);
        if i == 1 {
            std::fs::write(crate::agent_registry::agents_dir(&fx.project).join("bad.toml"), "not toml").unwrap();
        }
        let _env = grant(&fx, delegable);
        let before = files(&fx.project.join(".aida"));
        let refused = dry(vendor, args).unwrap_err();
        assert!(refused.contains(want), "case {i}: {refused}");
        assert_eq!(files(&fx.project.join(".aida")), before, "case {i}");
    }
}
