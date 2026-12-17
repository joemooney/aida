//! The display checks of an attended contained Claude seat.
// trace:STORY-3597 | ai:claude

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::path::{Path, PathBuf};

use aida_core::launch_policy::{LaunchKind, LaunchVendor};
use serde_json::{json, Value};

use super::{apply, check, paste_images, resolve_paste_images, Attended, Probe, Refusal};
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
    env: &[(&str, &str)],
) -> LaunchContext {
    use aida_core::exec_context::{Environment, ExecContext, SystemClock};
    let env = Environment::from_pairs(env.iter().map(|&(k, v)| (k.into(), v.into())));
    let clock = std::sync::Arc::<SystemClock>::default();
    let exec = ExecContext::new(env, None, "/".into(), "/".into(), Default::default(), clock);
    let (kind, posture, tail) = (LaunchKind::Fresh, ContainmentPosture::Aida, Vec::new());
    let (program, cwd, set_cwd, host_main) = (program.into(), cwd.to_path_buf(), false, None);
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
    launch(LaunchVendor::Claude, "claude", args, &s.1[0], env)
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
        Probe::Blocked,
        |_| true,
    )
}

fn envs(cmd: &std::process::Command) -> BTreeMap<OsString, OsString> {
    let pairs = cmd
        .get_envs()
        .filter_map(|(k, v)| Some((k.to_owned(), v?.to_owned())));
    pairs.collect()
}

#[test]
fn story_3597_all_facts_and_a_blocked_probe_allow_the_display() {
    let s = seat();
    let fresh = || ctx(&s, argv(&s.2), &DISPLAY);
    let main = envs(&spawn_agent(&fresh()).unwrap());
    for probe in [Probe::Unknown, Probe::Open] {
        let got = apply(fresh(), &how(None, false), probe, |_| true);
        assert_eq!(envs(&spawn_agent(&got).unwrap()), main, "{probe:?}");
    }
    let mut want = main.clone();
    for (key, value) in DISPLAY {
        assert!(want.insert(key.into(), value.into()).is_none(), "{key}");
    }
    let got = apply(fresh(), &how(None, false), Probe::Blocked, |_| true);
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
    for (label, args, reason) in rows {
        assert_eq!(run(&s, args, &DISPLAY), Err(reason), "{label}");
    }
    assert_eq!(run(&s, argv(&s.2), &DISPLAY), Ok(()));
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
    let s = seat();
    let off = check(
        &ctx(&s, argv(&s.2), &DISPLAY),
        &how(None, false),
        &s.1[0],
        Probe::Blocked,
        |_| false,
    );
    assert_eq!(off, Err(Refusal::SettingOff));
}

#[test]
fn story_3597_unattended_wrapped_and_other_vendor_seats_are_refused() {
    let s = seat();
    let args = || argv(&s.2);
    let mut seats = vec![
        (ctx(&s, args(), &DISPLAY), how(Some("reviewer"), false)),
        (ctx(&s, args(), &DISPLAY), how(None, true)),
        (
            launch(LaunchVendor::Claude, "bwrap", args(), &s.1[0], &DISPLAY),
            how(None, false),
        ),
        (
            ctx(&s, args(), &DISPLAY).with_wrapper_environment(true),
            how(None, false),
        ),
        (
            launch(LaunchVendor::Codex, "claude", Vec::new(), &s.1[0], &DISPLAY),
            how(None, false),
        ),
    ];
    for marker in ["AIDA_HEADLESS", "AIDA_HEADLESS_LANE", "AIDA_CONTAINED"] {
        seats.push((
            ctx(&s, args(), &[DISPLAY[0], (marker, "1")]),
            how(None, false),
        ));
    }
    for (i, (ctx, how)) in seats.iter().enumerate() {
        let got = check(ctx, how, &s.1[0], Probe::Blocked, |_| true);
        assert_eq!(got, Err(Refusal::NotAttended), "row {i}");
    }
}

#[test]
fn story_3597_generation_gives_a_contained_seat_no_display_yet() {
    let s = seat();
    let git = |args: &[&str]| {
        let mut cmd = std::process::Command::new("git");
        cmd.arg("-C")
            .arg(&s.1[0])
            .args(["-c", "user.name=t", "-c", "user.email=t@t"]);
        assert!(cmd
            .args(["-c", "commit.gpgsign=false"])
            .args(args)
            .status()
            .unwrap()
            .success());
    };
    git(&["init", "-q", "-b", "main"]);
    git(&["commit", "-q", "--allow-empty", "-m", "init"]);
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
