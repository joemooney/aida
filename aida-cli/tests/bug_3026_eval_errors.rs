#[test]
fn eval_refusals_leave_stdout_empty() {
    let repo = tempfile::tempdir().unwrap();
    let home = tempfile::tempdir().unwrap();
    let run = |caps: &str, args: &[&str]| {
        std::process::Command::new(env!("CARGO_BIN_EXE_aida"))
            .current_dir(repo.path())
            .env_clear()
            .env("PATH", "/usr/bin:/bin")
            .env("HOME", home.path())
            .env("AIDA_SHELL_WRAPPER", caps)
            .args(args)
            .output()
            .unwrap()
    };
    let aida = |args: &[&str]| run("", args);
    let init = aida(&["init", "--git-init"]);
    assert!(init.status.success(), "{init:?}");
    for (args, reason) in [
        (&["role", "enter", "advisor"][..], "interactive TTY"),
        (&["role", "enter", "nosuch"], "No such role: nosuch"),
        (&["session", "end", "nosuch"], "No lease found for `nosuch`"),
        (&["dev", "activate"], "Cannot locate the aida repo"),
    ] {
        let out = aida(args);
        assert_eq!(out.status.code(), Some(1), "{args:?}: {out:?}");
        assert!(out.stdout.is_empty(), "{args:?}: {out:?}");
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(stderr.contains(reason), "{args:?}: {stderr}");
    }
    // A caller that asks for it, and the list of the installed shell function.
    let caps = "role,session,dev,worktree,eval-block,zsh-localopts";
    for (caps, on_stdout) in [("eval-block,refusal-on-stdout", true), (caps, false)] {
        let out = run(caps, &["role", "enter", "advisor"]);
        assert_eq!(out.status.code(), Some(1), "{caps}: {out:?}");
        let stdout = String::from_utf8_lossy(&out.stdout);
        assert_eq!(stdout.contains("interactive TTY"), on_stdout, "{out:?}");
        assert_eq!(stdout.is_empty(), !on_stdout, "{out:?}");
    }
    let show = aida(&["show", "TASK-9999"]);
    assert_eq!(show.status.code(), Some(1), "{show:?}");
    let stdout = String::from_utf8_lossy(&show.stdout);
    assert!(stdout.contains("TASK-9999"), "{show:?}");
}
