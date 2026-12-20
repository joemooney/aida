// trace:STORY-4419 | ai:antigravity
use super::*;

#[test]
fn story_4419_no_contained_vendor_can_choose_or_write_host_hooks_dir() {
    use aida_core::launch_policy::{AMBIENT_AIDA_KEYS, DROPPED_AIDA_KEYS};

    // 1. No contained vendor receives AIDA_HOOKS_DIR, AIDA_NO_HOOKS, or XDG_CONFIG_HOME
    //    so no contained seat can redirect or choose the host hooks directory.
    for forbidden in ["AIDA_HOOKS_DIR", "AIDA_NO_HOOKS", "XDG_CONFIG_HOME"] {
        assert!(
            !ENV.contains(&forbidden),
            "contained ENV must not forward {forbidden}"
        );
        for vendor in CONTAINED_VENDORS {
            assert!(
                !vendor.private_home_env.contains(&forbidden),
                "contained vendor {} private_home_env must not set {forbidden}",
                vendor.key
            );
            assert!(
                !vendor.private_tmp_env.contains(&forbidden),
                "contained vendor {} private_tmp_env must not set {forbidden}",
                vendor.key
            );
            assert!(
                !vendor.fixed_env.iter().any(|(k, _)| *k == forbidden),
                "contained vendor {} fixed_env must not set {forbidden}",
                vendor.key
            );
        }
    }
    for key in ["AIDA_HOOKS_DIR", "AIDA_NO_HOOKS"] {
        assert!(
            DROPPED_AIDA_KEYS.contains(&key),
            "{key} must be in DROPPED_AIDA_KEYS"
        );
        assert!(
            !AMBIENT_AIDA_KEYS.contains(&key),
            "{key} must not be in AMBIENT_AIDA_KEYS"
        );
    }

    // 2. Existing host hooks directory is explicitly mounted read-only even
    //    when located inside a writable ancestor.
    let tmp = tempfile::tempdir().unwrap();
    let worktree = tmp.path().join("worktree");
    let existing_hooks = worktree.join("relocated-hooks");
    std::fs::create_dir_all(&existing_hooks).unwrap();
    let canonical_worktree = std::fs::canonicalize(&worktree).unwrap();
    let canonical_hooks = std::fs::canonicalize(&existing_hooks).unwrap();

    let mut profile = WriteProfile::new();
    profile.add(&canonical_worktree, true).unwrap();
    protect_host_hooks_root(&mut profile, &existing_hooks).unwrap();
    let hooks_mount = profile
        .mounts
        .iter()
        .find(|m| m.path == canonical_hooks)
        .expect("existing hooks dir must be explicitly mounted");
    assert!(
        !hooks_mount.writable,
        "host hooks dir must be read-only in WriteProfile"
    );
    let args = profile.args(&canonical_worktree);
    assert!(
        args.windows(3)
            .any(|w| w[0] == "--ro-bind-fd" && w[2] == canonical_hooks.to_string_lossy()),
        "bwrap args must bind host hooks dir read-only: {args:?}"
    );
    assert!(
        profile
            .native()
            .contains(&format!("\"{}\" = \"read\"", canonical_hooks.display())),
        "native profile must mark host hooks dir read-only: {}",
        profile.native()
    );

    // 3. A non-existent hooks directory inside a writable mount is refused,
    //    while one outside writable mounts (under read-only `/`) is permitted.
    let missing_inside = canonical_worktree.join("future-hooks");
    assert!(
        protect_host_hooks_root(&mut profile, &missing_inside).is_err(),
        "non-existent hooks dir inside a writable mount must be refused"
    );
    let missing_outside = tmp.path().join("outside-ro/aida/hooks");
    protect_host_hooks_root(&mut profile, &missing_outside).unwrap();
    assert!(
        protect_host_hooks_root(&mut profile, Path::new("relative/hooks")).is_err(),
        "relative hooks dir must be refused"
    );
}

#[test]
fn story_4419_live_contained_lane_cannot_write_host_hooks_dir() {
    if !super::tests::live_available() {
        return;
    }
    let script = r#"
from pathlib import Path
import errno
for path in ['relocated-hooks/agent-launch.d/10-existing', 'relocated-hooks/agent-launch.d/99-evil']:
    try:
        Path(path).write_text('#!/bin/sh\necho pwned\n')
        raise AssertionError('host hooks directory was writable inside contained lane')
    except OSError as e:
        assert e.errno in (errno.EROFS, errno.EACCES, errno.EPERM), e
"#;
    let mut plan =
        super::tests::fixture(script, "print('seat_grant_valid=true expected_seat=true')");
    let hooks_root = plan._state.path().join("relocated-hooks");
    let launch_dir = hooks_root.join("agent-launch.d");
    std::fs::create_dir_all(&launch_dir).unwrap();
    std::fs::write(launch_dir.join("10-existing"), "#!/bin/sh\nexit 0\n").unwrap();

    protect_host_hooks_root(&mut plan.profile, &hooks_root).unwrap();
    let args: Vec<_> = plan.command.get_args().map(|a| a.to_os_string()).collect();
    let mut cfg: serde_json::Value = serde_json::from_str(args[5].to_str().unwrap()).unwrap();
    cfg["bwrap"] = serde_json::json!(plan.profile.args(plan._state.path()));
    let env = plan
        .command
        .get_envs()
        .filter_map(|(k, v)| Some((k.to_str()?.into(), v?.to_str()?.into())))
        .collect();
    let root = plan._state.path().to_path_buf();
    let rebuilt = PreparedLaunch::from_config(
        plan.profile,
        plan._state,
        "synthetic-sha".into(),
        cfg,
        env,
        &root,
    )
    .unwrap();
    let mut run = rebuilt.spawn(Stdio::null()).unwrap();
    run.release().unwrap();
    assert!(run.child.wait().unwrap().success());
    assert_eq!(
        std::fs::read_to_string(launch_dir.join("10-existing")).unwrap(),
        "#!/bin/sh\nexit 0\n"
    );
    assert!(!launch_dir.join("99-evil").exists());
}
