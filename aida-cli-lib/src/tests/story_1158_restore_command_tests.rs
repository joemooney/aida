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
    ["claude", "codex"].map(|v| crate::test_exec::write_executable(&base.join(v), "#!/bin/sh\necho \"$PWD $AIDA_AGENT_NAME $* seat=$AIDA_ROTATION_SEAT grant=$AIDA_SESSION_GRANT\" >> \"$0.log\"\n"));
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

/// `aida agent new <vendor> --rotate --no-exec <args>`: what it printed, or the refusal.
fn dry(vendor: &str, args: &str) -> Result<Vec<String>, String> {
    launch(vendor, &format!("--no-exec {args}"))
}

/// `aida agent new <vendor> --rotate <args>`, parsed and dispatched.
#[rustfmt::skip]
fn launch(vendor: &str, args: &str) -> Result<Vec<String>, String> {
    super::PRINTED.with(|p| p.borrow_mut().clear());
    let argv = format!("aida agent new {vendor} --rotate {args}");
    let cli = crate::TEST_CLI.try_parse_from(argv.split_whitespace()).map_err(|e| e.to_string())?;
    let AgentArgs { inner: crate::cli::AgentCommand::New { command: Some(command), .. } } = cli.command.registered::<AgentArgs>() else {
        panic!("expected agent new");
    };
    dispatch_agent_new(&command, false).map(|()| super::PRINTED.with(|p| p.take())).map_err(|e| format!("{e:#}"))
}

/// The role entry of a living shell `pid` for advisor, with `conversation`.
fn shell(pid: u32, conversation: Option<&str>) -> AgentRegistryEntry {
    let mut row = talking(&format!("shell-{pid}"), pid, "role:advisor", "advisor", 0);
    (row.agent_type, row.source, row.native_session_id) = (
        "shell".into(),
        "role-enter".into(),
        conversation.map(Into::into),
    );
    row
}

/// The shell this test runs in, as `aida role enter` records it.
fn own_shell() -> u32 {
    aida_core::liveness::walk_ancestor_pids(std::process::id())[1]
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
    conversation(&fx);
    let got = ["codex", "claude"].map(|vendor| {
        let row = seat(&fx, vendor, "r1", 11, 0);
        store(&fx.project, std::slice::from_ref(&row), &[]);
        let seen = row.last_active_at.to_rfc3339();
        (dry(vendor, "--resume latest"), vec![format!("restoring adv-1 (advisor, {vendor}), last seen {seen}, in {}", fx.wt.display()), "the checks passed; --no-exec starts nothing".into()])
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
    let cases: [(&str, Option<&[&str]>, Vec<AgentRegistryEntry>, &str, &str); 11] = [
        ("codex", advisor, vec![old.clone(), new], "--resume latest", "agent adv-1 (pid 12) is the holder to restore and is still running"),
        ("codex", advisor, vec![old.clone()], "--resume adv-1", "1 agent registry file(s) could not be read"),
        ("codex", advisor, vec![old.clone()], "--resume adv-1 --role product", "drop `--role` and `--seat`"),
        ("codex", None, vec![gone.clone()], "--resume adv-1", "cannot launch child seat `advisor`"),
        ("codex", Some(&["product"]), vec![old.clone()], "--resume adv-1", "cannot launch child seat `advisor`"),
        ("codex", advisor, vec![gone], "--resume adv-1", "is gone, so it is not restored"),
        ("claude", advisor, vec![seat(&fx, "claude", "r3", 13, 0)], "--resume adv-1", CONV),
        ("codex", advisor, vec![delegating], "--resume adv-1", "reviewer"),
        ("codex", advisor, vec![old.clone()], "", "`--rotate` takes `--no-exec` only with `--resume`"),
        ("codex", advisor, vec![old.clone(), shell(12, None)], "--resume adv-1", "another terminal that entered the role: close it"),
        ("codex", advisor, vec![old.clone(), shell(own_shell(), Some(CONV))], "--resume adv-1", "holds the same conversation and is still running"),
    ];
    for (i, (vendor, delegable, rows, args, want)) in cases.into_iter().enumerate() {
        let _ = std::fs::remove_dir_all(crate::agent_registry::agents_dir(&fx.project));
        store(&fx.project, &rows, &[(12, Alive), (own_shell(), Alive)]);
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

/// The claude conversation of the seat in `wt`.
fn conversation(fx: &Fx) {
    let transcripts = crate::session::claude_project_dir(&fx.wt).unwrap();
    std::fs::create_dir_all(&transcripts).unwrap();
    std::fs::write(transcripts.join(format!("{CONV}.jsonl")), "{}\n").unwrap();
}

/// A real restore of `latest`: its start line, and generation 1 as
/// `<directory> <handle> <arguments>`.
#[rustfmt::skip]
fn start(fx: &Fx, vendor: &str) -> Result<(String, String), String> {
    start_with(fx, vendor, "")
}

/// [`start`] with `extra` arguments.
#[rustfmt::skip]
fn start_with(fx: &Fx, vendor: &str, extra: &str) -> Result<(String, String), String> {
    let _serial = crate::agent_rotation::supervisor_test_lock();
    let printed = launch(vendor, &format!("--resume latest --no-title --no-context --no-prompt {extra}"))?;
    let log = std::fs::read_to_string(fx.project.with_file_name(format!("{vendor}.log"))).unwrap_or_default();
    Ok((printed.concat(), log.lines().filter(|line| line.contains(CONV)).last().unwrap_or_default().into()))
}

/// From argv to a real start, run from another directory: generation 1
/// resumes the row's conversation in the row's directory under the row's
/// handle and role. It binds, so no launcher reservation came before. (A
/// codex start probes its seat with the built `aida`: the real test.)
#[test]
#[rustfmt::skip]
fn story_1158_a_restore_starts_from_its_row() {
    let (vendor, id) = ("claude", "r1");
    let Some(fx) = &fixture() else { return };
        let _env = grant(fx, Some(&["advisor"]));
        conversation(fx);
        // In the guide's order: the shell entered the role first.
        store(&fx.project, &[seat(fx, vendor, id, 11, 0), shell(own_shell(), None)], &[(own_shell(), Alive)]);
        let (printed, generation) = start(fx, vendor).unwrap();
        assert!(printed.starts_with(&format!("restoring adv-1 (advisor, {vendor})")), "{printed}");
        let at = format!("{} adv-1 ", fx.wt.display());
        assert!(generation.starts_with(&at) && generation.contains(&format!("--resume {CONV}")), "{vendor}: {generation}");
        let rows = crate::agent_registry::load_entries(&fx.project).into_iter().map(|(_, row)| row);
        let restored = rows.filter(|row| row.resumed_from.as_deref() == Some(id)).map(|row| (row.name, row.role)).collect::<Vec<_>>();
        assert_eq!(restored, [(Some("adv-1".into()), Some("advisor".into()))], "{vendor}");
}

/// A crashed rotation left its relay run open: a dead controller does not
/// block the restore, which gets the run's two unread messages; a living or
/// unknown controller refuses it.
#[test]
#[rustfmt::skip]
fn story_1158_a_crashed_rotations_run_blocks_only_while_its_controller_may_live() {
    use crate::relay_mail::{self as relay, reuse_tests::{held_lock, recorded, seen_by}};
    let mut got = Vec::new();
    for controller in ["dead", "live", "unknown"] {
        let Some(fx) = fixture() else { return };
        let _env = grant(&fx, Some(&["advisor"]));
        conversation(&fx);
        store(&fx.project, &[seat(&fx, "claude", "r1", 11, 0)], &[]);
        let lock = held_lock(&fx.project, "old.lock");
        let old = relay::bind(&fx.project, "adv-1", std::process::id(), &lock.path, relay::PROTOCOL).unwrap();
        recorded(&fx.project, &aida_core::mailbox_delivery::RecipientUuid::parse(&old.run).unwrap(), &[("m1", "adv-1"), ("m2", "adv-1")]);
        let mut run = relay::load_run(&fx.project, &old.run).unwrap().unwrap();
        match controller {
            "dead" => run.controller.boot_id = Some(uuid::Uuid::new_v4().to_string()),
            "unknown" => run.controller.pid_namespace = Some(1),
            _ => {}
        }
        relay::write_run(&fx.project, &run).unwrap();
        let started = start(&fx, "claude").map(|(_, generation)| !generation.is_empty());
        let run = crate::agent_handle::load_reservation(&fx.project, "adv-1").unwrap().recipient_id;
        let held = started.as_ref().is_err_and(|e| e.contains("relay label `adv-1` is in use by relay run"));
        got.push((controller, started.is_ok_and(|s| s), held, run != old.run, seen_by(&fx.project, "adv-1", &run).0));
    }
    assert_eq!(got, [("dead", true, false, true, 2), ("live", false, true, false, 2), ("unknown", false, true, false, 2)]);
}

/// The own shell's role entry is excepted only on full evidence: with an
/// Unknown verdict, without a process identity, under the seat's handle, or
/// as a living vendor session of the seat (the restore typed inside another
/// advisor) it refuses the restore, and nothing starts.
#[test]
#[rustfmt::skip]
fn story_1158_the_own_shell_is_excepted_only_on_full_evidence() {
    use aida_core::proc_identity::{UnknownReason::NamespaceMismatch, Verdict::ForeignUnknown};
    let mut got = Vec::new();
    for case in ["unknown", "no identity", "same handle", "vendor session"] {
        let Some(fx) = fixture() else { return };
        let _env = grant(&fx, Some(&["advisor"]));
        conversation(&fx);
        let mut own = shell(own_shell(), None);
        let verdict = match case {
            "unknown" => ForeignUnknown(NamespaceMismatch),
            "no identity" => { (own.pid_start, own.pid_namespace) = (None, None); Alive }
            "same handle" => { own.name = Some("adv-1".into()); Alive }
            _ => { (own.source, own.agent_type, own.name) = ("agent-launcher".into(), "claude".into(), Some("adv-2".into())); Alive }
        };
        store(&fx.project, &[seat(&fx, "claude", "r1", 11, 0), own], &[(own_shell(), verdict)]);
        got.push((case, start(&fx, "claude").is_err(), std::fs::read_to_string(fx.project.with_file_name("claude.log")).is_err()));
    }
    assert_eq!(got, [("unknown", true, true), ("no identity", true, true), ("same handle", true, true), ("vendor session", true, true)]);
}

/// A restore keeps the row's custom seat and its delegate seats against a
/// typed `--delegate-seat`: the child grant delegates reviewer only.
#[test]
#[rustfmt::skip]
fn story_1158_a_restore_keeps_the_rows_seat_and_delegation() {
    let Some(fx) = fixture() else { return };
    let _env = grant(&fx, Some(&["advisor", "implementer", "reviewer"]));
    conversation(&fx);
    let row = AgentRegistryEntry { seat: Some("s-custom".into()), delegate_seats: vec!["reviewer".into()], ..seat(&fx, "claude", "r1", 11, 0) };
    store(&fx.project, &[row], &[]);
    let (_, generation) = start_with(&fx, "claude", "--delegate-seat implementer").unwrap();
    let child = crate::gate::seat_authority::read_grant(generation.rsplit("grant=").next().unwrap()).unwrap();
    let rows = crate::agent_registry::load_entries(&fx.project).into_iter().map(|(_, row)| row);
    let seats = rows.filter(|row| row.resumed_from.as_deref() == Some("r1")).map(|row| row.seat).collect::<Vec<_>>();
    assert_eq!((child.delegable_seats, generation.contains(" seat=s-custom "), seats), (vec!["reviewer".to_string()], true, vec![Some("s-custom".into())]));
}

/// What a restore with `extra` arguments records as the new row's description;
/// the crashed seat's row says "keeps the queue". None in the parent process.
// trace:BUG-3037 | ai:claude
#[rustfmt::skip]
fn restored_description(extra: &str) -> Option<Vec<Option<String>>> {
    let fx = fixture()?;
    let _env = grant(&fx, Some(&["advisor"]));
    conversation(&fx);
    store(&fx.project, &[AgentRegistryEntry { description: Some("keeps the queue".into()), ..seat(&fx, "claude", "r1", 11, 0) }], &[]);
    start_with(&fx, "claude", extra).unwrap();
    let rows = crate::agent_registry::load_entries(&fx.project).into_iter().map(|(_, row)| row);
    Some(rows.filter(|row| row.resumed_from.as_deref() == Some("r1")).map(|row| row.description).collect())
}

// BUG-3037: nothing asks for a description; a restore keeps the row's.
#[test]
fn bug_3037_a_restore_keeps_the_crashed_seats_description() {
    let Some(got) = restored_description("") else {
        return;
    };
    assert_eq!(got, [Some("keeps the queue".to_string())]);
}

// BUG-3037: a description given on the command line wins over the row's.
#[test]
fn bug_3037_a_typed_description_wins_over_the_rows() {
    let Some(got) = restored_description("--description typed") else {
        return;
    };
    assert_eq!(got, [Some("typed".to_string())]);
}
