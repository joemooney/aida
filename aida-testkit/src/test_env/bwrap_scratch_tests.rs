// trace:TASK-3838 | ai:codex
#[cfg(target_os = "linux")]
#[test]
fn task_3838_bwrap_scratch_refuses_cargo_target_and_checks_for_leftovers() {
    use super::*;
    use std::fs;

    let root = tempfile::tempdir_in("/var/tmp")
        .or_else(|_| tempfile::tempdir_in(env!("CARGO_MANIFEST_DIR")))
        .unwrap();
    let target = root.path().join("target");
    fs::create_dir(&target).unwrap();
    let alias = root.path().join("alias");
    std::os::unix::fs::symlink(&target, &alias).unwrap();
    let target = target.canonicalize().unwrap();
    let err = create_bwrap_fixture_scratch(&alias, std::slice::from_ref(&target)).unwrap_err();
    assert!(err.to_string().contains("inside Cargo target"), "{err:#}");
    assert!(fs::read_dir(&target).unwrap().next().is_none());
    let err = create_bwrap_fixture_scratch(Path::new("/tmp"), &[]).unwrap_err();
    assert!(err.to_string().contains("is under /tmp"), "{err:#}");

    let fixture = create_bwrap_fixture_scratch(root.path(), &[target]).unwrap();
    let path = fixture.path().to_owned();
    drop(fixture);
    assert!(!path.exists());

    // Historical buckets may exist, but must contain no fixture tree.
    for target in bwrap_fixture_cargo_targets().unwrap() {
        for entry in fs::read_dir(target).unwrap() {
            let entry = entry.unwrap();
            let name = entry.file_name();
            let name = name.to_string_lossy();
            let legacy = matches!(name.as_ref(), "bug-2169-bwrap" | "bug-2383-bwrap");
            let legacy_scratch = legacy
                && (!entry.file_type().unwrap().is_dir()
                    || fs::read_dir(entry.path()).unwrap().next().is_some());
            assert!(
                !legacy_scratch && !name.starts_with(BWRAP_FIXTURE_PREFIX),
                "fixture scratch under Cargo target: {}",
                entry.path().display()
            );
        }
    }
}
