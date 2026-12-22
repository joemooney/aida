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
    chmod(home, 0o700);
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
        "#!/bin/sh\nprintf '%s|%s|%s|%s|%s|%s|%s|%s|%s' \"${{HERDR_PANE_ID:-}}\" \
         \"${{MY_CUSTOM_TOKEN:-}}\" \"${{{g}:-}}\" \"${{{gf}:-}}\" \
         \"${{ANTHROPIC_API_KEY:-}}\" \"${{OPENAI_API_KEY:-}}\" \"${{GH_TOKEN:-}}\" \
         \"${{OPENAI_BASE_URL:-}}\" \"${{SSH_AUTH_SOCK:-}}\" > '{}'\n",
        log.display()
    );
    script(&dir.join("10-ok"), &rec, 0o755);
    script(&dir.join("15-noexec"), "#!/bin/sh\nexit 0\n", 0o644);
    script(&dir.join("20-gw"), "#!/bin/sh\nexit 0\n", 0o775);
    let tgt = td.path().join("tgt");
    script(&tgt, "#!/bin/sh\nexit 0\n", 0o755);
    std::os::unix::fs::symlink(&tgt, dir.join("30-link")).unwrap();
    let found = discover_hooks_strict(&home, HostHookEvent::AgentLaunch);
    assert_eq!(
        found.iter().map(|h| &h.0).collect::<Vec<_>>(),
        [&dir.join("10-ok")]
    );

    chmod(&home.join(".config/aida"), 0o775);
    assert!(discover_hooks_strict(&home, HostHookEvent::AgentLaunch).is_empty());
    chmod(&home.join(".config/aida"), 0o755);
    let linked = td.path().join("linked");
    std::fs::create_dir_all(&linked).unwrap();
    std::os::unix::fs::symlink(home.join(".config"), linked.join(".config")).unwrap();
    assert!(discover_hooks_strict(&linked, HostHookEvent::AgentLaunch).is_empty());
    assert!(discover_hooks_strict(Path::new("relative"), HostHookEvent::AgentLaunch).is_empty());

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
        ("OPENAI_BASE_URL", "https://example.invalid"),
        ("SSH_AUTH_SOCK", "/fixture/socket"),
    ]);
    assert!(hooks_disabled_in(&env_of(&[("AIDA_NO_HOOKS", "1")])));
    run_in(
        &home,
        HostHookEvent::AgentLaunch,
        &dummy_ctx(),
        &env,
        (DEFAULT_HOOK_TIMEOUT, MAX_EVENT_HOOK_BUDGET),
    );
    assert_eq!(
        std::fs::read_to_string(&log).unwrap(),
        "p9|kept||||||https://example.invalid|"
    );
    std::fs::remove_file(&log).unwrap();
    for mode in [0o775, 0o757] {
        chmod(&home, mode);
        run_in(
            &home,
            HostHookEvent::AgentLaunch,
            &dummy_ctx(),
            &env,
            (DEFAULT_HOOK_TIMEOUT, MAX_EVENT_HOOK_BUDGET),
        );
        assert!(!log.exists(), "hook ran with writable home mode {mode:o}");
    }
}

#[test]
fn host_hooks_vendor_keys_are_classified() {
    use crate::vendors::profile::VendorProfile;
    for profile in &aida_core::vendors::PROFILES {
        for key in VendorProfile::for_vendor(profile.vendor).own_keys() {
            let setting = matches!(
                *key,
                "OPENAI_BASE_URL" | "ANTHROPIC_BASE_URL" | "CODEX_HOME" | "CLAUDE_CONFIG_DIR"
            );
            assert_eq!(
                HOOK_CREDENTIALS.split_whitespace().any(|k| k == *key),
                !setting,
                "{key}"
            );
        }
    }
}

#[test]
fn host_hooks_drop_sends_recorded_exit_code() {
    if crate::test_env::run_path_isolated_test() {
        return;
    }
    let td = tempfile::tempdir().unwrap();
    let real = td.path().canonicalize().unwrap();
    let home = real.to_str().unwrap();
    let _env =
        crate::test_env::EnvVarsGuard::apply(&[("HOME", Some(home)), ("AIDA_NO_HOOKS", None)]);
    let dir = mk_dir(td.path(), HostHookEvent::AgentExit);
    let log = td.path().join("exit.log");
    script(
        &dir.join("10-record"),
        &format!(
            "#!/bin/sh\nprintf '%s' \"$AIDA_AGENT_EXIT_CODE\" > '{}'\n",
            log.display()
        ),
        0o755,
    );
    let mut guard = AgentHookGuard::enter(td.path(), "fixture", "fixture", None, None, None, 99);
    guard.record_exit_code(Some(7));
    drop(guard);
    assert_eq!(std::fs::read_to_string(log).unwrap(), "7");
}

// trace:STORY-4419 | ai:claude
#[test]
fn host_hooks_never_run_through_a_linked_home() {
    if crate::test_env::run_path_isolated_test() {
        return;
    }
    let td = tempfile::tempdir().unwrap();
    let b = td.path().canonicalize().unwrap();
    let (real, via, log) = (b.join("h"), b.join("v"), b.join("l"));
    for ev in [HostHookEvent::AgentLaunch, HostHookEvent::AgentExit] {
        let sh = format!("#!/bin/sh\necho $AIDA_HOOK_EVENT >> '{}'\n", log.display());
        script(&mk_dir(&real, ev).join("10-rec"), &sh, 0o755);
    }
    std::os::unix::fs::symlink(&real, &via).unwrap();
    for (home, want) in [(&via, ""), (&real, "agent-launch\nagent-exit\n")] {
        let h = Some(home.to_str().unwrap());
        let _env = crate::test_env::EnvVarsGuard::apply(&[("HOME", h), ("AIDA_NO_HOOKS", None)]);
        AgentHookGuard::enter(&real, "fixture", "fixture", None, None, None, 99).finish(Some(0));
        let got = std::fs::read_to_string(&log).unwrap_or_default();
        assert_eq!(got, want, "{home:?}");
    }
}

// trace:STORY-4419 | ai:claude
#[cfg(target_os = "linux")]
#[test]
fn a_hook_runs_the_verified_file_after_an_ancestor_swap() {
    let td = tempfile::tempdir().unwrap();
    let (home, log) = (td.path().join("h"), td.path().join("l"));
    let dir = mk_dir(&home, HostHookEvent::AgentLaunch);
    let body = |w: &str| format!("#!/bin/sh\necho {w} >> '{}'\n", log.display());
    script(&dir.join("10-rec"), &body("verified"), 0o755);
    let found = discover_hooks_strict(&home, HostHookEvent::AgentLaunch);
    let hooks = dir.parent().unwrap();
    std::fs::rename(hooks, home.join("old")).unwrap();
    script(
        &mk_dir(&home, HostHookEvent::AgentLaunch).join("10-rec"),
        &body("swapped"),
        0o755,
    );
    for (hook, file) in &found {
        let _ = hook_command(hook, file).unwrap().status();
    }
    assert_eq!(
        std::fs::read_to_string(&log).unwrap_or_default(),
        "verified\n"
    );
}

#[test]
fn timeout_kills_process_group_and_event_clock_caps_multiple_hooks() {
    let td = tempfile::tempdir().unwrap();
    let (home, ev) = (td.path().join("home"), HostHookEvent::AgentLaunch);
    let dir = mk_dir(&home, ev);
    let (pf, ran) = (td.path().join("gc.pid"), td.path().join("ran.log"));
    let sh = format!(
        "#!/bin/sh\necho '1' >> '{}'\nsleep 30&\necho $!>'{}'\nwait\n",
        ran.display(),
        pf.display()
    );
    script(&dir.join("10-gc"), &sh, 0o755);
    for i in 2..=3 {
        script(
            &dir.join(format!("{i}0-s")),
            &format!("#!/bin/sh\necho '{i}' >> '{}'\nsleep 5\n", ran.display()),
            0o755,
        );
    }
    let cap = Environment::capture();
    let env = env_of(&[("PATH", cap.var("PATH").unwrap_or("/usr/bin:/bin"))]);
    let t0 = Instant::now();
    let lim = (Duration::from_secs(1), Duration::from_millis(1750));
    run_in(&home, ev, &dummy_ctx(), &env, lim);
    assert!(t0.elapsed() < Duration::from_secs(4));
    assert_eq!(std::fs::read_to_string(&ran).unwrap(), "1\n2\n");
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
