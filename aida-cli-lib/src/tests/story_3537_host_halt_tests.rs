//! STORY-3537 S1: the host halt gate refuses launches and fails closed.
// trace:STORY-3537 | ai:claude
use super::*;
use crate::host_halt::{self, HaltView, HostHalted};
use std::path::{Path, PathBuf};

const HOST: &str = "halt-test-host";

/// Pretends this thread runs on [`HOST`] until dropped.
struct OnHost;
impl OnHost {
    fn new() -> Self {
        host_halt::TEST_HOST.with(|h| *h.borrow_mut() = Some(HOST.into()));
        OnHost
    }
}
impl Drop for OnHost {
    fn drop(&mut self) {
        host_halt::TEST_HOST.with(|h| *h.borrow_mut() = None);
    }
}

/// A project whose config names `.aida-store`; returns the store.
fn project(dir: &Path) -> PathBuf {
    std::fs::create_dir_all(dir.join(".aida")).unwrap();
    std::fs::write(
        dir.join(".aida/config.toml"),
        "store_path = \".aida-store\"\n",
    )
    .unwrap();
    let store = dir.join(".aida-store");
    std::fs::create_dir_all(store.join("coordination")).unwrap();
    store
}

fn record(host: Option<&str>, extra: &str) -> String {
    let scope = match host {
        Some(h) => format!("scope = \"host\"\nhost = \"{h}\"\n"),
        None => "scope = \"fleet\"\n".into(),
    };
    format!(
        "version = 1\n{scope}actor = \"advisor:fixture\"\nreason = \"incident drill\"\n\
         started_at = \"2026-12-01T00:00:00Z\"\n{extra}"
    )
}

fn host_file(store: &Path) -> PathBuf {
    let dir = store.join("coordination/host-halts");
    std::fs::create_dir_all(&dir).unwrap();
    dir.join(format!("{HOST}.toml"))
}

fn fleet_file(store: &Path) -> PathBuf {
    store.join("coordination/host-halt-fleet.toml")
}

fn refusal(root: &Path) -> String {
    match host_halt::status(root) {
        HaltView::Halted(HostHalted(msg)) => msg,
        HaltView::Clear => panic!("expected a refusal at {}", root.display()),
    }
}

#[test]
fn host_halt_absent_record_is_clear_and_a_record_refuses() {
    let _host = OnHost::new();
    let tmp = tempfile::tempdir().unwrap();
    let bare = tmp.path().join("bare");
    std::fs::create_dir_all(&bare).unwrap();
    assert_eq!(
        host_halt::status(&bare),
        HaltView::Clear,
        "no store, no gate"
    );
    let root = tmp.path().join("p");
    let store = project(&root);
    assert_eq!(host_halt::status(&root), HaltView::Clear);
    std::fs::write(store.join("coordination/host-halts"), "").ok();
    assert!(
        refusal(&root).contains("unreadable"),
        "a file in the dir's place"
    );
    std::fs::remove_file(store.join("coordination/host-halts")).unwrap();
    std::fs::write(
        host_file(&store).with_file_name("other.toml"),
        record(Some("other"), ""),
    )
    .unwrap();
    assert_eq!(
        host_halt::status(&root),
        HaltView::Clear,
        "another host's halt"
    );
    std::fs::write(host_file(&store), record(Some(HOST), "")).unwrap();
    assert_eq!(
        refusal(&root),
        format!(
            "host {HOST} halted by advisor:fixture since 2026-12-01T00:00:00Z: incident drill; \
             resume with 'aida host resume {HOST}'"
        )
    );
    let err = host_halt::refuse_launch(&root).unwrap_err();
    assert_eq!(crate::exit_code_for_error(&err.context("queue work")), 38);
    std::fs::remove_file(host_file(&store)).unwrap();
    std::fs::write(fleet_file(&store), record(None, "")).unwrap();
    assert!(refusal(&root).starts_with("all hosts halted by advisor:fixture"));
    assert!(refusal(&root).ends_with("resume with 'aida host resume --all'"));
}

#[test]
fn host_halt_expired_still_refuses() {
    let _host = OnHost::new();
    let tmp = tempfile::tempdir().unwrap();
    let store = project(tmp.path());
    let at = |when: &str| record(Some(HOST), &format!("review_by = \"{when}\"\n"));
    std::fs::write(host_file(&store), at("2026-12-01T01:00:00Z")).unwrap();
    let msg = refusal(tmp.path());
    assert!(msg.contains("; EXPIRED "), "{msg}");
    assert!(msg.ends_with(&format!(
        "ago; still halted until 'aida host resume {HOST}'"
    )));
    std::fs::write(host_file(&store), at("2999-01-01T00:00:00Z")).unwrap();
    assert!(!refusal(tmp.path()).contains("EXPIRED"));
}

#[cfg(unix)]
#[test]
fn host_halt_unreadable_record_refuses() {
    use std::os::unix::fs::symlink;
    let _host = OnHost::new();
    let valid = record(Some(HOST), "");
    for case in [
        "link", "fifo", "dir", "toml", "field", "host", "size", "parent",
    ] {
        let tmp = tempfile::tempdir().unwrap();
        let store = project(tmp.path());
        let (file, other) = (host_file(&store), store.join("other"));
        let write = |body: String| std::fs::write(&file, body).unwrap();
        match case {
            "link" => std::fs::write(&other, &valid).and_then(|()| symlink(&other, &file)),
            "fifo" => {
                Ok(rustix::fs::mkfifoat(rustix::fs::CWD, &file, rustix::fs::Mode::RUSR).unwrap())
            }
            "dir" => std::fs::create_dir(&file),
            "toml" => Ok(write("version = ".into())),
            "field" => Ok(write(record(Some(HOST), "extra = 1\n"))),
            "host" => Ok(write(record(Some("other"), ""))),
            "size" => Ok(write(record(Some(HOST), &"#".repeat(5000)))),
            _ => {
                write(valid.clone());
                let halts = file.parent().unwrap();
                std::fs::rename(halts, &other).and_then(|()| symlink(&other, halts))
            }
        }
        .unwrap();
        let msg = refusal(tmp.path());
        assert!(
            msg.starts_with("host halt state unreadable at "),
            "{case}: {msg}"
        );
        assert!(msg.ends_with("; launches refused"), "{case}: {msg}");
    }
}

#[test]
fn host_halt_invalid_host_name_and_missing_store_refuse() {
    let tmp = tempfile::tempdir().unwrap();
    project(tmp.path());
    host_halt::TEST_HOST.with(|h| *h.borrow_mut() = Some("../evil".into()));
    let msg = refusal(tmp.path());
    host_halt::TEST_HOST.with(|h| *h.borrow_mut() = None);
    assert!(msg.contains("this host has no valid name"), "{msg}");
    let _host = OnHost::new();
    std::fs::remove_dir_all(tmp.path().join(".aida-store")).unwrap();
    assert!(refusal(tmp.path()).contains("configured store is missing"));
}

/// Ruling Q7: a contained seat (a linked worktree) and a private clone (a
/// store link) resolve the primary's store, so its halt refuses all three.
#[test]
fn host_halt_seat_and_private_clone_share_the_primary_store() {
    let _host = OnHost::new();
    let tmp = tempfile::tempdir().unwrap();
    let primary = tmp.path().join("primary");
    std::fs::create_dir_all(&primary).unwrap();
    crate::test_git::commit_fixture(&primary);
    let store = project(&primary);
    crate::test_git::submodule::git(&primary, &["add", ".aida/config.toml"]);
    crate::test_git::submodule::git(
        &primary,
        &[
            "-c",
            "user.name=f",
            "-c",
            "user.email=f@x",
            "commit",
            "-qm",
            "c",
        ],
    );
    let seat = tmp.path().join("seat");
    crate::test_git::submodule::git(
        &primary,
        &["worktree", "add", "-q", "--detach", seat.to_str().unwrap()],
    );
    let clone = tmp.path().join("clone");
    std::fs::create_dir_all(clone.join(".aida")).unwrap();
    std::fs::copy(
        primary.join(".aida/config.toml"),
        clone.join(".aida/config.toml"),
    )
    .unwrap();
    #[cfg(unix)]
    std::os::unix::fs::symlink(&store, clone.join(".aida-store")).unwrap();
    for root in [&primary, &seat, &clone] {
        assert_eq!(
            host_halt::status(root),
            HaltView::Clear,
            "{}",
            root.display()
        );
    }
    std::fs::write(host_file(&store), record(Some(HOST), "")).unwrap();
    for root in [&primary, &seat, &clone] {
        assert!(refusal(root).starts_with(&format!("host {HOST} halted")));
    }
}

/// Row A: the constructor refuses before building any child.
#[test]
fn host_halt_spawn_agent_refuses_when_halted() {
    let _host = OnHost::new();
    let tmp = tempfile::tempdir().unwrap();
    let store = project(tmp.path());
    let ctx = || {
        let exec = aida_core::exec_context::ExecContext::new(
            aida_core::exec_context::Environment::capture(),
            None,
            tmp.path().to_path_buf(),
            tmp.path().to_path_buf(),
            aida_core::exec_context::ToolPaths::default(),
            std::sync::Arc::new(aida_core::exec_context::SystemClock::default()),
        );
        let req = crate::launch::LaunchRequest {
            vendor: aida_core::launch_policy::LaunchVendor::Claude,
            kind: aida_core::launch_policy::LaunchKind::Fresh,
            program: "claude".into(),
            args: vec![],
            tail: vec![],
            posture: crate::session::ContainmentPosture::None,
            cwd: tmp.path().to_path_buf(),
            set_cwd: true,
            host_main: Some(tmp.path().to_path_buf()),
        };
        crate::launch::LaunchContext::resolve(&exec, req).unwrap()
    };
    let halted = |r: Result<std::process::Command>| r.err().is_some_and(|e| e.is::<HostHalted>());
    assert!(!halted(crate::launch::spawn_agent(&ctx())));
    std::fs::write(fleet_file(&store), record(None, "")).unwrap();
    assert!(
        halted(crate::launch::spawn_agent(&ctx())),
        "the vendor child was built"
    );
}

/// Row B: a legacy resume constructor refuses too.
#[test]
fn host_halt_legacy_resume_constructors_refuse() {
    let _host = OnHost::new();
    let tmp = tempfile::tempdir().unwrap();
    let store = project(tmp.path());
    std::fs::write(fleet_file(&store), record(None, "")).unwrap();
    let resume =
        crate::session::build_claude_resume_exec_command(Some(tmp.path()), "id", None, false, None);
    assert!(resume.unwrap_err().is::<HostHalted>());
    let ci_fix = crate::phase_driver_trait::build_phase_driver_ci_fix_command(
        tmp.path(),
        "codex",
        &[],
        "K",
        "V",
        crate::session::HeadlessVendor::Codex,
        false,
        "",
    );
    assert!(ci_fix.unwrap_err().is::<HostHalted>());
}

/// Row C (and A behind it): `queue work` spawns no vendor and leaves no lease.
#[test]
fn host_halt_queue_work_spawns_no_vendor_while_halted() {
    use clap::Parser;
    if crate::test_env::run_path_isolated_test() {
        return;
    }
    let _host = OnHost::new();
    let project_dir = tempfile::tempdir().unwrap();
    let root = project_dir.path();
    let _ambient = crate::test_env::AmbientGuard::hermetic_and(root, None, &[]);
    let store_root = project(root);
    let storage = Storage::new(&store_root);
    let backend = crate::test_env::home_fixture_backend(&store_root).unwrap();
    let mut review = aida_core::Requirement::new("Review PR-457: drill".to_string(), String::new());
    review.spec_id = Some("STORY-901".to_string());
    review.status = aida_core::RequirementStatus::Approved;
    let review_id = review.id;
    let mut reqs = aida_core::RequirementsStore::default();
    reqs.requirements.push(review);
    backend.save(&reqs).unwrap();
    storage
        .queue_add(aida_core::QueueEntry {
            user_id: "u".into(),
            requirement_id: review_id,
            position: 0,
            added_by: "u".into(),
            note: None,
            added_at: chrono::Utc::now(),
            for_role: Some("reviewer".into()),
            for_scope: None,
            for_session: None,
            added_by_machine: None,
        })
        .unwrap();
    std::fs::write(fleet_file(&store_root), record(None, "")).unwrap();
    let cli = crate::TEST_CLI
        .try_parse_from(["aida", "queue", "work", "PR-457", "--role", "reviewer"])
        .unwrap();
    let args = cli.command.registered::<crate::queue_cmd::QueueArgs>();
    let err =
        crate::queue_cmd::handle_queue_command(&args.inner, &storage, &store_root).unwrap_err();
    assert!(err.chain().any(|e| e.is::<HostHalted>()), "{err:#}");
    assert_eq!(crate::exit_code_for_error(&err), host_halt::EXIT_CODE);
    assert!(crate::leases::list_leases(root).is_empty());
}

/// Row D: a halted reviewer launch keeps the prior round's verdict.
#[test]
fn host_halt_reviewer_keeps_prior_verdict() {
    reviewer_keeps_prior_verdict(false);
}

/// B2: so does a halt installed after Row D's own check, which the vendor
/// constructor refuses once the verdict is already reset.
// trace:STORY-3537 | ai:claude
#[test]
fn host_halt_after_row_d_keeps_prior_verdict() {
    reviewer_keeps_prior_verdict(true);
}

fn reviewer_keeps_prior_verdict(late: bool) {
    let _host = OnHost::new();
    let tmp = tempfile::tempdir().unwrap();
    let project_dir = tmp.path().join("project");
    let worktree = tmp.path().join("review-worktree");
    std::fs::create_dir_all(&worktree).unwrap();
    let store = project(&project_dir);
    // trace:STORY-3537 | ai:claude
    let (fleet, mut reads) = (fleet_file(&store), 0);
    host_halt::TEST_BEFORE_READ.with(|hook| {
        *hook.borrow_mut() = Some(Box::new(move || {
            reads += 1;
            if reads == if late { 2 } else { 1 } {
                std::fs::write(&fleet, record(None, "")).unwrap();
            }
        }))
    });
    let verdict_path = project_dir.join(".aida/review-verdicts/PR-3157.json");
    std::fs::create_dir_all(verdict_path.parent().unwrap()).unwrap();
    std::fs::write(&verdict_path, "{\"verdict\":\"Approved\"}").unwrap();
    let err = run_standalone_reviewer(
        &project_dir,
        3157,
        QueueWorkLaunch::Fresh("019e0000-0000-7000-8000-000000003537".to_string()),
        "/aida-review --pr 3157",
        None,
        "PR-3157",
        "pr-3157",
        "reviewer",
        &worktree,
        !late,
        true,
        &verdict_path,
        false,
        session::HeadlessVendor::Claude,
        Some(&project_dir),
    )
    .unwrap_err();
    host_halt::TEST_BEFORE_READ.with(|hook| *hook.borrow_mut() = None);
    assert!(err.chain().any(|e| e.is::<HostHalted>()), "{err:#}");
    assert_eq!(
        std::fs::read_to_string(&verdict_path).unwrap(),
        "{\"verdict\":\"Approved\"}"
    );
}

/// B1: a project config the gate cannot read refuses, naming the path,
/// where the store locator would read it as "unconfigured" and clear.
// trace:STORY-3537 | ai:claude
#[test]
fn host_halt_unreadable_project_config_refuses() {
    let _host = OnHost::new();
    let tmp = tempfile::tempdir().unwrap();
    let store = project(tmp.path());
    std::fs::write(fleet_file(&store), record(None, "")).unwrap();
    let config = tmp.path().join(".aida/config.toml");
    std::fs::remove_file(&config).unwrap();
    std::fs::create_dir(&config).unwrap();
    let msg = refusal(tmp.path());
    let at = format!("host halt state unreadable at {}", config.display());
    assert!(msg.starts_with(&at), "{msg}");
}
