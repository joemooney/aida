// trace:BUG-2932 | ai:claude
use super::*;
use crate::session::{self, HeadlessVendor};
use std::os::unix::fs::PermissionsExt;

thread_local! {
    pub(super) static ROOT: std::cell::RefCell<Option<PathBuf>> = const { std::cell::RefCell::new(None) };
}

const TEE: crate::headless_tee::TeeOptions = crate::headless_tee::TeeOptions {
    enabled: false,
    label: None,
};

/// Fake vendors on PATH: each writes its pid to `$TMPDIR/body.md`, waits until
/// a second launch has written too, then says whether the file existed before,
/// whether it is still its own, and the variables.
fn fixture(root: &Path) -> crate::test_env::AmbientGuard {
    let ready = root.join("ready");
    std::fs::create_dir(&ready).unwrap();
    for vendor in ["claude", "codex"] {
        let script = format!(
            "#!/bin/sh\n[ \"$1\" = --version ] && {{ echo '{vendor} 9.9.9'; exit 0; }}\n\
             b=$TMPDIR/body.md; [ -e \"$b\" ] && old=found; echo $$ > \"$b\"; : > '{0}'/$$\n\
             n=0; while [ $(ls '{0}' | wc -l) -lt 2 ] && [ $n -lt 400 ]; do sleep 0.05; n=$((n+1)); done\n\
             [ \"$(cat \"$b\")\" = $$ ] && mine=yes\n\
             echo \"${{old-new}} ${{mine-no}} $TMPDIR ${{CLAUDE_CODE_TMPDIR-unset}}\"\n",
            ready.display()
        );
        let script = crate::test_exec::codex_probe_script(script);
        crate::test_exec::write_executable(&root.join(vendor), script);
    }
    let parent = aida_core::exec_context::Environment::capture();
    let path = parent.get("PATH").unwrap().to_string_lossy();
    let path = format!("{}:{path}", root.display());
    let set = [
        ("PATH", Some(path.as_str())),
        ("AIDA_CONTAINED", None),
        ("AIDA_OS_WRAP", None),
        ("AIDA_AGENT_CMD", None),
        ("CLAUDE_CODE_TMPDIR", Some("/parent/shared")),
    ];
    crate::test_env::AmbientGuard::hermetic_with_seat_and(root, "advisor", &["implementer"], &set)
}

/// A fresh Claude launch, or the resume of `id` on `resumed`.
fn launch(root: &Path, id: &str, resumed: Option<HeadlessVendor>) -> Result<String> {
    ROOT.set(Some(root.join("tmp")));
    let log = &root.join(format!("{id}.log"));
    let seat = aida_core::agents_config::AgentSeat::Implementer;
    if let Some(vendor) = resumed {
        let (session_id, resume_id) = (id, "019a-thread");
        let target = &session::HeadlessResume {
            vendor,
            session_id,
            resume_id,
        };
        session::spawn_vendor_headless_resume(
            None,
            target,
            "p",
            log,
            root,
            &TEE,
            false,
            "implementer",
        )?;
    } else {
        let vendor = HeadlessVendor::Claude;
        session::spawn_vendor_headless_with_seat(vendor, seat, "p", id, log, &TEE, false)?;
    }
    Ok(std::fs::read_to_string(log)?)
}

#[test]
fn concurrent_launches_keep_their_own_files_and_a_resume_finds_them() {
    if crate::test_env::run_path_isolated_test() {
        return;
    }
    let tmp = tempfile::tempdir().unwrap();
    let root = &tmp.path().canonicalize().unwrap();
    std::env::set_current_dir(root).unwrap();
    let _ambient = fixture(root);
    let dir = |id| folder(&root.join("tmp"), id).unwrap();
    std::thread::scope(|s| {
        for run in ["sid-1", "sid-2"].map(|id| (id, s.spawn(move || launch(root, id, None)))) {
            let dir = dir(run.0).display().to_string();
            let out = run.1.join().unwrap().unwrap();
            assert_eq!(out.trim(), format!("new yes {dir} {dir}"));
        }
    });
    let one = dir("sid-1").display().to_string();
    let out = launch(root, "sid-1", Some(HeadlessVendor::Claude)).unwrap();
    assert_eq!(out.trim(), format!("found yes {one} {one}"));
    // Codex has no row: TMPDIR, keyed by the AIDA session, not by its thread.
    let out = launch(root, "sid-1", Some(HeadlessVendor::Codex)).unwrap();
    assert!(out.contains(&format!("found yes {one} ")), "{out}");
    // The drain's exec path continues a Codex thread in the same folder.
    let logs = root.join(".aida/headless-logs");
    std::fs::create_dir_all(&logs).unwrap();
    let started = r#"{"type":"thread.started","thread_id":"019a-thread"}"#;
    std::fs::write(logs.join("x-sid-1.jsonl"), started).unwrap();
    let seen = std::cell::Cell::new(false);
    let hooks = session::HeadlessChildHooks {
        resume: true,
        customize: Some(&|cmd| {
            seen.set(
                cmd.get_envs()
                    .any(|(k, v)| k == "TMPDIR" && v == Some(one.as_ref())),
            )
        }),
        before_spawn: Some(&|| anyhow::bail!("checked")),
        ..Default::default()
    };
    let cause = String::new();
    let grant = &crate::gate::seat_authority::HeadlessChildGrant::Baseline { cause };
    let (codex, log) = (HeadlessVendor::Codex, &root.join("exec.log"));
    session::run_standalone_implementer_child(
        root, None, codex, "p", "sid-1", log, &TEE, false, "lease", grant, &hooks,
    )
    .unwrap_err();
    assert!(seen.get());
}

#[test]
fn an_unsafe_folder_refuses_the_launch_by_path() {
    if crate::test_env::run_path_isolated_test() {
        return;
    }
    let tmp = tempfile::tempdir().unwrap();
    let root = &tmp.path().canonicalize().unwrap();
    std::env::set_current_dir(root).unwrap();
    let _ambient = fixture(root);
    let dir = &folder(&root.join("tmp"), "sid").unwrap();
    let refuses = |path: &Path| {
        for resumed in [
            None,
            Some(HeadlessVendor::Claude),
            Some(HeadlessVendor::Codex),
        ] {
            let error = format!("{:#}", launch(root, "sid", resumed).unwrap_err());
            assert!(error.contains(&format!("{}:", path.display())), "{error}");
        }
        let started = std::fs::read_dir(root.join("ready")).unwrap().count();
        assert_eq!(started, 0, "nothing is started");
    };
    let chmod =
        |path, mode| std::fs::set_permissions(path, PermissionsExt::from_mode(mode)).unwrap();
    for path in [dir, &root.join("tmp")] {
        chmod(path, 0o755);
        refuses(path);
        assert_eq!(path.metadata().unwrap().mode() & 0o777, 0o755, "unchanged");
        chmod(path, 0o700);
    }
    std::fs::rename(dir, root.join("real")).unwrap();
    std::os::unix::fs::symlink(root.join("real"), dir).unwrap();
    refuses(dir);
}

#[test]
fn folder_is_private_short_distinct_and_reclaimed_when_idle() {
    let tmp = tempfile::tempdir().unwrap();
    let root = &tmp.path().join("tmp");
    let old = folder(root, "01a262f1-1ee6-77f2-87cd-3c8dd0c9f0b1").unwrap();
    let fresh = folder(root, "01a262f1-1ee6-77f2-87cd-3c8dd0c9f0b2").unwrap();
    assert_ne!(old, fresh, "ids that differ only in the last character");
    assert_ne!(folder(root, "").unwrap(), folder(root, "").unwrap());
    for dir in [root, &old] {
        assert_eq!(dir.metadata().unwrap().mode() & 0o777, 0o700);
    }
    // The vendor appends its own `claude-UID`; a socket name must still fit.
    let longest = user_root(u32::MAX).join(old.file_name().unwrap());
    let nested = longest.join(format!("claude-{}", u32::MAX));
    assert!(nested.as_os_str().len() < 60, "{}", nested.display());

    let now = std::time::SystemTime::now();
    let idle = now - std::time::Duration::from_secs(4 * 24 * 3600);
    let handle = std::fs::File::open(&old).unwrap();
    handle.set_modified(idle).unwrap();
    use crate::scratch_reclaim::{plan, survey_with_roots};
    let (rows, _) = plan(&survey_with_roots(3, now, None, Some(root), None, None));
    assert_eq!(rows.iter().map(|r| &r.path).collect::<Vec<_>>(), [&old]);
}
