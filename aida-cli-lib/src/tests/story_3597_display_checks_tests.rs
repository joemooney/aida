//! The display checks of an attended contained Claude seat.
// trace:STORY-3597 | ai:claude

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::path::{Path, PathBuf};

use aida_core::launch_policy::{LaunchKind, LaunchVendor};
use serde_json::{json, Value};

use super::{
    apply, check, paste_images, paste_images_at, paste_images_within, resolve_paste_images,
    terminal_notice, Attended, Probe, Refusal,
};
use crate::contained_boundary::WRITE_TOOLS;
use crate::launch::{spawn_agent, LaunchContext, LaunchRequest};
use crate::session::ContainmentPosture;

const DISPLAY: [(&str, &str); 3] = [
    ("DISPLAY", ":7"),
    ("WAYLAND_DISPLAY", "wayland-2"),
    ("XAUTHORITY", "/run/user/1/auth"),
];

/// Two write roots and the launcher's own settings document for them.
struct Seat(Vec<tempfile::TempDir>, Vec<PathBuf>, Value);

fn seat() -> Seat {
    let dirs = vec![tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap()];
    let roots: Vec<PathBuf> = dirs
        .iter()
        .map(|d| d.path().canonicalize().unwrap())
        .collect();
    let json = crate::session::claude_contained_settings_json(None, &roots).unwrap();
    Seat(dirs, roots, serde_json::from_str(&json).unwrap())
}

fn argv(doc: &Value) -> Vec<String> {
    let doc = doc.to_string();
    ["--setting-sources", "project", "--settings", &doc]
        .map(String::from)
        .to_vec()
}

fn with(doc: &Value, edit: impl FnOnce(&mut Value)) -> Vec<String> {
    let mut doc = doc.clone();
    edit(&mut doc);
    argv(&doc)
}

fn rules<'a>(doc: &'a mut Value, key: &str) -> &'a mut Vec<Value> {
    doc["permissions"][key].as_array_mut().unwrap()
}

fn launch(
    vendor: LaunchVendor,
    program: &str,
    args: Vec<String>,
    cwd: &Path,
    host_main: Option<&Path>,
    env: &[(&str, &str)],
) -> LaunchContext {
    use aida_core::exec_context::{Environment, ExecContext, SystemClock};
    let env = Environment::from_pairs(env.iter().map(|&(k, v)| (k.into(), v.into())));
    let clock = std::sync::Arc::<SystemClock>::default();
    let exec = ExecContext::new(env, None, "/".into(), "/".into(), Default::default(), clock);
    let (kind, posture, tail) = (LaunchKind::Fresh, ContainmentPosture::Aida, Vec::new());
    let (program, cwd, set_cwd) = (program.into(), cwd.to_path_buf(), false);
    let host_main = host_main.map(Path::to_path_buf);
    let req = LaunchRequest {
        vendor,
        kind,
        program,
        args,
        tail,
        posture,
        cwd,
        set_cwd,
        host_main,
    };
    LaunchContext::resolve(&exec, req).unwrap()
}

fn ctx(s: &Seat, args: Vec<String>, env: &[(&str, &str)]) -> LaunchContext {
    let root = &s.1[0];
    launch(LaunchVendor::Claude, "claude", args, root, Some(root), env)
}

fn how(role: Option<&'static str>, background: bool) -> Attended<'static> {
    let (binary, terminal, posture) = (Path::new("claude"), true, "aida");
    Attended {
        binary,
        terminal,
        background,
        role,
        posture,
    }
}

fn run(s: &Seat, args: Vec<String>, env: &[(&str, &str)]) -> Result<(), Refusal> {
    check(
        &ctx(s, args, env),
        &how(None, false),
        &s.1[0],
        |_| Probe::Blocked,
        |_| true,
    )
}

fn envs(cmd: &std::process::Command) -> BTreeMap<OsString, OsString> {
    let pairs = cmd
        .get_envs()
        .filter_map(|(k, v)| Some((k.to_owned(), v?.to_owned())));
    pairs.collect()
}

/// The probe runs last: a launch that fails an earlier fact never starts it.
// trace:STORY-3597 | ai:claude
#[test]
fn story_3597_the_probe_runs_only_when_every_earlier_fact_holds() {
    let s = seat();
    let bad_settings = with(&s.2, |d| d["sandbox"]["enabled"] = json!(false));
    let rows = [
        (bad_settings, DISPLAY[0], true, Some(Refusal::Settings)),
        (
            argv(&s.2),
            ("DISPLAY", "host:0"),
            true,
            Some(Refusal::Display),
        ),
        (argv(&s.2), DISPLAY[0], false, Some(Refusal::SettingOff)),
        (argv(&s.2), DISPLAY[0], true, None),
    ];
    for (args, display, setting, refusal) in rows {
        let calls = std::cell::Cell::new(0);
        let probe = |_: &LaunchContext| {
            calls.set(calls.get() + 1);
            Probe::Blocked
        };
        let got = check(
            &ctx(&s, args, &[display]),
            &how(None, false),
            &s.1[0],
            probe,
            |_| setting,
        );
        assert_eq!(got, refusal.map_or(Ok(()), Err), "{refusal:?}");
        assert_eq!(calls.get(), usize::from(refusal.is_none()), "{refusal:?}");
    }
}

/// The off line names the failed fact, except for a launch that is no
/// candidate and for a user who turned paste off.
// trace:STORY-3597 | ai:claude
#[test]
fn story_3597_the_off_line_is_printed_only_when_paste_was_wanted() {
    use Refusal::{Display, EditDeny, NotAttended, ProjectFiles, SettingOff, Settings};
    for refusal in [Settings, ProjectFiles, EditDeny, Display, Refusal::Probe] {
        let want = format!("image paste off in this seat: {}", refusal.text());
        assert_eq!(refusal.line(), Some(want));
    }
    assert_eq!((NotAttended.line(), SettingOff.line()), (None, None));
}

/// A notice writer whose every write fails, as a full or closed stderr.
struct Failing;

impl std::io::Write for Failing {
    fn write(&mut self, _: &[u8]) -> std::io::Result<usize> {
        Err(std::io::ErrorKind::StorageFull.into())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// `apply` writes one line for Settings and Probe, none for a seat that is
/// no candidate or whose paste is off; a failed write keeps the launch.
// trace:STORY-3597 | ai:claude
#[test]
fn story_3597_apply_writes_the_off_line_best_effort() {
    let s = seat();
    let off = with(&s.2, |d| d["sandbox"]["enabled"] = json!(false));
    let rows = [
        (off, how(None, false), true, Refusal::Settings),
        (argv(&s.2), how(None, false), true, Refusal::Probe),
        (
            argv(&s.2),
            how(Some("reviewer"), false),
            true,
            Refusal::NotAttended,
        ),
        (argv(&s.2), how(None, false), false, Refusal::SettingOff),
    ];
    for (args, how, paste, refusal) in rows {
        let mut out = Vec::new();
        let got = apply(
            ctx(&s, args, &DISPLAY),
            &how,
            |_| Probe::Unknown,
            |_| paste,
            &mut out,
        );
        assert!(!got.attended_display, "{refusal:?}");
        let want = refusal.line().map(|l| format!("{l}\n")).unwrap_or_default();
        assert_eq!(String::from_utf8(out).unwrap(), want, "{refusal:?}");
    }
    let main = envs(&spawn_agent(&ctx(&s, argv(&s.2), &DISPLAY)).unwrap());
    let got = apply(
        ctx(&s, argv(&s.2), &DISPLAY),
        &how(None, false),
        |_| Probe::Unknown,
        |_| true,
        &mut Failing,
    );
    assert_eq!(envs(&spawn_agent(&got).unwrap()), main);
}

/// With stderr no terminal, a refusal writes nothing and the launch goes on.
// trace:STORY-3597 | ai:claude
#[test]
fn story_3597_no_terminal_no_notice_and_the_launch_goes_on() {
    let s = seat();
    let off = with(&s.2, |d| d["sandbox"]["enabled"] = json!(false));
    for args in [off, argv(&s.2)] {
        let main = envs(&spawn_agent(&ctx(&s, args.clone(), &DISPLAY)).unwrap());
        let (mut out, how, at) = (Vec::new(), how(None, false), ctx(&s, args, &DISPLAY));
        let mut notice = terminal_notice(false, &mut out);
        let got = apply(at, &how, |_| Probe::Unknown, |_| true, &mut notice);
        drop(notice);
        assert_eq!(envs(&spawn_agent(&got).unwrap()), main);
        assert!(out.is_empty(), "{}", String::from_utf8_lossy(&out));
    }
}

#[test]
fn story_3597_all_facts_and_a_blocked_probe_allow_the_display() {
    let s = seat();
    let fresh = || ctx(&s, argv(&s.2), &DISPLAY);
    let main = envs(&spawn_agent(&fresh()).unwrap());
    for probe in [Probe::Unknown, Probe::Open] {
        let sink = &mut std::io::sink();
        let got = apply(fresh(), &how(None, false), move |_| probe, |_| true, sink);
        assert_eq!(envs(&spawn_agent(&got).unwrap()), main, "{probe:?}");
    }
    let mut want = main.clone();
    for (key, value) in DISPLAY {
        assert!(want.insert(key.into(), value.into()).is_none(), "{key}");
    }
    let sink = &mut std::io::sink();
    let got = apply(
        fresh(),
        &how(None, false),
        |_| Probe::Blocked,
        |_| true,
        sink,
    );
    assert_eq!(envs(&spawn_agent(&got).unwrap()), want);
}

#[test]
fn story_3597_each_failed_fact_names_its_reason() {
    use Refusal::{Display, EditDeny, ProjectFiles, Settings};
    let s = seat();
    let mut rows: Vec<(String, Vec<String>, Refusal)> = Vec::new();
    for (key, good) in [
        ("enabled", true),
        ("failIfUnavailable", true),
        ("allowUnsandboxedCommands", false),
    ] {
        for bad in [None, Some(json!(!good)), Some(json!(good.to_string()))] {
            let args = with(&s.2, |d| match bad.clone() {
                Some(v) => d["sandbox"][key] = v,
                None => drop(d["sandbox"].as_object_mut().unwrap().remove(key)),
            });
            rows.push((format!("{key} {bad:?}"), args, Settings));
        }
    }
    for (key, value) in [
        ("excludedCommands", json!([])),
        ("allowAllUnixSockets", json!(false)),
    ] {
        rows.push((
            key.into(),
            with(&s.2, |d| d["sandbox"][key] = value),
            Settings,
        ));
    }
    let nested = with(&s.2, |d| {
        d["sandbox"]["network"]["allowUnixSockets"] = json!([])
    });
    rows.push(("network allowUnixSockets".into(), nested, Settings));
    let mut twice = argv(&s.2);
    twice.extend(["--settings".into(), s.2.to_string()]);
    rows.push(("second --settings".into(), twice, Settings));
    rows.push((
        "no --setting-sources".into(),
        argv(&s.2)[2..].to_vec(),
        Settings,
    ));
    let mut sources = argv(&s.2);
    sources[1] = "user,project".into();
    rows.push(("user,project".into(), sources, Settings));
    let mut broken = argv(&s.2);
    broken[3] = "{\"sandbox\":".into();
    rows.push(("broken settings".into(), broken, Settings));
    let second = &s.1[1];
    for name in [".claude", ".mcp.json"] {
        for rule in crate::contained_boundary::path_deny_rules(&second.join(name)) {
            let args = with(&s.2, |d| {
                rules(d, "deny").retain(|r| r.as_str() != Some(&rule))
            });
            rows.push((format!("without {rule}"), args, EditDeny));
        }
    }
    let writes = |r: &Value| {
        WRITE_TOOLS
            .iter()
            .any(|t| r.as_str().unwrap().starts_with(t))
    };
    let rootless = with(&s.2, |d| rules(d, "allow").retain(|r| !writes(r)));
    rows.push(("no root".into(), rootless, EditDeny));
    let glob = with(&s.2, |d| {
        rules(d, "allow").push(json!(format!("Edit(/{}/a*b/**)", s.1[1].display())))
    });
    rows.push(("unexpressible root".into(), glob, EditDeny));
    let plus = |tail: &[&str]| [argv(&s.2), tail.iter().map(|a| a.to_string()).collect()].concat();
    for tail in [
        &["--dangerously-skip-permissions"][..],
        &["--permission-mode", "bypassPermissions"],
        &["--permission-mode=bypassPermissions"],
        &["--setting-sources", "project"],
    ] {
        rows.push((format!("{tail:?}"), plus(tail), Settings));
    }
    for (label, args, reason) in rows {
        assert_eq!(run(&s, args, &DISPLAY), Err(reason), "{label}");
    }
    let joined = vec![
        "--setting-sources=project".into(),
        format!("--settings={}", s.2),
    ];
    let after = plus(&["--", "--dangerously-skip-permissions", "--settings", "{}"]);
    for args in [argv(&s.2), joined, after] {
        assert_eq!(run(&s, args.clone(), &DISPLAY), Ok(()), "{args:?}");
    }
    for (root, name, body) in [
        (0, "settings.json", Some("{\"sandbox\":{}}")),
        (1, "settings.local.json", Some("{\"sandbox\":{}}")),
        (0, "settings.json", None),
        (1, "settings.json", Some("{")),
    ] {
        let dir = s.1[root].join(".claude");
        std::fs::create_dir_all(&dir).unwrap();
        match body {
            Some(body) => std::fs::write(dir.join(name), body).unwrap(),
            None => std::fs::create_dir(dir.join(name)).unwrap(),
        }
        assert_eq!(
            run(&s, argv(&s.2), &DISPLAY),
            Err(ProjectFiles),
            "{root} {name} {body:?}"
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }
    for display in ["host:0", "localhost:10.0", ":", ":0.x"] {
        let env = [("DISPLAY", display)];
        assert_eq!(run(&s, argv(&s.2), &env), Err(Display), "{display}");
    }
}

#[test]
fn story_3597_paste_images_setting_can_only_be_turned_off_by_the_project() {
    let body = |v: Option<&str>| Ok(v.map(|v| format!("[agents]\npaste_images = {v}\n")));
    let rows = [
        (None, None),
        (Some("false"), None),
        (None, Some("false")),
        (Some("false"), Some("true")),
    ];
    for (i, (home, project)) in rows.into_iter().enumerate() {
        assert_eq!(
            resolve_paste_images(body(home), body(project)),
            i == 0,
            "{home:?} {project:?}"
        );
    }
    assert!(
        !resolve_paste_images(Ok(None), Ok(Some("[agents".into()))),
        "malformed"
    );
    assert!(!resolve_paste_images(Ok(None), Err(())), "unreadable");
    let not_table = || Ok(Some("agents = false\n".to_string()));
    assert!(
        !resolve_paste_images(Ok(None), not_table()),
        "project agents"
    );
    assert!(!resolve_paste_images(not_table(), Ok(None)), "home agents");
    let s = seat();
    let off = check(
        &ctx(&s, argv(&s.2), &DISPLAY),
        &how(None, false),
        &s.1[0],
        |_| Probe::Blocked,
        |_| false,
    );
    assert_eq!(off, Err(Refusal::SettingOff));
}

#[test]
fn story_3597_unattended_wrapped_and_other_vendor_seats_are_refused() {
    let s = seat();
    let args = || argv(&s.2);
    let (d, h) = (&s.1[0], Some(s.1[0].as_path()));
    let mut seats = vec![
        (ctx(&s, args(), &DISPLAY), how(Some("reviewer"), false)),
        (ctx(&s, args(), &DISPLAY), how(None, true)),
        (
            launch(LaunchVendor::Claude, "bwrap", args(), d, h, &DISPLAY),
            how(None, false),
        ),
        (
            ctx(&s, args(), &DISPLAY).with_wrapper_environment(true),
            how(None, false),
        ),
        (
            launch(LaunchVendor::Codex, "claude", Vec::new(), d, h, &DISPLAY),
            how(None, false),
        ),
    ];
    for marker in ["AIDA_HEADLESS", "AIDA_HEADLESS_LANE", "AIDA_CONTAINED"] {
        seats.push((
            ctx(&s, args(), &[DISPLAY[0], (marker, "1")]),
            how(None, false),
        ));
    }
    let calls = std::cell::Cell::new(0);
    for (i, (ctx, how)) in seats.iter().enumerate() {
        let probe = |_: &LaunchContext| {
            calls.set(calls.get() + 1);
            Probe::Blocked
        };
        let got = check(ctx, how, &s.1[0], probe, |_| true);
        assert_eq!(got, Err(Refusal::NotAttended), "row {i}");
    }
    assert_eq!(
        calls.get(),
        0,
        "the probe ran for a seat that is no candidate"
    );
}

#[test]
fn story_3597_generation_gives_a_contained_seat_no_display_yet() {
    let s = seat();
    crate::test_git::commit_fixture(&s.1[0]);
    assert!(
        paste_images(&s.1[0]),
        "the setting is on, so only the probe decides"
    );
    let main = envs(&spawn_agent(&ctx(&s, argv(&s.2), &DISPLAY)).unwrap());
    let cmd = crate::agent_launch::build_generation_command(
        ctx(&s, argv(&s.2), &DISPLAY),
        Path::new("claude"),
        false,
        None,
        "aida",
        || (true, true, 42, 42),
    )
    .unwrap();
    assert_eq!(envs(&cmd), main);
}

/// Command construction reads stderr's terminal state, not stdout's: with
/// stdin and stdout a terminal, a refusal notice is written only when stderr
/// is one too, and the launch goes on either way.
// trace:STORY-3597 | ai:claude
#[test]
fn story_3597_command_construction_notices_only_on_a_terminal_stderr() {
    let s = seat();
    crate::test_git::commit_fixture(&s.1[0]);
    let off = with(&s.2, |d| d["sandbox"]["enabled"] = json!(false));
    for (args, refusal) in [(off, Refusal::Settings), (argv(&s.2), Refusal::Probe)] {
        for tty in [false, true] {
            let mut out = Vec::new();
            let got = crate::agent_launch::build_generation_command_with(
                ctx(&s, args.clone(), &DISPLAY),
                Path::new("claude"),
                false,
                None,
                "aida",
                || (true, true, 42, 42),
                || tty,
                &mut out,
            );
            assert!(got.is_ok(), "{refusal:?} {tty}");
            let line = refusal.line().map(|l| format!("{l}\n")).unwrap();
            let want = if tty { line } else { String::new() };
            assert_eq!(String::from_utf8(out).unwrap(), want, "{refusal:?} {tty}");
        }
    }
}

/// A repository whose `main` holds `committed` as `.aida/config.toml` and
/// whose checkout then holds `checkout` there.
fn repo(committed: Option<&[u8]>, checkout: Option<&str>) -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    let config = dir.path().join(".aida/config.toml");
    std::fs::create_dir_all(config.parent().unwrap()).unwrap();
    if let Some(body) = committed {
        std::fs::write(&config, body).unwrap();
        for args in [
            &["init", "-q", "-b", "main"][..],
            &["add", ".aida/config.toml"],
        ] {
            let mut git = crate::test_git::git_command();
            assert!(git
                .arg("-C")
                .arg(dir.path())
                .args(args)
                .status()
                .unwrap()
                .success());
        }
    }
    crate::test_git::commit_fixture(dir.path());
    if let Some(body) = checkout {
        std::fs::write(&config, body).unwrap();
    }
    dir
}

#[test]
fn story_3597_the_project_setting_is_read_from_the_default_branch_only() {
    let set = |v: &str| format!("[agents]\npaste_images = {v}\n");
    let rows: [(Option<Vec<u8>>, Option<String>, bool); 5] = [
        (Some(set("false").into()), Some(set("true")), false),
        (None, Some(set("false")), true),
        (Some("# \u{FFFD}\n".into()), None, true),
        (
            Some(b"# \xff\n[agents]\npaste_images = true\n".to_vec()),
            None,
            false,
        ),
        (Some(b"agents = false\n".to_vec()), None, false),
    ];
    for (committed, checkout, want) in rows {
        let dir = repo(committed.as_deref(), checkout.as_deref());
        let label = committed.as_deref().map(String::from_utf8_lossy);
        assert_eq!(paste_images(dir.path()), want, "{label:?} {checkout:?}");
    }
}

#[cfg(unix)]
#[test]
fn story_3597_a_home_setting_that_is_no_regular_file_is_off_without_waiting() {
    let dir = repo(None, None);
    let root = dir.path().to_path_buf();
    let mode = rustix::fs::Mode::RUSR | rustix::fs::Mode::WUSR;
    rustix::fs::mkfifoat(rustix::fs::CWD, &root.join("agents.toml"), mode).unwrap();
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let missing = paste_images_at(Some(&root.join("missing.toml")), &root);
        let fifo = paste_images_at(Some(&root.join("agents.toml")), &root);
        tx.send((missing, fifo)).unwrap();
    });
    let got = rx.recv_timeout(std::time::Duration::from_secs(60));
    assert_eq!(
        got.expect("the read of a FIFO must not wait"),
        (true, false)
    );
}

#[test]
fn story_3597_the_project_setting_is_read_from_the_host_main_only() {
    let s = seat();
    let off = Some(&b"[agents]\npaste_images = false\n"[..]);
    let missing = s.0[1].path().join("missing.toml");
    let at = |cwd: &Path, host: Option<&Path>| {
        launch(
            LaunchVendor::Claude,
            "claude",
            argv(&s.2),
            cwd,
            host,
            &DISPLAY,
        )
    };
    let rows = [(off, None), (None, off)].map(|(host, seat)| {
        let (host, seat) = (repo(host, None), repo(seat, None));
        let mut seen = Vec::new();
        let got = check(
            &at(seat.path(), Some(host.path())),
            &how(None, false),
            seat.path(),
            |_| Probe::Blocked,
            |p| {
                seen.push(p.to_path_buf());
                paste_images_at(Some(&missing), p)
            },
        );
        (got, seen == [host.path()])
    });
    assert_eq!(rows, [(Err(Refusal::SettingOff), true), (Ok(()), true)]);
    let got = check(
        &at(&s.1[0], None),
        &how(None, false),
        &s.1[0],
        |_| Probe::Blocked,
        |_| panic!("no host main, no read"),
    );
    assert_eq!(got, Err(Refusal::SettingOff));
}

/// A partial clone whose config blob is missing: the project setting is read
/// from local objects, so the launch never asks the remote for it.
// trace:STORY-3597 | ai:claude
#[cfg(unix)]
#[test]
fn story_3597_a_missing_config_blob_is_off_and_never_fetched() {
    let (tmp, clone, marker) = partial_clone(b"[agents]\npaste_images = true\n");
    let home = tmp.path().join("missing.toml");
    assert!(!paste_images_at(Some(&home), &clone));
    assert!(!marker.exists(), "the remote was asked for the blob");
}

/// An expired read deadline is off, and no Git read runs under it.
// trace:STORY-3597 | ai:claude
#[cfg(unix)]
#[test]
fn story_3597_an_expired_read_deadline_is_off() {
    let (tmp, clone, marker) = partial_clone(b"# nothing\n");
    let home = tmp.path().join("missing.toml");
    let past = std::time::Instant::now().checked_sub(std::time::Duration::from_secs(1));
    let read = || paste_images_at(Some(&home), &clone);
    use crate::forge_lookup::with_forge_lookup_deadline_at as under;
    assert!(!under(past, read));
    assert!(!marker.exists(), "the remote was asked for the blob");
}

/// origin/HEAD names a ref whose commit is not in the partial clone: the
/// branch lookup reads local objects only, so the remote is never asked.
// trace:STORY-3597 | ai:claude
#[cfg(unix)]
#[test]
fn story_3597_a_missing_default_branch_commit_is_off_and_never_fetched() {
    let (tmp, clone, marker) = partial_clone(b"[agents]\npaste_images = true\n");
    let gone = "refs/remotes/origin/gone";
    std::fs::write(
        clone.join(".git").join(gone),
        format!("{}\n", "1".repeat(40)),
    )
    .unwrap();
    let mut git = crate::test_git::git_command();
    let head = git
        .arg("-C")
        .arg(&clone)
        .args(["symbolic-ref", "refs/remotes/origin/HEAD", gone]);
    assert!(head.status().unwrap().success());
    assert!(!paste_images_at(
        Some(&tmp.path().join("missing.toml")),
        &clone
    ));
    assert!(!marker.exists(), "the remote was asked for the commit");
}

/// The branch lookup keeps its own time limit: a ref read that stalls (a
/// FIFO in place of origin/HEAD), with no outer deadline, is off in time.
// trace:STORY-3597 | ai:claude
#[cfg(unix)]
#[test]
fn story_3597_a_stalled_branch_lookup_is_off_within_its_limit() {
    let dir = repo(None, None);
    let root = dir.path().to_path_buf();
    let refs = root.join(".git/refs/remotes/origin");
    std::fs::create_dir_all(&refs).unwrap();
    let mode = rustix::fs::Mode::RUSR | rustix::fs::Mode::WUSR;
    rustix::fs::mkfifoat(rustix::fs::CWD, &refs.join("HEAD"), mode).unwrap();
    let limit = std::time::Duration::from_millis(300);
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        assert_eq!(crate::forge_lookup::forge_lookup_deadline(), None);
        let home = root.join("missing.toml");
        tx.send(paste_images_within(Some(&home), &root, limit))
            .unwrap();
    });
    // Well below the old fixed five seconds, with room for CI scheduling.
    let got = rx.recv_timeout(std::time::Duration::from_secs(2));
    // The cleanup watchdog, independent of the code under test: release a
    // git still waiting on the FIFO; with no reader this fails.
    use std::os::unix::fs::OpenOptionsExt;
    let mut release = std::fs::OpenOptions::new();
    drop(
        release
            .write(true)
            .custom_flags(libc::O_NONBLOCK)
            .open(refs.join("HEAD")),
    );
    assert_eq!(got, Ok(false), "the lookup overran its limit");
}

/// A partial clone of a `main` holding `body` as its config, its blob not
/// fetched, and an upload-pack that leaves a marker when it is asked.
#[cfg(unix)]
fn partial_clone(body: &[u8]) -> (tempfile::TempDir, PathBuf, PathBuf) {
    let git = |dir: &Path, args: &[&str]| {
        let mut cmd = crate::test_git::git_command();
        cmd.arg("-C").arg(dir).args(args).output().unwrap()
    };
    let src = repo(Some(body), None);
    let tmp = tempfile::tempdir().unwrap();
    let (clone, marker) = (tmp.path().join("clone"), tmp.path().join("fetched"));
    let script = tmp.path().join("upload-pack");
    let body = format!("#!/bin/sh\ntouch '{}'\nexit 1\n", marker.display());
    crate::test_exec::write_executable(&script, body);
    let (url, pack) = (
        format!("file://{}", src.path().display()),
        script.to_str().unwrap(),
    );
    let clone_args = ["clone", "-q", "--no-checkout", "--filter=blob:none", &url];
    let steps: [(&Path, &[&str]); 3] = [
        (src.path(), &["config", "uploadpack.allowFilter", "true"]),
        (tmp.path(), &[&clone_args[..], &["clone"]].concat()),
        (&clone, &["config", "remote.origin.uploadpack", pack]),
    ];
    for (dir, args) in steps {
        assert!(git(dir, args).status.success(), "{args:?}");
    }
    let show = git(&clone, &["show", "origin/main:.aida/config.toml"]);
    let fetched = !show.status.success() && marker.exists();
    assert!(fetched, "fixture: {show:?}");
    std::fs::remove_file(&marker).unwrap();
    (tmp, clone, marker)
}
