// trace:TASK-3838 | ai:codex
use super::*;

// trace:TASK-HOME-2174 | ai:claude
#[cfg(target_os = "linux")]
#[test]
fn bounded_private_tmpfs_requires_the_known_path_size_and_safety_flags() {
    const LIMIT: u64 = 2 * 1024 * 1024 * 1024 / 4096;
    let safe = (libc::ST_NOSUID | libc::ST_NODEV) as u64;
    let allowed = |parent: &str, measured: &str, fs_type, blocks, flags| {
        // SAFETY: statfs holds only integers; the policy reads the three set here.
        let mut info: libc::statfs = unsafe { std::mem::zeroed() };
        (info.f_type, info.f_bsize, info.f_blocks) = (fs_type, 4096, blocks);
        bounded_private_fixture_tmpfs(Path::new(parent), Path::new(measured), &info, flags)
    };
    let tmpfs = libc::TMPFS_MAGIC;
    let var_tmp = "/var/tmp";
    for path in [var_tmp, "/var/tmp/fixture"] {
        assert!(allowed(path, var_tmp, tmpfs, LIMIT, safe), "{path}");
    }
    for path in ["/tmp", "/dev/shm", "/var/tmp-other", "/ci-cache"] {
        assert!(!allowed(path, var_tmp, tmpfs, LIMIT, safe), "{path}");
    }
    // The measured ancestor is above /var/tmp, or /var/tmp is a link elsewhere.
    for measured in ["/", "/var", "/var/tmp-other", "/dev/shm"] {
        let path = "/var/tmp/fixture";
        assert!(!allowed(path, measured, tmpfs, LIMIT, safe), "{measured}");
    }
    let noexec = safe | libc::ST_NOEXEC as u64;
    for flags in [0, libc::ST_NOSUID as u64, libc::ST_NODEV as u64, noexec] {
        assert!(!allowed(var_tmp, var_tmp, tmpfs, LIMIT, flags), "{flags}");
    }
    for blocks in [LIMIT + 1, 0, u64::MAX] {
        assert!(!allowed(var_tmp, var_tmp, tmpfs, blocks, safe), "{blocks}");
    }
    assert!(!allowed(var_tmp, var_tmp, 0, LIMIT, safe), "not a tmpfs");
}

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

    fs::create_dir(target.join(dir.path().file_name().unwrap())).unwrap();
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
    assert!(err.to_string().contains("tmpfs"), "{err:#}");
}

#[test]
fn task_3838_scratch_anchors_relative_target_at_workspace() {
    let env = aida_core::exec_context::Environment::default()
        .with_value("CARGO_TARGET_DIR", Some("relative-target".into()));
    let targets = bwrap_fixture_cargo_targets(&env).unwrap();
    let workspace = Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap();
    assert_eq!(targets[1..], [workspace.join("relative-target")]);
}
