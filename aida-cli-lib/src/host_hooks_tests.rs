// trace:STORY-4419 | ai:antigravity
use super::*;
use std::os::unix::fs::PermissionsExt;

fn env_of(p: &[(&str, &str)]) -> Environment {
    Environment::from_pairs(p.iter().map(|(k, v)| (k.into(), v.into())))
}
fn chmod(p: &Path, m: u32) {
    std::fs::set_permissions(p, std::fs::Permissions::from_mode(m)).unwrap();
}
fn mk_dir(home: &Path, ev: HostHookEvent) -> PathBuf {
    let mut p = home.to_path_buf();
    for seg in [".config", "aida", "hooks", ev.names().1] {
        p.push(seg);
        std::fs::create_dir_all(&p).unwrap();
        chmod(&p, 0o755);
    }
    p
}
fn script(path: &Path, body: &str, m: u32) {
    std::fs::write(path, body).unwrap();
    chmod(path, m);
}
#[cfg(target_os = "linux")]
fn ended(pid: i32) -> bool {
    if unsafe { libc::kill(pid, 0) } != 0 {
        return true;
    }
    let Ok(s) = std::fs::read_to_string(format!("/proc/{pid}/stat")) else {
        return false;
    };
    s.rsplit_once(')')
        .is_some_and(|(_, r)| r.trim_start().starts_with(['Z', 'X']))
}
#[cfg(not(target_os = "linux"))]
fn ended(pid: i32) -> bool {
    unsafe { libc::kill(pid, 0) != 0 }
}
fn dummy_ctx() -> AgentHookContext {
    AgentHookContext {
        project_root: "proj".into(),
        project_name: "p".into(),
        agent_type: "claude".into(),
        agent_name: "c1".into(),
        role: Some("product".into()),
        pid: 99,
        ..Default::default()
    }
}

#[test]
fn fixed_path_symlinks_permissions_and_exact_credential_scrubbing() {
    let td = tempfile::tempdir().unwrap();
    let home = td.path().join("home");
    let dir = mk_dir(&home, HostHookEvent::AgentLaunch);
    let log = td.path().join("env.log");
    let g = aida_core::launch_policy::GRANT_ENV;
    let gf = format!("{g}_FILE");
    let rec = format!(
        "#!/bin/sh\nprintf '%s|%s|%s|%s|%s|%s|%s' \"${{HERDR_PANE_ID:-}}\" \
         \"${{MY_CUSTOM_TOKEN:-}}\" \"${{{g}:-}}\" \"${{{gf}:-}}\" \
         \"${{ANTHROPIC_API_KEY:-}}\" \"${{OPENAI_API_KEY:-}}\" \"${{GH_TOKEN:-}}\" > '{}'\n",
        log.display()
    );
    script(&dir.join("10-ok"), &rec, 0o755);
    script(&dir.join("15-noexec"), "#!/bin/sh\nexit 0\n", 0o644);
    script(&dir.join("20-gw"), "#!/bin/sh\nexit 0\n", 0o775);
    let tgt = td.path().join("tgt");
    script(&tgt, "#!/bin/sh\nexit 0\n", 0o755);
    std::os::unix::fs::symlink(&tgt, dir.join("30-link")).unwrap();
    assert_eq!(
        discover_hooks_strict(&home, HostHookEvent::AgentLaunch),
        [dir.join("10-ok")]
    );

    chmod(&home.join(".config/aida"), 0o775);
    assert!(discover_hooks_strict(&home, HostHookEvent::AgentLaunch).is_empty());
    chmod(&home.join(".config/aida"), 0o755);
    let linked = td.path().join("linked");
    std::fs::create_dir_all(&linked).unwrap();
    std::os::unix::fs::symlink(home.join(".config"), linked.join(".config")).unwrap();
    assert!(discover_hooks_strict(&linked, HostHookEvent::AgentLaunch).is_empty());

    let cap = Environment::capture();
    let env = env_of(&[
        ("PATH", cap.var("PATH").unwrap_or("/usr/bin:/bin")),
        ("HOME", home.to_str().unwrap()),
        ("XDG_CONFIG_HOME", "/other"),
        ("HERDR_PANE_ID", "p9"),
        ("MY_CUSTOM_TOKEN", "kept"),
        (g, "sec"),
        (gf.as_str(), "/g"),
        ("ANTHROPIC_API_KEY", "k1"),
        ("OPENAI_API_KEY", "k2"),
        ("GH_TOKEN", "t1"),
    ]);
    assert_eq!(resolve_hooks_home(&env, None), Some(home.clone()));
    assert!(hooks_disabled_in(&env_of(&[("AIDA_NO_HOOKS", "1")])));
    run_in(
        &home,
        HostHookEvent::AgentLaunch,
        &dummy_ctx(),
        &env,
        (DEFAULT_HOOK_TIMEOUT, MAX_EVENT_HOOK_BUDGET),
    );
    assert_eq!(std::fs::read_to_string(&log).unwrap(), "p9|kept|||||");
}

#[test]
fn timeout_kills_process_group_and_event_clock_caps_multiple_hooks() {
    let td = tempfile::tempdir().unwrap();
    let (home, ev) = (td.path().join("home"), HostHookEvent::AgentLaunch);
    let dir = mk_dir(&home, ev);
    let (pf, ran) = (td.path().join("gc.pid"), td.path().join("ran.log"));
    let sh = format!(
        "#!/bin/sh\necho 1>>'{}'\nsleep 30&\necho $!>'{}'\nwait\n",
        ran.display(),
        pf.display()
    );
    script(&dir.join("10-gc"), &sh, 0o755);
    for i in 2..=5 {
        script(
            &dir.join(format!("{i}0-s")),
            &format!("#!/bin/sh\necho {i}>>'{}'\nsleep 5\n", ran.display()),
            0o755,
        );
    }
    let cap = Environment::capture();
    let env = env_of(&[("PATH", cap.var("PATH").unwrap_or("/usr/bin:/bin"))]);
    let t0 = Instant::now();
    let lim = (Duration::from_millis(200), Duration::from_millis(450));
    run_in(&home, ev, &dummy_ctx(), &env, lim);
    assert!(t0.elapsed() < Duration::from_millis(1200));
    assert!(std::fs::read_to_string(&ran).unwrap().lines().count() < 5);
    let gc: i32 = std::fs::read_to_string(&pf)
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    let until = Instant::now() + Duration::from_secs(1);
    while Instant::now() < until && !ended(gc) {
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(ended(gc), "grandchild {gc} survived timeout");
}
