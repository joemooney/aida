#[path = "support/test_git.rs"]
mod test_git;
#[test]
fn fresh_project_links_printed_id_and_trace() {
    let tmp = tempfile::tempdir().unwrap();
    let (repo, home) = (tmp.path().join("repo"), tmp.path().join("home"));
    std::fs::create_dir(&repo).unwrap();
    std::fs::create_dir(&home).unwrap();
    let git = |args: &[&str]| {
        let mut git = test_git::git_command();
        let out = git.current_dir(&repo).args(args).output().unwrap();
        assert!(out.status.success(), "git {args:?}: {out:?}");
    };
    let aida = |args: &[&str]| {
        let mut cmd = std::process::Command::new(env!("CARGO_BIN_EXE_aida"));
        cmd.current_dir(&repo)
            .env_clear()
            .env("PATH", std::env::var_os("PATH").unwrap())
            .env("HOME", &home)
            .env("NO_COLOR", "1")
            .args(["--format", "human"])
            .args(args);
        let out = cmd.output().unwrap();
        assert!(out.status.success(), "aida {args:?}: {out:?}");
        String::from_utf8(out.stdout).unwrap()
    };
    git(&["init", "-q", "-b", "main"]);
    git(&["config", "user.email", "test@example.com"]);
    git(&["config", "user.name", "Test"]);
    git(&["commit", "-q", "--allow-empty", "-m", "initial"]);
    aida(&["init"]);
    let added = aida(&["add", "Build login page"]);
    let token = |prefix| {
        let tail = added.split_once(prefix).unwrap().1;
        tail.split_whitespace().next().unwrap()
    };
    let id = token("Added: ");
    assert!(id.starts_with("TASK-") && id.len() == 41, "{added}");
    let subject = format!("feat: login page ({id})");
    git(&["commit", "-q", "--allow-empty", "-m", &subject]);
    let show = || aida(&["show", id, "--full"]);
    let output = show();
    assert!(output.contains("Commits (1)"), "{output}");
    assert!(output.contains(&subject), "{output}");
    let trace = token("// trace:");
    std::fs::write(repo.join("login.rs"), format!("// trace:{trace}\n")).unwrap();
    git(&["add", "login.rs"]);
    git(&["commit", "-q", "-m", "trace login"]);
    let output = show();
    assert!(output.contains("Files traced (1)"), "{output}");
    assert!(output.contains("login.rs"), "{output}");
}
