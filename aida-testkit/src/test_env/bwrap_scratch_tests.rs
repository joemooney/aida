// trace:TASK-3838 | ai:codex
use super::*;

#[cfg(target_os = "linux")]
#[test]
fn task_3838_bwrap_scratch_refuses_cargo_target_and_checks_for_leftovers() {
    use std::fs;

    let root = tempfile::tempdir_in("/var/tmp")
        .or_else(|_| tempfile::tempdir_in(env!("CARGO_MANIFEST_DIR")))
        .unwrap();
    let target = root.path().join("target");
    fs::create_dir(&target).unwrap();
    let alias = root.path().join("alias");
    std::os::unix::fs::symlink(&target, &alias).unwrap();
    let targets = [target.canonicalize().unwrap()];
    let runtime = root.path().canonicalize().unwrap();
    let blocked = Path::new("/proc"); // mkdir fails even as root.
    let choose = |explicit, xdg| {
        select_bwrap_scratch([explicit, Some(blocked), xdg], &alias, &targets, true)
    };
    let dir = choose(None, Some(&runtime)).unwrap();
    assert_eq!(dir.path().parent().unwrap(), runtime);
    let explicit = dir.path();
    let override_dir = choose(Some(explicit), Some(&runtime)).unwrap();
    assert_eq!(override_dir.path().parent().unwrap(), explicit);
    drop(override_dir);
    let err = choose(None, None).unwrap_err();
    assert!(err.to_string().contains("inside Cargo target"), "{err:#}");
    assert!(fs::read_dir(&target).unwrap().next().is_none());
    let err = create_bwrap_fixture_scratch(Path::new("/tmp"), &[], None).unwrap_err();
    assert!(err.to_string().contains("is under /tmp"), "{err:#}");

    fs::create_dir_all(target.join("subdir").join(dir.path().file_name().unwrap())).unwrap();
    let path = dir.path().to_owned();
    let guard = BwrapFixtureScratch {
        dir: Some(dir),
        targets: targets.to_vec(),
    };
    assert!(std::panic::catch_unwind(move || drop(guard)).is_err());
    assert!(!path.exists());
}

#[cfg(target_os = "linux")]
#[test]
fn task_3838_scratch_skips_shared_tmpfs() {
    let root = tempfile::tempdir_in("/var/tmp")
        .or_else(|_| tempfile::tempdir_in(env!("CARGO_MANIFEST_DIR")))
        .unwrap();
    let usable = root.path();
    let parents = [Some(Path::new("/dev/shm")), None, Some(usable)];
    let dir = select_bwrap_scratch(parents, usable, &[], true).unwrap();
    assert_eq!(dir.path().parent().unwrap(), usable.canonicalize().unwrap());
    let err = create_bwrap_fixture_scratch(Path::new("/dev"), &[], Some(false)).unwrap_err();
    let message = err.to_string();
    assert!(message == "tmpfs parent" || message == "nested bubblewrap masks /dev");
    let mountinfo = std::fs::read_to_string("/proc/self/mountinfo").unwrap_or_default();
    let mounted = mountinfo
        .lines()
        .any(|row| row.split(' ').nth(4) == Some("/dev/pts") && !row.contains(" - tmpfs "));
    if !mounted {
        eprintln!("skipping /dev/pts case: no distinct non-tmpfs mount");
        return;
    }
    let err = create_bwrap_fixture_scratch(Path::new("/dev/pts"), &[], Some(false)).unwrap_err();
    assert!(err.to_string().contains("masks /dev"), "{err:#}");
}

#[cfg(target_os = "linux")]
#[test]
fn task_3838_scratch_anchors_relative_target_at_workspace() {
    let workspace = tempfile::tempdir_in(env!("CARGO_MANIFEST_DIR")).unwrap();
    let target = tempfile::tempdir_in(workspace.path()).unwrap();
    let env = aida_core::exec_context::Environment::default().with_value(
        "CARGO_TARGET_DIR",
        Some(target.path().file_name().unwrap().into()),
    );
    let targets = bwrap_fixture_cargo_targets(&env, workspace.path()).unwrap();
    assert_eq!(targets[1..], [target.path().canonicalize().unwrap()]);
    let err = create_bwrap_fixture_scratch(target.path(), &targets, Some(true)).unwrap_err();
    assert!(err.to_string().contains("inside Cargo target"), "{err:#}");
    assert!(std::fs::read_dir(target.path()).unwrap().next().is_none());
    let alias = workspace.path().join("device-alias");
    std::os::unix::fs::symlink(target.path(), &alias).unwrap();
    let missing = alias.join(uuid::Uuid::new_v4().to_string());
    let env = env.with_value("CARGO_TARGET_DIR", Some(missing.clone().into_os_string()));
    let targets = bwrap_fixture_cargo_targets(&env, workspace.path()).unwrap();
    assert!(!missing.exists());
    let err = create_bwrap_fixture_scratch(&missing, &targets, Some(true)).unwrap_err();
    assert!(err.to_string().contains("inside Cargo target"), "{err:#}");
    assert!(!missing.exists());
}
