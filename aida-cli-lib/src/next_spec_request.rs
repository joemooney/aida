// trace:TASK-HOME-2150 | ai:codex
#![cfg_attr(not(test), allow(dead_code))]
use crate::{native_publication::resolve_scope, ship_from_seat::PostExitCommit, AgentNewOptions};
use anyhow::{anyhow, ensure, Result};
use std::{fs, io, os::unix::process::ExitStatusExt, path::Path, process::ExitStatus};
const REQUEST: &str = ".aida/next-spec.json";
#[derive(serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct Request {
    version: u8,
    id: uuid::Uuid,
    lease: String,
    spec: String,
}
pub(crate) fn read(main: &Path, seat: &Path, lease: &str, current: &str) -> Result<Option<String>> {
    #[rustfmt::skip]
    let request: Request = match crate::native_publication::read_json(&seat.join(REQUEST)) {
        Ok(request) => request,
        Err(err) if err.downcast_ref::<io::Error>().map(io::Error::kind) == Some(io::ErrorKind::NotFound) => return Ok(None),
        Err(_) => return Err(anyhow!("Cannot read the next-spec request.")),
    };
    ensure!(request.version == 1, "Unsupported request version.");
    ensure!(request.lease == lease, "Request belongs to another lease.");
    let invalid_scope = |_| anyhow!("Cannot resolve a live, non-epic spec.");
    let next = resolve_scope(main, &request.spec).map_err(invalid_scope)?;
    let current = resolve_scope(main, current).map_err(invalid_scope)?;
    ensure!(next != current, "Request a different spec.");
    Ok(Some(next))
}
pub(crate) fn write(seat: &Path, lease: &str, spec: &str) -> Result<()> {
    #[rustfmt::skip]
    let request = Request { version: 1, id: uuid::Uuid::new_v4(), lease: lease.into(), spec: spec.into() };
    let dir = seat.join(".aida");
    fs::create_dir_all(&dir)?;
    let mut file = tempfile::NamedTempFile::new_in(dir)?;
    serde_json::to_writer(&mut file, &request)?;
    file.persist(seat.join(REQUEST)).map_err(|err| err.error)?;
    Ok(())
}
pub(crate) fn remove(seat: &Path) -> io::Result<()> {
    match fs::remove_file(seat.join(REQUEST)) {
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(()),
        result => result,
    }
}
pub(crate) fn next_options(current: &AgentNewOptions, next: String) -> Result<AgentNewOptions> {
    ensure!(
        !current.bypass_sandbox && !current.no_default_flags && current.extra_flags.is_empty(),
        "A next-spec launch is unavailable with --bypass-sandbox, --no-default-flags or --extra-flag."
    );
    Ok(AgentNewOptions {
        permission_mode: current.permission_mode.clone(),
        rotate: current.rotate,
        role: current.role.clone(),
        model: current.model.clone(),
        spec: Some(next),
        ..Default::default()
    })
}
pub(crate) fn argv(options: &AgentNewOptions) -> Vec<String> {
    let vendor = crate::vendors::codex_profile().launch_name;
    let mut args = ["aida", "agent", "new", vendor].map(String::from).to_vec();
    #[rustfmt::skip]
    let flags = [("--permission-mode", &options.permission_mode), ("--role", &options.role),
                 ("--model", &options.model), ("--spec", &options.spec)];
    for (flag, value) in flags {
        if let Some(value) = value {
            args.extend([flag.into(), value.clone()]);
        }
    }
    args.extend(options.rotate.then(|| "--rotate".to_owned()));
    args
}
pub(crate) fn clean_exit(status: ExitStatus, ended_at_turn: bool) -> bool {
    status.success()
        || ended_at_turn && matches!(status.signal(), Some(libc::SIGTERM | libc::SIGKILL))
}
pub(crate) fn may_start(post_exit: &PostExitCommit, seat_clean: bool) -> bool {
    use PostExitCommit::{Clean, Committed};
    seat_clean && matches!(post_exit, Clean | Committed(_))
}
#[cfg(test)]
mod tests {
    use super::*;
    use aida_core::{Requirement, RequirementStatus::*, RequirementType::*, Storage};
    #[test]
    fn task_home_2150_request() {
        let root = tempfile::tempdir().unwrap();
        let seat = root.path().join("seat");
        let path = seat.join(REQUEST);
        let origin = "TASK-b6b1278890774ef993d2ebc327862470-1";
        let mut store = aida_core::RequirementsStore::new();
        for (id, agreed, kind, archived, status) in [
            (origin, Some("TASK-1"), Task, false, Approved),
            ("TASK-2", None, Task, false, Approved),
            ("EPIC-3", None, Epic, false, Approved),
            ("TASK-4", None, Task, true, Approved),
            ("TASK-5", None, Task, false, Rejected),
        ] {
            let mut req = Requirement::new("fixture".into(), String::new());
            req.spec_id = Some(id.into());
            req.agreed_id = agreed.map(String::from);
            req.req_type = kind;
            req.archived = archived;
            req.status = status;
            store.requirements.push(req);
        }
        let storage = Storage::new(root.path().join("requirements.yaml"));
        storage.save_unstamped(&store).unwrap();
        let read = || super::read(root.path(), &seat, "lease-a", "TASK-1");
        assert_eq!(read().unwrap(), None);
        write(&seat, "lease-a", "task-0002").unwrap();
        assert_eq!(read().unwrap().as_deref(), Some("TASK-2"));
        let valid = fs::read_to_string(&path).unwrap();
        for spec in ["secret", "EPIC-3", "TASK-4", "TASK-5", "TASK-1", origin] {
            write(&seat, "lease-a", spec).unwrap();
            assert!(!format!("{:#}", read().unwrap_err()).contains(spec));
        }
        #[rustfmt::skip]
        let invalid_requests = [
            valid.replace("lease-a", "lease-b"), valid.replace("\"version\":1", "\"version\":2"),
            valid.replacen("\"id\":\"", "\"id\":\"!", 1), valid.replacen('{', "{\"secret\":true,", 1),
            "secret{".into(), format!("{valid:>16385}"),
        ];
        for invalid in invalid_requests {
            fs::write(&path, invalid).unwrap();
            assert!(!format!("{:#}", read().unwrap_err()).contains("secret"));
        }
        let target = seat.join("target.json");
        remove(&seat).unwrap();
        fs::write(&target, valid).unwrap();
        for link in [std::os::unix::fs::symlink::<&Path, &Path>, fs::hard_link] {
            link(target.as_path(), path.as_path()).unwrap();
            assert!(read().is_err());
            remove(&seat).unwrap();
        }
        rustix::fs::mkfifoat(rustix::fs::CWD, &path, rustix::fs::Mode::RUSR).unwrap();
        assert!(read().is_err());
        remove(&seat).unwrap();
    }
    #[test]
    fn task_home_2150_options() {
        #[rustfmt::skip]
        let current = AgentNewOptions {
            model: Some("model with spaces; $value".into()), permission_mode: Some("plan".into()),
            role: Some("implementer".into()), rotate: true, spec: Some("TASK-1".into()),
            branch: Some("old-branch".into()), base: Some("old-base".into()), bg: true,
            cwd: Some("/seat".into()), seat: Some("old-seat".into()), force: true,
            name: Some("old-name".into()), description: Some("description".into()),
            prompt: Some("old prompt".into()), prompt_file: Some("/prompt".into()), no_prompt: true,
            resume: Some("latest".into()), no_resume: true,
            allow_duplicate: true, no_duplicate_check: true, no_mail_wake: true,
            no_context: true, no_title: true, verbose: true,
            show_context: true, noexec: true, show_prompt: true,
            grant_inline: crate::GrantInline::No, delegate_seats: vec!["reviewer".into()],
            sandbox: true, bypass_sandbox: false, no_default_flags: false, extra_flags: vec![],
        };
        let args = argv(&next_options(&current, "TASK-2".into()).unwrap());
        #[rustfmt::skip]
        assert_eq!(args, [
            "aida", "agent", "new", "codex", "--permission-mode", "plan",
            "--role", "implementer", "--model", "model with spaces; $value", "--spec", "TASK-2", "--rotate",
        ]);
        crate::TEST_CLI.try_parse_from(args).unwrap();
        #[rustfmt::skip]
        let overrides = [
            AgentNewOptions { bypass_sandbox: true, ..Default::default() },
            AgentNewOptions { no_default_flags: true, ..Default::default() },
            AgentNewOptions { extra_flags: vec!["--example".into()], ..Default::default() },
        ];
        for options in overrides {
            assert!(next_options(&options, "TASK-2".into()).is_err());
        }
    }
    #[test]
    fn task_home_2150_start_rules() {
        #[rustfmt::skip]
        let exits = [(0, [true, true]), (1 << 8, [false, false]), (libc::SIGINT, [false, false]),
                     (libc::SIGTERM, [false, true]), (libc::SIGKILL, [false, true])];
        for (raw, expected) in exits {
            let actual = [false, true].map(|ended| clean_exit(ExitStatus::from_raw(raw), ended));
            assert_eq!(actual, expected);
        }
        use PostExitCommit::*;
        #[rustfmt::skip]
        let commits = [(Clean, true), (Committed("sha".into()), true),
                       (NotASeat, false), (Failed("error".into()), false)];
        for (result, expected) in commits {
            assert!(!may_start(&result, false));
            assert_eq!(may_start(&result, true), expected);
        }
    }
}
