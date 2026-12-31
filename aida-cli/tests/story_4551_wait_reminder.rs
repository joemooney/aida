#![cfg(target_os = "linux")]
// trace:STORY-4551 | ai:codex
mod support;
#[allow(dead_code)]
#[path = "../../aida-testkit/src/test_exec.rs"]
mod test_exec;
#[path = "support/test_git.rs"]
mod test_git;

use fs2::FileExt;
use std::fs::{self, File};
use std::io::Read;
use std::path::Path;
use std::process::Command;

const CLI: &str = env!("CARGO_BIN_EXE_aida");
const PRIVATE: &str = "private-last-message-4551";
const USER: &str = "story-4551-operator";

fn project() -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let init = test_git::git_command()
        .current_dir(root)
        .args(["init", "-q"])
        .output()
        .unwrap();
    assert!(init.status.success(), "{init:?}");
    fs::create_dir(root.join(".aida")).unwrap();
    fs::write(
        root.join(".aida/config.toml"),
        "[agents]\nenabled = ['claude', 'codex', 'antigravity']\n",
    )
    .unwrap();
    fs::write(
        root.join(".aida/agents.toml"),
        "[agents]\ncontained = false\n",
    )
    .unwrap();
    dir
}

fn cli(root: &Path) -> Command {
    let mut cmd = Command::new(CLI);
    cmd.current_dir(root)
        .env_clear()
        .env("HOME", root)
        .env("AIDA_HOME", root)
        .env("AIDA_USER", USER)
        .env("PATH", format!("{}:/usr/bin:/bin", root.display()));
    cmd
}

fn lock(root: &Path) -> File {
    let file = File::create(root.join(".aida/wait-seat-product.lock")).unwrap();
    file.lock_exclusive().unwrap();
    file
}

fn check_stop(root: &Path, seat: Option<&str>, payload: Option<&str>, remind: bool) {
    let mut cmd = cli(root);
    cmd.args(["watch", "--stop-reminder"]);
    if let Some(seat) = seat {
        cmd.env("AIDA_ROTATION_SEAT", seat);
    }
    if let Some(payload) = payload {
        cmd.env("AIDA_HOOK_PAYLOAD", payload);
    }
    let out = cmd.output().unwrap();
    check_reply(out, remind);
}

fn check_reply(out: std::process::Output, remind: bool) {
    assert!(out.status.success() && out.stderr.is_empty(), "{out:?}");
    let text = String::from_utf8(out.stdout).unwrap();
    assert_eq!(text.lines().count(), 1);
    assert!(text.ends_with('\n'));
    let expected = if remind {
        serde_json::json!({
            "decision": "continue",
            "reason": "Your wait for mail is not running. Start this as a background command and end your turn: aida watch --until-wake --seat product"
        })
    } else {
        serde_json::json!({})
    };
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&text).unwrap(),
        expected
    );
}

#[test]
fn story_4551_stop_truth_table_and_privacy() {
    let dir = project();
    let root = dir.path();
    for running in [false, true] {
        let _lock = running.then(|| lock(root));
        for seat in [None, Some("product")] {
            for idle in [false, true] {
                for continued in [false, true] {
                    let input = serde_json::json!({
                        "fullyIdle": idle,
                        "continuationActive": continued,
                        "lastUserInput": PRIVATE,
                        "transcriptPath": "/private/transcript"
                    });
                    check_stop(
                        root,
                        seat,
                        Some(&input.to_string()),
                        seat.is_some() && idle && !continued && !running,
                    );
                }
            }
        }
    }
    fn inspect(dir: &Path) {
        for entry in fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                inspect(&path);
            } else {
                let bytes = fs::read(&path).unwrap();
                assert!(!bytes
                    .windows(PRIVATE.len())
                    .any(|b| b == PRIVATE.as_bytes()));
            }
        }
    }
    inspect(&root.join(".aida"));
}

#[test]
fn story_4551_stop_refuses_bad_inputs_and_unreadable_lock() {
    let dir = project();
    let root = dir.path();
    let valid = r#"{"fullyIdle":true,"continuationActive":false}"#;
    for input in [
        None,
        Some("not JSON"),
        Some("[true,false]"),
        Some(r#"{"fullyIdle":true,"fullyIdle":true,"continuationActive":false}"#),
        Some(r#"{"fullyIdle":true}"#),
        Some(r#"{"continuationActive":false}"#),
        Some(r#"{"fullyIdle":"true","continuationActive":false}"#),
        Some(
            r#"{"fullyIdle":true,"continuationActive":false,"lastUserInput":"private-last-message-4551""#,
        ),
    ] {
        check_stop(root, Some("product"), input, false);
    }
    check_stop(root, Some("../product"), Some(valid), false);
    check_stop(root, Some(" Product "), Some(valid), true);
    fs::create_dir(root.join(".aida/wait-seat-product.lock")).unwrap();
    check_stop(root, Some("product"), Some(valid), false);
}

#[cfg(unix)]
#[test]
fn story_4551_stop_template() {
    let dir = project();
    let root = dir.path();
    let template: serde_json::Value = serde_json::from_str(include_str!(
        "../../aida-core/templates/antigravity-hooks.json"
    ))
    .unwrap();
    let hook = template["aida-wait-reminder"]["Stop"][0]["command"]
        .as_str()
        .unwrap();
    fs::write(root.join("payload"), IDLE).unwrap();
    let run = |seated: bool, expected: &str| {
        let mut cmd = Command::new("sh");
        cmd.current_dir(root.join(".aida"))
            .env_clear()
            .env("PATH", format!("{}:/usr/bin:/bin", root.display()))
            .args(["-c", hook])
            .stdin(File::open(root.join("payload")).unwrap());
        if seated {
            cmd.env("AIDA_ROTATION_SEAT", "product");
        }
        let out = cmd.output().unwrap();
        assert!(out.status.success() && out.stderr.is_empty(), "{out:?}");
        assert_eq!(out.stdout, expected.as_bytes());
    };
    let fake = root.join("aida");
    test_exec::write_executable(
        &fake,
        format!(
            r#"#!/bin/sh
touch called
IFS= read -r event || [ -n "$event" ] || exit 1
[ "$*" = "watch --stop-reminder" ] && [ "$event" = '{IDLE}' ] || exit 1
echo '{{"decision":"continue"}}'
"#,
        ),
    );
    run(false, "{}\n");
    assert!(!root.join("called").exists());
    run(true, "{\"decision\":\"continue\"}\n");
    assert!(root.join("called").exists());
    test_exec::write_executable(&fake, "#!/bin/sh\necho partial; echo error >&2; exit 1\n");
    run(true, "{}\n");
    test_exec::write_executable(&fake, "#!/bin/sh\nexec sleep 10\n");
    run(true, "{}\n");
    fs::remove_file(fake).unwrap();
    run(true, "{}\n");
}

#[test]
fn story_4551_agent_ls_wait_at_two_widths() {
    use portable_pty::{native_pty_system, CommandBuilder, PtySize};
    let dir = project();
    let root = dir.path();
    let handle = "antigravity-product-with-a-long-handle-for-the-mail-check";
    let agents = root.join(".aida/agents");
    fs::create_dir(&agents).unwrap();
    let pid = std::process::id();
    let start = aida_core::liveness::process_start_identity(pid).unwrap();
    let namespace = aida_core::local_pid_ns().unwrap();
    let now = chrono::Utc::now().to_rfc3339();
    fs::write(agents.join("product.toml"), format!(
        "id='product'\nagent_type='antigravity'\npid={pid}\npid_start='{start}'\npid_namespace={namespace}\n\
         name='{handle}'\nrole='product'\nseat='product'\nsource='agent-launcher'\n\
         started_at='{now}'\nlast_active_at='{now}'\nworktree_path=''\n"
    )).unwrap();
    let list = |cols| {
        let mut cmd = CommandBuilder::new(CLI);
        cmd.env_clear();
        cmd.cwd(root);
        cmd.env("HOME", root);
        cmd.env("PATH", "/usr/bin:/bin");
        cmd.env("TERM", "xterm");
        cmd.args(["agent", "ls", "--format", "human"]);
        let pair = native_pty_system()
            .openpty(PtySize {
                rows: 40,
                cols,
                pixel_width: 0,
                pixel_height: 0,
            })
            .unwrap();
        let mut child = pair.slave.spawn_command(cmd).unwrap();
        drop(pair.slave);
        let mut text = String::new();
        pair.master
            .try_clone_reader()
            .unwrap()
            .read_to_string(&mut text)
            .unwrap();
        assert!(child.wait().unwrap().success(), "{text}");
        text
    };
    for running in [false, true] {
        let _lock = running.then(|| lock(root));
        let narrow = list(80);
        assert!(!narrow.contains("WAKE"), "{narrow}");
        let note = format!("not waiting for mail: {handle}");
        assert_eq!(
            narrow.lines().any(|line| line == note),
            !running,
            "{narrow}"
        );
        let wide = list(200);
        assert!(wide.contains("WAKE") && !wide.contains(&note), "{wide}");
        let state = if running {
            "waits for mail"
        } else {
            "not waiting for mail"
        };
        assert!(
            wide.lines()
                .any(|line| line.contains(handle) && line.contains(state)),
            "{wide}"
        );
    }
}

#[test]
fn story_4551_early_previews_match_the_launch() {
    for seated in [true, false] {
        let dir = project();
        let root = dir.path();
        let grant = support::grant_seat_for(root, root, USER, "advisor", &["product"]);
        test_exec::write_executable(
            &root.join("agy"),
            r#"#!/bin/sh
case " $* " in *" --probe-seat "*) echo 'seat_grant_valid=true expected_seat=true'; exit 0;; esac
case "$1" in --version) echo 1.6.5; exit 0;; esac
cat "$AIDA_AGENT_CONTEXT_FILE" > launch.txt
"#,
        );
        let launch = |preview: Option<&str>| {
            let mut cmd = cli(root);
            cmd.env("AIDA_SESSION_GRANT", &grant).args([
                "agent",
                "new",
                "antigravity",
                "--role",
                "product",
                "--no-title",
            ]);
            if seated {
                cmd.args(["--seat", "product"]);
            }
            if let Some(flag) = preview {
                cmd.arg(flag);
            }
            let out = cmd.output().unwrap();
            assert!(out.status.success(), "{out:?}");
            String::from_utf8(out.stdout).unwrap()
        };
        let context = launch(Some("--show-context"));
        let contract = launch(Some("--no-exec"));
        assert!(!root.join("launch.txt").exists());
        launch(None);
        let real = fs::read_to_string(root.join("launch.txt")).unwrap();
        let start = if seated {
            "Start `aida watch --until-wake --seat product`"
        } else {
            "Other agents send you mail here."
        };
        let guidance = real.lines().find(|line| line.starts_with(start)).unwrap();
        for preview in [context, contract] {
            assert!(preview.lines().any(|line| line == guidance), "{preview}");
            assert_eq!(
                preview.contains("Other agents send you mail here."),
                !seated
            );
        }
    }
}

// trace:STORY-4551 | ai:codex
const IDLE: &str = r#"{"fullyIdle":true,"continuationActive":false}"#;

#[cfg(unix)]
fn installed_stop(root: &Path, legacy: bool) -> Command {
    use std::os::unix::fs::symlink;
    aida_core::scaffolding::codex_hooks::scaffold_antigravity_hooks(root, false).unwrap();
    let path = root.join(".agents/hooks.json");
    if legacy {
        // Stop command from main before the byte checks moved into aida.
        let mut hooks: serde_json::Value =
            serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        hooks["aida-wait-reminder"]["Stop"][0]["command"] = serde_json::json!(
            r###"if [ -n "${AIDA_ROTATION_SEAT:-}" ] && top=$(git rev-parse --show-toplevel 2>/dev/null) && p=$(cat 2>/dev/null) && answer=$(cd "$top" && AIDA_HOOK_PAYLOAD="$p" timeout 4 aida watch --stop-reminder) 2>/dev/null && [ -n "$answer" ]; then printf '%s\n' "$answer"; else printf '{}\n'; fi"###
        );
        fs::write(&path, hooks.to_string()).unwrap();
    }
    let hooks: serde_json::Value = serde_json::from_slice(&fs::read(path).unwrap()).unwrap();
    let hook = hooks["aida-wait-reminder"]["Stop"][0]["command"]
        .as_str()
        .unwrap();
    symlink(CLI, root.join("aida")).unwrap();
    for tool in ["git", "timeout"] {
        symlink(Path::new("/usr/bin").join(tool), root.join(tool)).unwrap();
    }
    let mut cmd = Command::new("/bin/bash");
    cmd.current_dir(root.join(".agents"))
        .env_clear()
        .env("PATH", root)
        .env("AIDA_ROTATION_SEAT", "product")
        .args(["-c", hook]);
    if legacy {
        cmd.env("PATH", format!("{}:/usr/bin", root.display()));
    }
    cmd
}

#[cfg(unix)]
fn check_installed(input: &[u8], remind: bool, legacy: bool) {
    let dir = project();
    let root = dir.path();
    let payload = root.join("payload");
    fs::write(&payload, input).unwrap();
    let out = installed_stop(root, legacy)
        .stdin(File::open(payload).unwrap())
        .output()
        .unwrap();
    check_reply(out, remind);
}

#[test]
fn story_4551_s4_without_python_or_cat() {
    check_installed(IDLE.as_bytes(), true, false);
}

#[test]
fn story_4551_s4_trailing_line_feeds() {
    for size in [131072, 131073] {
        let mut input = IDLE.as_bytes().to_vec();
        input.resize(size, b'\n');
        check_installed(&input, true, false);
    }
}

#[test]
fn story_4551_s4_one_mib_limit() {
    let mut input = IDLE.as_bytes().to_vec();
    input.resize(1024 * 1024, b'\n');
    check_installed(&input, true, false);
    input.push(b'\n');
    check_installed(&input, false, false);
}

#[test]
fn story_4551_s4_installed_stop_refuses_nul() {
    check_installed(IDLE.as_bytes(), true, false);
    for input in [
        IDLE.replace("true", "tr\0ue"),
        format!("\0{IDLE}"),
        format!("{IDLE}\0"),
    ] {
        check_installed(input.as_bytes(), false, false);
    }
}

#[test]
fn story_4551_s4_invalid_input() {
    for input in [
        &b"{\"fullyIdle\":true,\"continuationActive\":false,\"text\":\"\xff\"}"[..],
        b"{",
        b"",
    ] {
        check_installed(input, false, false);
    }
}

#[test]
fn story_4551_s4_legacy_hook() {
    check_installed(IDLE.as_bytes(), true, true);
}

#[test]
fn story_4551_s4_open_pipe_times_out() {
    use std::io::Write;
    use std::process::Stdio;
    let dir = project();
    let start = std::time::Instant::now();
    let mut child = installed_stop(dir.path(), false)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut writer = child.stdin.take().unwrap();
    writer.write_all(IDLE.as_bytes()).unwrap();
    let out = child.wait_with_output().unwrap();
    assert!(start.elapsed().as_secs_f64() < 5.0);
    check_reply(out, false);
}

// trace:STORY-4551 | ai:codex
#[test]
fn story_4551_s4_preview_matches_child_seat() {
    for (vendor, binary) in [
        ("claude", "claude"),
        ("codex", "codex"),
        ("antigravity", "agy"),
    ] {
        for seated in [false, true] {
            for no_context in [false, true] {
                let dir = project();
                let root = dir.path();
                let grant = support::grant_seat_for(root, root, USER, "advisor", &["product"]);
                test_exec::write_executable(
                    &root.join(binary),
                    r#"#!/bin/sh
case " $* " in *" --probe-seat "*) echo 'seat_grant_valid=true expected_seat=true'; exit 0;; esac
case "$1" in --version) echo 1.6.5; exit 0;; esac
env > child.env
"#,
                );
                let launch = |preview: bool| {
                    let mut cmd = cli(root);
                    cmd.env("AIDA_SESSION_GRANT", &grant);
                    cmd.args(["agent", "new", vendor, "--role", "product", "--no-title"]);
                    if seated {
                        cmd.args(["--seat", "product"]);
                    }
                    if no_context {
                        cmd.arg("--no-context");
                    }
                    if preview {
                        cmd.arg("--no-exec");
                    }
                    let out = cmd.output().unwrap();
                    assert!(out.status.success(), "{vendor}: {out:?}");
                    String::from_utf8(out.stdout).unwrap()
                };
                let preview = launch(true);
                launch(false);
                let child = fs::read_to_string(root.join("child.env")).unwrap();
                let expected = if seated {
                    vec!["AIDA_ROTATION_SEAT=product"]
                } else {
                    vec![]
                };
                for text in [&child, &preview] {
                    let lines: Vec<_> = text
                        .lines()
                        .map(str::trim)
                        .filter(|line| line.starts_with("AIDA_ROTATION_SEAT="))
                        .collect();
                    assert_eq!(
                        lines, expected,
                        "{vendor} seated={seated} no_context={no_context}"
                    );
                }
            }
        }
    }
}
