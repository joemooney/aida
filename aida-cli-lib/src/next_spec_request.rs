// trace:TASK-HOME-2150 | ai:codex
#![cfg_attr(not(test), allow(dead_code))]
use crate::{
    native_publication::resolve_requirement_in, ship_from_seat::PostExitCommit, AgentNewOptions,
};
use aida_core::{RequirementStatus, RequirementsStore};
use anyhow::{anyhow, ensure, Result};
use std::{
    fs, io,
    os::{fd::AsRawFd, unix::process::ExitStatusExt},
    path::{Path, PathBuf},
    process::ExitStatus,
};
const REQUEST: &str = ".aida/next-spec.json";
#[derive(serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct Request {
    version: u8,
    id: uuid::Uuid,
    lease: String,
    spec: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    effort: Option<String>,
}

fn pinned_request(parent: &fs::File) -> PathBuf {
    PathBuf::from(format!("/proc/self/fd/{}", parent.as_raw_fd()))
        .join(Path::new(REQUEST).file_name().unwrap())
}

// trace:TASK-4359 | ai:codex
#[cfg(target_os = "linux")]
pub(crate) struct RequestPresence(Option<(std::os::fd::OwnedFd, rustix::fs::Stat)>);

#[cfg(target_os = "linux")]
impl RequestPresence {
    pub(crate) fn before_spawn(parent: &fs::File) -> Option<Self> {
        use rustix::fs::{fstat, openat, Mode, OFlags};
        let leaf = Path::new(REQUEST).file_name()?;
        match openat(
            parent,
            leaf,
            OFlags::PATH | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            Mode::empty(),
        ) {
            Ok(file) => {
                let stat = fstat(&file).ok()?;
                Some(Self(Some((file, stat))))
            }
            Err(rustix::io::Errno::NOENT) => Some(Self(None)),
            Err(_) => None,
        }
    }

    pub(crate) fn fresh(&self, parent: &fs::File) -> bool {
        use std::os::unix::fs::MetadataExt;
        fs::symlink_metadata(pinned_request(parent)).is_ok_and(|metadata| {
            metadata.is_file()
                && self.0.as_ref().is_none_or(|(_, old)| {
                    (metadata.dev(), metadata.ino()) != (old.st_dev, old.st_ino)
                })
        })
    }
}

pub(crate) fn read(main: &Path, seat: &Path, lease: &str, current: &str) -> Result<Option<String>> {
    let unreadable = |_| anyhow!("Cannot read the next-spec request.");
    let Some(parent) =
        crate::punt::seat_handshake_parent(seat, &seat.join(REQUEST), false).map_err(unreadable)?
    else {
        return Ok(None);
    };
    #[rustfmt::skip]
    let request = match crate::native_publication::read_json(&pinned_request(&parent)) {
        Ok(request) => request,
        Err(err) if err.downcast_ref::<io::Error>().map(io::Error::kind) == Some(io::ErrorKind::NotFound) => return Ok(None),
        Err(err) => return Err(unreadable(err)),
    };
    resolve_request(request, lease, current, || {
        crate::load_store_for_lookup(main)
    })
    .map(Some)
}

// trace:TASK-4362 | ai:codex
fn resolve_request(
    request: Request,
    lease: &str,
    current: &str,
    load: impl FnOnce() -> Option<RequirementsStore>,
) -> Result<String> {
    ensure!(request.version == 1, "Unsupported request version.");
    ensure!(request.lease == lease, "Request belongs to another lease.");
    let invalid_scope = || anyhow!("Cannot resolve a live, non-epic spec.");
    let store = load().ok_or_else(invalid_scope)?;
    let next = resolve_requirement_in(&store, &request.spec).map_err(|_| invalid_scope())?;
    let current = resolve_requirement_in(&store, current).map_err(|_| invalid_scope())?;
    ensure!(next.id != current.id, "Request a different spec.");
    ensure!(
        next.status != RequirementStatus::Completed,
        "Cannot request a completed spec."
    );
    Ok(next.display_id()) // canonical-id: resolved next-spec request
}
pub(crate) fn write(seat: &Path, lease: &str, spec: &str, effort: Option<&str>) -> Result<()> {
    #[rustfmt::skip]
    let request = Request { version: 1, id: uuid::Uuid::new_v4(), lease: lease.into(), spec: spec.into(), effort: effort.map(str::to_owned) };
    // Keep the parent open through persist and temporary file cleanup.
    let parent = crate::punt::seat_handshake_parent(seat, &seat.join(REQUEST), true)?
        .ok_or_else(|| anyhow!("Cannot open the next-spec request folder."))?;
    let path = pinned_request(&parent);
    let mut file = tempfile::NamedTempFile::new_in(path.parent().unwrap())?;
    serde_json::to_writer(&mut file, &request)?;
    file.persist(path).map_err(|err| err.error)?;
    Ok(())
}
pub(crate) fn remove(seat: &Path) -> io::Result<()> {
    let Some(parent) = crate::punt::seat_handshake_parent(seat, &seat.join(REQUEST), false)
        .map_err(io::Error::other)?
    else {
        return Ok(());
    };
    match fs::remove_file(pinned_request(&parent)) {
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
        effort: current.effort.clone(),
        spec: Some(next),
        ..Default::default()
    })
}
// trace:TASK-4362 | ai:codex
pub(crate) fn argv(options: &AgentNewOptions) -> Result<Vec<String>> {
    let vendor = crate::vendors::codex_profile().launch_name;
    let mut args = ["aida", "agent", "new", vendor].map(String::from).to_vec();
    #[rustfmt::skip]
    let flags = [("--permission-mode", &options.permission_mode), ("--role", &options.role),
                 ("--model", &options.model), ("--effort", &options.effort), ("--spec", &options.spec)];
    for (flag, value) in flags {
        if let Some(value) = value {
            ensure!(
                !value.starts_with('-'),
                "A next-spec value for {flag} cannot start with a dash."
            );
            args.extend([flag.into(), value.clone()]);
        }
    }
    args.extend(options.rotate.then(|| "--rotate".to_owned()));
    Ok(args)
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

    fn linked_aida_operations(root: &Path, target: &Path) -> [bool; 3] {
        let seat = root.join("seat");
        fs::create_dir(&seat).unwrap();
        std::os::unix::fs::symlink(target, seat.join(".aida")).unwrap();
        [
            super::read(root, &seat, "lease-a", "TASK-1").is_err(),
            write(&seat, "lease-a", "TASK-3", None).is_err(),
            remove(&seat).is_err(),
        ]
    }

    #[test]
    fn task_home_2150_linked_aida() {
        let root = tempfile::tempdir().unwrap();
        let other = root.path().join("other");
        fs::create_dir(&other).unwrap();
        write(&other, "lease-a", "TASK-2", None).unwrap();
        let mut store = aida_core::RequirementsStore::new();
        for id in ["TASK-1", "TASK-2"] {
            let mut req = Requirement::new("fixture".into(), String::new());
            req.spec_id = Some(id.into());
            req.req_type = Task;
            store.requirements.push(req);
        }
        Storage::new(root.path().join("requirements.yaml"))
            .save_unstamped(&store)
            .unwrap();
        let request = other.join(REQUEST);
        let before = fs::read(&request).unwrap();
        let parent = request.parent().unwrap();
        let refused = linked_aida_operations(root.path(), parent);
        assert_eq!(refused, [true; 3], "read, write and remove must refuse");
        assert_eq!(fs::read_dir(parent).unwrap().count(), 1);
        assert_eq!(fs::read(request).unwrap(), before);
    }

    #[test]
    fn task_home_2150_dangling_aida() {
        let root = tempfile::tempdir().unwrap();
        let target = root.path().join("missing");
        let refused = linked_aida_operations(root.path(), &target);
        assert_eq!(refused, [true; 3], "read, write and remove must refuse");
        assert!(!target.exists());
    }

    #[test]
    fn task_home_2150_same_spec_after_id_agreement() {
        let origin = "TASK-b6b1278890774ef993d2ebc327862470-1";
        let mut store = RequirementsStore::new();
        let mut req = Requirement::new("fixture".into(), String::new());
        req.spec_id = Some(origin.into());
        req.req_type = Task;
        store.requirements.push(req);
        let calls = std::cell::Cell::new(0);
        let load = || {
            let mut snapshot = store.clone();
            if calls.replace(calls.get() + 1) > 0 {
                snapshot.requirements[0].agreed_id = Some("TASK-1".into());
            }
            Some(snapshot)
        };
        let request = Request {
            version: 1,
            id: uuid::Uuid::new_v4(),
            lease: "lease-a".into(),
            spec: origin.into(),
            effort: None,
        };
        let result = resolve_request(request, "lease-a", origin, load);
        assert_eq!(result.unwrap_err().to_string(), "Request a different spec.");
        assert_eq!(calls.get(), 1);
    }

    #[test]
    fn task_home_2150_request() {
        let root = tempfile::tempdir().unwrap();
        let seat = root.path().join("seat");
        let path = seat.join(REQUEST);
        let origin = "TASK-b6b1278890774ef993d2ebc327862470-1";
        let mut store = aida_core::RequirementsStore::new();
        for (id, agreed, kind, archived, status) in [
            (origin, Some("TASK-1"), Task, false, Completed),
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
        remove(&seat).unwrap();
        assert!(!seat.exists());
        fs::create_dir(&seat).unwrap();
        assert_eq!(read().unwrap(), None);
        remove(&seat).unwrap();
        let dir = path.parent().unwrap();
        assert!(!dir.exists());
        write(&seat, "lease-a", "task-0002", None).unwrap();
        assert_eq!(read().unwrap().as_deref(), Some("TASK-2"));
        assert_eq!(fs::read_dir(dir).unwrap().count(), 1);
        let valid = fs::read_to_string(&path).unwrap();
        store.requirements[1].status = Completed;
        storage.save_unstamped(&store).unwrap();
        assert_eq!(
            read()
                .expect_err("completed target was accepted")
                .to_string(),
            "Cannot request a completed spec."
        );
        assert_eq!(fs::read(&path).unwrap(), valid.as_bytes());
        write(&seat, "lease-a", origin, None).unwrap();
        assert_eq!(read().unwrap_err().to_string(), "Request a different spec.");
        for spec in ["secret", "EPIC-3", "TASK-4", "TASK-5", "TASK-1", origin] {
            write(&seat, "lease-a", spec, None).unwrap();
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
        fs::write(&target, &valid).unwrap();
        for link in [std::os::unix::fs::symlink::<&Path, &Path>, fs::hard_link] {
            link(target.as_path(), path.as_path()).unwrap();
            assert!(read().is_err());
            remove(&seat).unwrap();
            assert!(!path.is_symlink());
            assert_eq!(fs::read_to_string(&target).unwrap(), valid);
        }
        rustix::fs::mkfifoat(rustix::fs::CWD, &path, rustix::fs::Mode::RUSR).unwrap();
        assert!(read().is_err());
        remove(&seat).unwrap();
        assert_eq!(read().unwrap(), None);
        remove(&seat).unwrap();
        assert_eq!(fs::read_dir(dir).unwrap().count(), 0);
        fs::create_dir(&path).unwrap();
        assert!(write(&seat, "lease-a", "TASK-2", None).is_err());
        assert_eq!(fs::read_dir(dir).unwrap().count(), 1);
        fs::remove_dir(&path).unwrap();
    }
    #[test]
    fn story_985_next_spec_retains_effort() {
        let original = AgentNewOptions {
            effort: Some("xhigh".into()),
            ..Default::default()
        };
        let args = argv(&next_options(&original, "TASK-2".into()).unwrap()).unwrap();
        assert!(args.windows(2).any(|pair| pair == ["--effort", "xhigh"]));
        crate::TEST_CLI.try_parse_from(args).unwrap();
    }

    #[test]
    fn story_985_next_spec_request_compatibility() {
        let seat = tempfile::tempdir().unwrap();
        let path = seat.path().join(REQUEST);
        write(seat.path(), "lease-a", "TASK-2", None).unwrap();
        let old: serde_json::Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        let id = old["id"].as_str().unwrap();
        let legacy =
            serde_json::json!({"version": 1, "id": id, "lease": "lease-a", "spec": "TASK-2"});
        assert_eq!(old, legacy);
        assert!(serde_json::from_value::<Request>(legacy)
            .unwrap()
            .effort
            .is_none());
        write(seat.path(), "lease-a", "TASK-2", Some("high")).unwrap();
        let current: Request = serde_json::from_slice(&fs::read(path).unwrap()).unwrap();
        assert_eq!(current.effort.as_deref(), Some("high"));
    }

    fn options_fixture() -> AgentNewOptions {
        #[rustfmt::skip]
        let options = AgentNewOptions {
            model: Some("model with spaces; $value".into()), effort: None, permission_mode: Some("plan".into()),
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
        options
    }

    #[test]
    fn task_home_2150_options() {
        let args = argv(&next_options(&options_fixture(), "TASK-2".into()).unwrap()).unwrap();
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
    fn task_4362_next_spec_refuses_dash_values() {
        type Field = fn(&mut AgentNewOptions) -> &mut Option<String>;
        #[rustfmt::skip]
        let fields: [(&str, Field); 5] = [
            ("--permission-mode", |o| &mut o.permission_mode),
            ("--role", |o| &mut o.role),
            ("--model", |o| &mut o.model),
            ("--effort", |o| &mut o.effort),
            ("--spec", |o| &mut o.spec),
        ];
        for (flag, field) in fields {
            let mut options = next_options(&options_fixture(), "TASK-2".into()).unwrap();
            *field(&mut options) = Some(if flag == "--spec" { "-" } else { "--rotate" }.into());
            assert_eq!(
                argv(&options).expect_err(flag).to_string(),
                format!("A next-spec value for {flag} cannot start with a dash.")
            );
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
