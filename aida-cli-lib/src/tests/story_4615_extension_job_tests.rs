//! STORY-4615: a job of the person's own `~/.aida/schedule.toml` may start
//! one extension program; a file of the repository never can.
// trace:STORY-4615 | ai:claude
use super::*;
use std::cell::RefCell;
use std::os::unix::fs::PermissionsExt;

struct Fx {
    tmp: tempfile::TempDir,
    root: PathBuf,
    home: PathBuf,
    bin: PathBuf,
    _env: crate::test_env::EnvVarsGuard,
}

fn chmod(path: &Path, mode: u32) {
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
}

fn fx() -> Fx {
    let tmp = tempfile::tempdir().unwrap();
    let base = tmp.path().canonicalize().unwrap();
    let (root, home, bin) = (base.join("project"), base.join("home"), base.join("bin"));
    for dir in [root.join(".aida"), home.join(".aida"), bin.clone()] {
        std::fs::create_dir_all(&dir).unwrap();
    }
    for dir in [&base, &root, &home, &home.join(".aida"), &bin] {
        chmod(dir, 0o755);
    }
    // AIDA_FOO in this process too: the child must not inherit it.
    let _env = crate::test_env::EnvVarsGuard::set(&[
        ("AIDA_HOME", home.to_str().unwrap()),
        ("AIDA_FOO", "leak"),
    ]);
    Fx {
        tmp,
        root,
        home,
        bin,
        _env,
    }
}

impl Fx {
    /// A program that records its folder, arguments and environment.
    fn program(&self, dir: &Path, name: &str) -> PathBuf {
        let path = dir.join(name);
        let out = self.out(name);
        crate::test_exec::write_executable(
            &path,
            format!(
                "#!/bin/sh\npwd > '{o}.pwd'\nfor a in \"$@\"; do printf '[%s]\\n' \"$a\"; done > '{o}.args'\nenv > '{o}.env'\n",
                o = out.display()
            ),
        );
        path
    }

    fn out(&self, name: &str) -> PathBuf {
        self.tmp.path().join(format!("ran-{name}"))
    }

    fn ran(&self, name: &str) -> bool {
        self.out(name).with_extension("pwd").exists()
    }

    fn personal(&self, body: &str) {
        let path = self.home.join(".aida").join(GLOBAL_SCHEDULE_FILE);
        std::fs::write(&path, body).unwrap();
        chmod(&path, 0o644);
    }

    fn repo(&self, body: &str) {
        std::fs::write(self.root.join(".aida/config.toml"), body).unwrap();
    }

    fn job(&self, name: &str, program: &Path, project: &Path) -> String {
        format!(
            "[[schedule.jobs]]\nname = \"{name}\"\nextension = \"{}\"\nproject = \"{}\"\nevery = \"1d\"\nenabled = true\n\n",
            program.display(),
            project.display()
        )
    }

    fn rows(&self, root: &Path) -> Vec<StatusRow> {
        status_rows(root, &all_tasks(root).unwrap(), Utc::now(), Ok(None)).unwrap()
    }
}

fn row<'a>(rows: &'a [StatusRow], name: &str) -> &'a StatusRow {
    rows.iter()
        .find(|r| r.name == name)
        .unwrap_or_else(|| panic!("{name}"))
}

// a) Through the real tick, both files present: a repository entry with
// `extension` starts nothing, under an equal name or its own.
#[test]
fn story_4615_repository_file_never_starts_a_program() {
    let fx = fx();
    let mine = fx.program(&fx.bin, "aida-mine");
    let hidden = fx.program(&fx.bin, "aida-hidden");
    let repo_same = fx.program(&fx.bin, "aida-repo-same");
    let repo_own = fx.program(&fx.bin, "aida-repo-own");
    fx.personal(&format!(
        "{}{}",
        fx.job("branch-cleanup", &hidden, &fx.root),
        fx.job("mine", &mine, &fx.root)
    ));
    fx.repo(&format!(
        "{}{}",
        fx.job("branch-cleanup", &repo_same, &fx.root),
        fx.job("repo-own", &repo_own, &fx.root)
    ));
    let run = run_tick(&fx.root, false, None).unwrap();
    assert!(
        fx.ran("aida-mine"),
        "the personal job runs: {:?}",
        run.lines
    );
    for name in ["aida-hidden", "aida-repo-same", "aida-repo-own"] {
        assert!(!fx.ran(name), "{name} started: {:?}", run.lines);
    }
    let rows = fx.rows(&fx.root);
    for name in ["branch-cleanup", "repo-own"] {
        let r = row(&rows, name);
        assert_eq!((r.status.as_str(), r.source), ("invalid", "project"));
        assert_eq!(r.problem.as_deref(), Some(NOT_ALLOWED));
    }
    let note = row(&rows, "branch-cleanup").note.as_deref().unwrap();
    assert!(note.contains("hides the extension job"), "{note}");
    assert!(run.unsupported.is_empty());
}

// b) The allowed job runs in the project folder with exactly its arguments.
#[test]
fn story_4615_runs_in_the_project_with_exact_arguments() {
    let fx = fx();
    let prog = fx.program(&fx.bin, "aida-args");
    fx.personal(&format!(
        "{}\nargs = [\"--report\", \"a b\", \"it's \\\"q\\\"\", \"$(x)\"]\n",
        fx.job("args", &prog, &fx.root).trim_end()
    ));
    let run = run_tick(&fx.root, false, None).unwrap();
    assert!(
        run.lines.contains(&"schedule tick: args ok".to_string()),
        "{:?}",
        run.lines
    );
    let out = fx.out("aida-args");
    let pwd = std::fs::read_to_string(out.with_extension("pwd")).unwrap();
    assert_eq!(Path::new(pwd.trim()), fx.root);
    let args = std::fs::read_to_string(out.with_extension("args")).unwrap();
    assert_eq!(args, "[--report]\n[a b]\n[it's \"q\"]\n[$(x)]\n");
}

// c) Another project: neither run nor shown. A missing project: shown with
// its reason everywhere, nothing starts.
#[test]
fn story_4615_project_scopes_the_job() {
    let fx = fx();
    let other = fx.tmp.path().canonicalize().unwrap().join("other");
    std::fs::create_dir_all(other.join(".aida")).unwrap();
    let gone = fx.tmp.path().join("gone");
    let elsewhere = fx.program(&fx.bin, "aida-elsewhere");
    let lost = fx.program(&fx.bin, "aida-lost");
    fx.personal(&format!(
        "{}{}",
        fx.job("elsewhere", &elsewhere, &other),
        fx.job("lost", &lost, &gone)
    ));
    run_tick(&fx.root, false, None).unwrap();
    assert!(!fx.ran("aida-elsewhere") && !fx.ran("aida-lost"));
    let rows = fx.rows(&fx.root);
    assert!(rows.iter().all(|r| r.name != "elsewhere"));
    for root in [&fx.root, &other] {
        let rows = fx.rows(root);
        let r = row(&rows, "lost");
        assert_eq!(r.status, "invalid");
        assert!(r
            .problem
            .as_deref()
            .unwrap()
            .contains("project folder missing"));
    }
    assert!(row(&fx.rows(&other), "elsewhere").problem.is_none());
}

// d) Every unsafe program starts nothing and shows its reason.
#[test]
fn story_4615_unsafe_programs_start_nothing() {
    let fx = fx();
    let base = fx.tmp.path().canonicalize().unwrap();
    let wrong_name = fx.program(&fx.bin, "branch-cleanup");
    let folder = fx.bin.join("aida-folder");
    std::fs::create_dir(&folder).unwrap();
    let plain = fx.bin.join("aida-plain");
    std::fs::write(&plain, "#!/bin/sh\ntouch never\n").unwrap();
    let everybody = fx.program(&fx.bin, "aida-everybody");
    chmod(&everybody, 0o777);
    let open = base.join("open");
    std::fs::create_dir_all(open.join("sub")).unwrap();
    chmod(&open.join("sub"), 0o755);
    let under_open = fx.program(&open.join("sub"), "aida-under-open");
    chmod(&open, 0o777);
    let bad_target = fx.program(&open, "evil");
    let link = fx.bin.join("aida-link");
    std::os::unix::fs::symlink(&bad_target, &link).unwrap();
    // The link itself lies in the open folder; what it points to is safe.
    let open_link = open.join("aida-open-link");
    std::os::unix::fs::symlink(fx.program(&fx.bin, "aida-safe"), &open_link).unwrap();
    let cases: [(&str, PathBuf, &str); 9] = [
        ("gone", fx.bin.join("aida-gone"), "program not found"),
        ("open-link", open_link, "unsafe folder above the program"),
        (
            "relative",
            PathBuf::from("aida-relative"),
            "path not absolute",
        ),
        ("wrong-name", wrong_name, "name is not aida-<name>"),
        ("folder", folder, "not a regular file"),
        ("plain", plain, "not executable"),
        ("everybody", everybody, "unsafe owner or mode"),
        ("under-open", under_open, "unsafe folder above the program"),
        ("link", link, "unsafe folder above the program"),
    ];
    fx.personal(
        &cases
            .iter()
            .map(|(name, path, _)| fx.job(name, path, &fx.root))
            .collect::<String>(),
    );
    let run = run_tick(&fx.root, false, None).unwrap();
    for name in [
        "branch-cleanup",
        "aida-everybody",
        "aida-under-open",
        "aida-safe",
        "evil",
    ] {
        assert!(!fx.ran(name), "{name} started: {:?}", run.lines);
    }
    assert!(!fx.root.join("never").exists());
    let rows = fx.rows(&fx.root);
    let store = store_root(&fx.root);
    for (name, _, short) in &cases {
        let r = row(&rows, name);
        assert_eq!(r.status, "invalid", "{name}");
        let problem = r.problem.as_deref().unwrap();
        assert!(problem.contains(&format!("({short})")), "{name}: {problem}");
        let ledger = schedule_ledger::load(&store, name).unwrap();
        assert_eq!(ledger.result.as_deref(), Some("failed:127"), "{name}");
    }
}

// e) Mode 775 with the person's private group runs.
#[test]
fn story_4615_private_group_may_write() {
    use std::os::unix::fs::MetadataExt;
    let fx = fx();
    let prog = fx.program(&fx.bin, "aida-group");
    chmod(&prog, 0o775);
    chmod(&fx.bin, 0o775);
    fx.personal(&fx.job("group", &prog, &fx.root));
    run_tick(&fx.root, false, None).unwrap();
    let private = crate::launch::review_runner::current_private_primary_gid();
    let gid = std::fs::metadata(&prog).unwrap().gid();
    // A host without a private group (some CI users) must refuse instead.
    assert_eq!(
        fx.ran("aida-group"),
        private == Some(gid),
        "{private:?} {gid}"
    );
}

// f) A personal file writable for everybody: its extension stays off, its
// other jobs run.
#[test]
fn story_4615_unsafe_personal_file_keeps_its_other_jobs() {
    let fx = fx();
    let prog = fx.program(&fx.bin, "aida-off");
    fx.personal(&format!(
        "{}[[schedule.jobs]]\nname = \"plain\"\ncommand = \"doctor\"\nevery = \"1d\"\nenabled = true\n",
        fx.job("off", &prog, &fx.root)
    ));
    chmod(&fx.home.join(".aida").join(GLOBAL_SCHEDULE_FILE), 0o666);
    let config = load_registry(&fx.root).unwrap().unwrap();
    let ran = RefCell::new(Vec::new());
    let mut state = ScheduleState::default();
    tick_with_executor(&fx.root, config, &mut state, Utc::now(), false, |_, c| {
        ran.borrow_mut().push(c.display);
        Ok(TaskOutcome {
            status: 0,
            stdout: String::new(),
            stderr: String::new(),
        })
    })
    .unwrap();
    assert_eq!(*ran.borrow(), vec!["doctor"]);
    assert!(!fx.ran("aida-off"));
    let problem = row(&fx.rows(&fx.root), "off").problem.clone().unwrap();
    assert!(problem.contains("schedule file"), "{problem}");
}

// g) Never from a hook tick, never from `run` without a name; `run <job>`
// starts it.
#[test]
fn story_4615_hook_and_unnamed_run_leave_it_out() {
    let fx = fx();
    let prog = fx.program(&fx.bin, "aida-named");
    fx.personal(&fx.job("named", &prog, &fx.root));
    run_tick(&fx.root, true, None).unwrap();
    assert!(!fx.ran("aida-named"), "hook tick started it");
    let never = |_: &Path, _: &ScheduledCommand| -> Result<TaskOutcome> { unreachable!() };
    let lines = run_now(&fx.root, None, never).unwrap();
    assert!(!fx.ran("aida-named"), "unnamed run started it");
    assert_eq!(
        lines,
        vec!["schedule run: extension jobs start only by name or from the timer, left out: named"]
    );
    let lines = run_now(&fx.root, Some("named"), never).unwrap();
    assert!(fx.ran("aida-named"), "{lines:?}");
}

// h) The child sees no AIDA_* variable but AIDA_HOME and the child marker.
#[test]
fn story_4615_child_environment_carries_no_identity() {
    let fx = fx();
    let prog = fx.program(&fx.bin, "aida-env");
    fx.personal(&fx.job("env", &prog, &fx.root));
    let task = load_registry(&fx.root).unwrap().unwrap().tasks.remove(0);
    let path = aida_core::exec_context::Environment::capture()
        .get("PATH")
        .unwrap()
        .to_owned();
    let env = aida_core::exec_context::Environment::from_pairs(
        [
            ("PATH", path.to_str().unwrap()),
            ("AIDA_SESSION_ROLE", "advisor"),
            ("AIDA_SESSION_GRANT", "grant"),
            ("AIDA_AGENT_SEAT", "seat"),
            ("AIDA_FOO", "foo"),
            ("AIDA_HOME", fx.home.to_str().unwrap()),
        ]
        .map(|(k, v)| (k.into(), v.into())),
    );
    let ext = task.extension.as_ref().unwrap();
    let out = run_extension(&fx.root, &task, ext, &env, SCHEDULED_COMMAND_TIMEOUT);
    assert_eq!(out.status, 0, "{out:?}");
    let seen = std::fs::read_to_string(fx.out("aida-env").with_extension("env")).unwrap();
    let aida: Vec<&str> = seen.lines().filter(|l| l.starts_with("AIDA_")).collect();
    let mut aida = aida
        .into_iter()
        .map(|l| l.split('=').next().unwrap())
        .collect::<Vec<_>>();
    aida.sort();
    assert_eq!(aida, vec!["AIDA_HOME", "AIDA_SCHEDULE_CHILD"], "{seen}");
}

fn files_under(dir: &Path, out: &mut Vec<PathBuf>) {
    for entry in std::fs::read_dir(dir).into_iter().flatten().flatten() {
        let path = entry.path();
        if path.is_dir() {
            files_under(&path, out);
        } else {
            out.push(path);
        }
    }
}

// i) A failure reaches the ledger, the event, the due job and the routed
// mail as `exit N` only: no path, no argument, no output.
#[test]
fn story_4615_store_sees_only_the_exit() {
    let fx = fx();
    let dir = fx.tmp.path().canonicalize().unwrap().join("secretpath");
    std::fs::create_dir(&dir).unwrap();
    chmod(&dir, 0o755);
    let prog = dir.join("aida-fails");
    crate::test_exec::write_executable(
        &prog,
        "#!/bin/sh\necho secretout\necho secreterr >&2\nexit 3\n",
    );
    fx.personal(&format!(
        "{}\nargs = [\"secretarg\"]\n",
        fx.job("fails", &prog, &fx.root).trim_end()
    ));
    fx.repo(
        "[[schedule.jobs]]\nname = \"fails-route\"\nseats = [\"advisor\"]\non = [\"CronJobFailed:fails\"]\nprompt = \"look at it\"\nenabled = true\n",
    );
    run_tick(&fx.root, false, None).unwrap();
    // Step past the tick's min-gap so the route sees the failure event.
    let mut state = load_state(&fx.root).unwrap();
    state.last_tick_at = state.last_tick_at.map(|t| t - Duration::minutes(5));
    save_state(&fx.root, &state).unwrap();
    let run = run_tick(&fx.root, false, None).unwrap();
    assert!(
        run.lines
            .iter()
            .any(|l| l.starts_with("schedule tick: fails-route due")),
        "{:?}",
        run.lines
    );
    let store = store_root(&fx.root);
    let failure = schedule_ledger::load(&store, "fails-route")
        .unwrap()
        .due_failure
        .unwrap();
    assert_eq!(failure.error.as_deref(), Some("exit 3"));
    let mut files = Vec::new();
    files_under(&fx.root, &mut files);
    let names: Vec<String> = files.iter().map(|p| p.display().to_string()).collect();
    for part in ["events.jsonl", "/schedule/fails.yaml", "mailbox"] {
        assert!(
            names.iter().any(|n| n.contains(part)),
            "{part} not written: {names:?}"
        );
    }
    for file in &files {
        let body = String::from_utf8_lossy(&std::fs::read(file).unwrap()).into_owned();
        assert!(!body.contains("secret"), "{}: {body}", file.display());
    }
}

// j) A hanging program ends at its limit with its process group; the next
// job still runs.
#[test]
fn story_4615_hanging_program_is_killed_with_its_child() {
    let fx = fx();
    let pid = fx.tmp.path().join("child.pid");
    let hang = fx.bin.join("aida-hang");
    crate::test_exec::write_executable(
        &hang,
        format!(
            "#!/bin/sh\nsleep 60 &\necho $! > '{}'\nwait\n",
            pid.display()
        ),
    );
    let next = fx.program(&fx.bin, "aida-next");
    fx.personal(&format!(
        "{}{}",
        fx.job("hang", &hang, &fx.root),
        fx.job("next", &next, &fx.root)
    ));
    let tasks = load_registry(&fx.root).unwrap().unwrap().tasks;
    let env = aida_core::exec_context::Environment::capture();
    let timeout = std::time::Duration::from_secs(2);
    let out = run_extension(
        &fx.root,
        &tasks[0],
        tasks[0].extension.as_ref().unwrap(),
        &env,
        timeout,
    );
    assert_eq!(out.status, TIMEOUT_EXIT_STATUS);
    assert_eq!(
        out.stderr,
        "timed out: hang did not complete within 2s (killed)"
    );
    let child: i32 = std::fs::read_to_string(&pid)
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    std::thread::sleep(std::time::Duration::from_millis(200));
    // SAFETY: signal 0 only probes whether the pid exists.
    let alive = unsafe { libc::kill(child, 0) } == 0;
    assert!(!alive, "the program's child {child} survived");
    let out = run_extension(
        &fx.root,
        &tasks[1],
        tasks[1].extension.as_ref().unwrap(),
        &env,
        timeout,
    );
    assert_eq!(out.status, 0);
    assert!(fx.ran("aida-next"));
}

// An entry error of one extension job leaves the file and its other jobs.
#[test]
fn story_4615_entry_errors_stay_with_their_job() {
    let fx = fx();
    let prog = fx.program(&fx.bin, "aida-ok");
    fx.personal(&format!(
        "{}[[schedule.jobs]]\nname = \"no-schedule\"\nextension = \"{p}\"\nproject = \"{r}\"\n\n\
         [[schedule.jobs]]\nname = \"both\"\ncommand = \"doctor\"\nextension = \"{p}\"\nproject = \"{r}\"\nevery = \"1d\"\nenabled = true\n\n\
         [[schedule.jobs]]\nname = \"no-project\"\nextension = \"{p}\"\nevery = \"1d\"\nenabled = true\n\n\
         [[schedule.jobs]]\nname = \"typed\"\nextension = \"{p}\"\nargs = \"--report\"\nproject = \"{r}\"\nevery = \"1d\"\nenabled = true\n\n\
         [[schedule.jobs]]\nname = \"typed-arg\"\nextension = \"{p}\"\nargs = [\"a\", 1]\nproject = \"{r}\"\nevery = \"1d\"\nenabled = true\n\n\
         [[schedule.jobs]]\nname = \"typed-program\"\nextension = 7\nproject = \"{r}\"\nevery = \"1d\"\nenabled = true\n\n\
         [[schedule.jobs]]\nname = \"typed-project\"\nextension = \"{p}\"\nproject = 7\nevery = \"1d\"\nenabled = true\n\n\
         [[schedule.jobs]]\nname = \"near-project\"\nextension = \"{p}\"\nproject = \"near/nowhere\"\nevery = \"1d\"\nenabled = true\n\n\
         [[schedule.jobs]]\nname = \"prompt\"\nprompt = \"look\"\nextension = \"{p}\"\nproject = \"{r}\"\nevery = \"1d\"\nenabled = true\n\n\
         [[schedule.jobs]]\nname = \"seat\"\nkind = \"seat\"\nextension = \"{p}\"\nproject = \"{r}\"\nevery = \"1d\"\nenabled = true\n",
        fx.job("ok", &prog, &fx.root),
        p = prog.display(),
        r = fx.root.display()
    ));
    let rows = fx.rows(&fx.root);
    assert!(row(&rows, "ok").problem.is_none());
    for (name, why) in [
        ("no-schedule", "needs a schedule"),
        ("both", "exactly one of"),
        ("no-project", "needs `project"),
        ("typed", "a list of strings"),
        ("typed-arg", "a list of strings"),
        ("typed-program", "a list of strings"),
        ("typed-project", "a list of strings"),
        ("near-project", "needs `project"),
        ("prompt", "exactly one of"),
        ("seat", "exactly one of"),
    ] {
        let r = row(&rows, name);
        assert_eq!(r.status, "invalid", "{name}");
        assert!(!r.enabled, "{name}");
        assert!(
            r.problem.as_deref().unwrap().contains(why),
            "{name}: {:?}",
            r.problem
        );
    }
}

// Condition 1 of the signature: a contained lane cannot write the person's
// `~/.aida` (schedule file, extensions). Its write set holds no path inside
// it and no folder above it, for a project inside the home folder too.
#[test]
fn story_4615_contained_write_set_misses_the_personal_aida_folder() {
    let _env = crate::test_env::env_lock();
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path().canonicalize().unwrap().join("home");
    let root = home.join("proj");
    std::fs::create_dir_all(&root).unwrap();
    let git = crate::test_git::git_command()
        .args(["init", "-q"])
        .current_dir(&root)
        .output()
        .unwrap();
    assert!(git.status.success(), "{git:?}");
    let set = crate::session::contained_write_set_for_new_linked_worktree(None, &root).unwrap();
    let roots = crate::session::contained_session_write_roots_from(&root);
    let personal: Vec<PathBuf> = std::iter::once(home.join(".aida"))
        .chain(crate::home_dir().map(|h| h.join(".aida")))
        .collect();
    assert!(!set.grant_paths.is_empty());
    for path in set.grant_paths.iter().chain(&roots) {
        for aida in &personal {
            assert!(
                !path.starts_with(aida) && !aida.starts_with(path),
                "{} reaches {}",
                path.display(),
                aida.display()
            );
        }
    }
}

// ---- Round 2 -------------------------------------------------------------

const PLAIN: &str =
    "[[schedule.jobs]]\nname = \"plain\"\ncommand = \"doctor\"\nevery = \"1d\"\nenabled = true\n";

impl Fx {
    /// `aida` for the built-in jobs: appends its arguments to `aida-calls`.
    fn fake_aida(&self) -> crate::kernel::test_aida_exe::Guard {
        let path = self.bin.join("aida-fake");
        let log = self.tmp.path().join("aida-calls");
        crate::test_exec::write_executable(
            &path,
            format!("#!/bin/sh\necho \"$*\" >> '{}'\n", log.display()),
        );
        crate::kernel::test_aida_exe::set(path)
    }

    fn calls(&self) -> Vec<String> {
        let log = std::fs::read_to_string(self.tmp.path().join("aida-calls")).unwrap_or_default();
        let mut calls: Vec<String> = log.lines().map(String::from).collect();
        calls.sort();
        calls
    }

    /// The schedule file of the home folder `home`, an extension job `ext`
    /// for `root` and the doctor job `plain`.
    fn personal_in(&self, home: &Path, root: &Path) {
        std::fs::create_dir_all(home.join(".aida")).unwrap();
        let prog = self.program(&self.bin, "aida-ext");
        let path = home.join(".aida").join(GLOBAL_SCHEDULE_FILE);
        std::fs::write(&path, format!("{}{PLAIN}", self.job("ext", &prog, root))).unwrap();
        chmod(&path, 0o644);
    }

    /// A linked worktree of the project, beside it.
    fn linked_worktree(&self) -> PathBuf {
        let wt = self.root.with_file_name("wt");
        let out = crate::test_git::git_command()
            .arg("-C")
            .arg(&self.root)
            .args(["worktree", "add", "-q", "-b", "wt"])
            .arg(&wt)
            .output()
            .unwrap();
        assert!(out.status.success(), "{out:?}");
        std::fs::create_dir_all(wt.join(".aida")).unwrap();
        chmod(&wt, 0o755);
        wt
    }

    /// The typed `aida schedule <args>`: the command always gets the store of
    /// the main checkout, also when it is called from a linked worktree.
    fn command(&self, args: &[&str]) -> Result<()> {
        let cli = crate::TEST_CLI
            .try_parse_from(["aida", "schedule"].iter().chain(args))
            .unwrap();
        let inner = &cli.command.registered::<ScheduleArgs>().inner;
        handle_schedule_command(inner, &self.root.join(".aida-store"), None)
    }

    /// Through a real tick from `root`: the extension stays off with the
    /// reason, the doctor job of the same file runs.
    fn assert_not_personal(&self, root: &Path) {
        let lines = tick(root, false, None).unwrap();
        assert!(!self.ran("aida-ext"), "the extension started: {lines:?}");
        assert_eq!(self.calls(), vec!["doctor"], "{lines:?}");
        let rows = self.rows(root);
        assert_eq!(row(&rows, "ext").problem.as_deref(), Some(NOT_PERSONAL));
        assert!(!row(&rows, "ext").enabled, "a refused job is off");
    }
}

/// `target` spelled relative to the current folder.
fn relative(target: &Path) -> PathBuf {
    let cwd = std::env::current_dir().unwrap();
    let mut path: PathBuf = cwd.components().skip(1).map(|_| "..").collect();
    path.push(target.strip_prefix("/").unwrap());
    path
}

// a) AIDA_HOME relative: the file is not the person's own, whether it
// resolves into the project or beside it.
#[test]
fn story_4615_relative_home_starts_nothing() {
    for (in_project, mode) in [(true, 0o644), (false, 0o644), (false, 0o666)] {
        let mut fx = fx();
        let _aida = fx.fake_aida();
        let home = if in_project {
            fx.root.clone()
        } else {
            fx.home.clone()
        };
        fx.personal_in(&home, &fx.root);
        chmod(&home.join(".aida").join(GLOBAL_SCHEDULE_FILE), mode);
        let rel = relative(&home);
        assert!(rel.is_relative() && rel.canonicalize().unwrap() == home);
        fx._env.set_key("AIDA_HOME", &rel);
        fx.assert_not_personal(&fx.root);
    }
}

// b) ~/.aida/schedule.toml is a link to a file in the project.
#[test]
fn story_4615_linked_schedule_file_in_the_project_starts_nothing() {
    let fx = fx();
    let _aida = fx.fake_aida();
    fx.personal_in(&fx.root.join("in-repo"), &fx.root);
    std::os::unix::fs::symlink(
        fx.root.join("in-repo/.aida").join(GLOBAL_SCHEDULE_FILE),
        fx.home.join(".aida").join(GLOBAL_SCHEDULE_FILE),
    )
    .unwrap();
    fx.assert_not_personal(&fx.root);
}

// c) The call comes from a linked worktree: a file in the main checkout and
// a file in the worktree are both refused.
#[test]
fn story_4615_linked_worktree_and_main_checkout_are_both_refused() {
    for file_in_main in [true, false] {
        let mut fx = fx();
        let _aida = fx.fake_aida();
        crate::test_git::commit_fixture(&fx.root);
        let wt = fx.linked_worktree();
        let home = if file_in_main {
            fx.root.clone()
        } else {
            wt.clone()
        };
        fx.personal_in(&home, &wt);
        chmod(&home.join(".aida"), 0o755);
        fx._env.set_key("AIDA_HOME", &home);
        fx.assert_not_personal(&wt);
    }
}

/// How the linked worktree of the next test points to the project.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Pointer {
    Absolute,
    /// `.git` and `commondir` relative, as newer git versions write them.
    Relative,
    /// The project's git folder lies beside the checkout.
    SeparateGitFolder,
    /// The worktree's `.git` holds nonsense.
    Broken,
    /// The file lies in another repository inside the worktree.
    Nested,
}

// The typed command sees only the main checkout: a file in a linked worktree
// still starts nothing, however the worktree points to the project.
#[test]
fn story_4615_command_refuses_a_file_in_a_linked_worktree() {
    use Pointer::*;
    for pointer in [Absolute, Relative, SeparateGitFolder, Broken, Nested] {
        let mut fx = fx();
        let _aida = fx.fake_aida();
        crate::test_git::commit_fixture(&fx.root);
        if pointer == SeparateGitFolder {
            let git = fx.root.with_file_name("project-git");
            std::fs::rename(fx.root.join(".git"), &git).unwrap();
            std::fs::write(fx.root.join(".git"), "gitdir: ../project-git\n").unwrap();
        }
        let wt = fx.linked_worktree();
        let text = match pointer {
            Relative => Some("gitdir: ../project/.git/worktrees/wt\n"),
            Broken => Some("nonsense\n"),
            _ => None,
        };
        if let Some(text) = text {
            std::fs::write(wt.join(".git"), text).unwrap();
        }
        let home = if pointer == Nested {
            wt.join("inner")
        } else {
            wt
        };
        fx.personal_in(&home, &fx.root);
        if pointer == Nested {
            std::fs::create_dir(home.join(".git")).unwrap();
        }
        chmod(&home, 0o755);
        chmod(&home.join(".aida"), 0o755);
        fx._env.set_key("AIDA_HOME", &home);
        fx.command(&["tick"]).unwrap();
        assert!(!fx.ran("aida-ext"), "{pointer:?}");
        assert_eq!(fx.calls(), vec!["doctor"], "{pointer:?}");
        let rows = fx.rows(&fx.root);
        assert_eq!(row(&rows, "ext").problem.as_deref(), Some(NOT_PERSONAL));
    }
}

// The project is a folder inside a repository, without a `.git` of its own:
// a file elsewhere in that repository, or in a linked worktree of it, is not
// the person's own either.
#[test]
fn story_4615_project_in_a_subfolder_refuses_the_rest_of_its_repository() {
    for in_worktree in [false, true] {
        let mut fx = fx();
        let _aida = fx.fake_aida();
        crate::test_git::commit_fixture(&fx.root);
        let wt = fx.linked_worktree();
        let home = if in_worktree { wt } else { fx.root.clone() }.join("other");
        fx.root = fx.root.join("sub");
        std::fs::create_dir_all(fx.root.join(".aida")).unwrap();
        fx.personal_in(&home, &fx.root);
        chmod(&home, 0o755);
        chmod(&home.join(".aida"), 0o755);
        fx._env.set_key("AIDA_HOME", &home);
        fx.command(&["tick"]).unwrap();
        assert!(!fx.ran("aida-ext"), "in_worktree: {in_worktree}");
        assert_eq!(fx.calls(), vec!["doctor"], "in_worktree: {in_worktree}");
        let rows = fx.rows(&fx.root);
        assert_eq!(row(&rows, "ext").problem.as_deref(), Some(NOT_PERSONAL));
    }
}

// What was checked is what is read: a link that is turned to a file of the
// project between the check and the reading brings in none of its jobs.
#[test]
fn story_4615_link_turned_after_the_check_brings_in_nothing() {
    let fx = fx();
    let _aida = fx.fake_aida();
    let link = fx.home.join(".aida").join(GLOBAL_SCHEDULE_FILE);
    let own = fx.home.join("own.toml");
    let own_program = fx.program(&fx.bin, "aida-ext");
    std::fs::write(&own, fx.job("ext", &own_program, &fx.root)).unwrap();
    chmod(&own, 0o644);
    let in_repo = fx.root.join("schedule.toml");
    let other = fx.program(&fx.bin, "aida-other");
    std::fs::write(&in_repo, fx.job("other", &other, &fx.root)).unwrap();
    chmod(&in_repo, 0o644);
    let turn_to = |target: &Path| {
        let (link, target) = (link.clone(), target.to_path_buf());
        move || {
            let _ = std::fs::remove_file(&link);
            std::os::unix::fs::symlink(&target, &link).unwrap();
        }
    };
    let load = || {
        turn_to(&own)();
        AFTER_FILE_CHECK.set(Some(Box::new(turn_to(&in_repo))));
    };
    load();
    let config = load_global_config(&fx.home, &fx.root).unwrap().unwrap();
    let jobs: Vec<_> = config
        .tasks
        .iter()
        .map(|t| (t.name.as_str(), t.enabled, t.problem.as_deref()))
        .collect();
    assert_eq!(jobs, [("ext", true, None)]);
    load();
    fx.command(&["tick"]).unwrap();
    assert!(!fx.ran("aida-other"));
}

// A home folder kept in a repository of its own is the person's own.
#[test]
fn story_4615_home_that_is_another_repository_runs() {
    let fx = fx();
    let _aida = fx.fake_aida();
    crate::test_git::commit_fixture(&fx.root);
    crate::test_git::commit_fixture(&fx.home);
    chmod(&fx.home, 0o755);
    fx.personal_in(&fx.home, &fx.root);
    fx.command(&["tick"]).unwrap();
    assert!(fx.ran("aida-ext"));
}

// d) A home beside the project whose name starts the same: allowed.
#[test]
fn story_4615_home_beside_the_project_with_the_same_beginning_runs() {
    let mut fx = fx();
    let _aida = fx.fake_aida();
    let home = fx.root.with_file_name("project-home");
    fx.personal_in(&home, &fx.root);
    chmod(&home, 0o755);
    chmod(&home.join(".aida"), 0o755);
    fx._env.set_key("AIDA_HOME", &home);
    let lines = tick(&fx.root, false, None).unwrap();
    assert!(fx.ran("aida-ext"), "{lines:?}");
}

// e) `args` / `project` on a job without `extension` are ignored, as on
// main: the built-in runs with its own arguments.
#[test]
fn story_4615_old_jobs_ignore_args_and_project() {
    let fx = fx();
    let _aida = fx.fake_aida();
    fx.personal(
        "[[schedule.jobs]]\nname = \"doc\"\ncommand = \"doctor\"\nargs = [\"x\"]\nevery = \"1d\"\nenabled = true\n\n\
         [[schedule.jobs]]\nname = \"gc\"\ncommand = \"queue gc\"\nproject = \"y\"\nevery = \"1d\"\nenabled = true\n",
    );
    let rows = fx.rows(&fx.root);
    for name in ["doc", "gc"] {
        assert_eq!(row(&rows, name).problem, None, "{name}");
    }
    let lines = tick(&fx.root, false, None).unwrap();
    assert_eq!(fx.calls(), vec!["doctor", "queue gc"], "{lines:?}");
}

// f) `aida schedule run <job>` of an extension takes the tick lock before it
// reads the state; a built-in job's run does not.
#[test]
fn story_4615_named_run_takes_the_tick_lock() {
    let fx = fx();
    let _aida = fx.fake_aida();
    fx.personal_in(&fx.home, &fx.root);
    let run = |job: &str| fx.command(&["run", job]);
    let lock = try_tick_lock(&fx.root).unwrap().unwrap();
    // Unreadable on purpose: the lock comes first, so it is never read.
    std::fs::write(state_path(&fx.root), "not json").unwrap();
    let err = run("ext").unwrap_err();
    assert_eq!(format!("{err:#}"), "another tick is already running");
    assert!(!fx.ran("aida-ext"));
    assert_eq!(
        std::fs::read_to_string(state_path(&fx.root)).unwrap(),
        "not json"
    );
    assert!(events::read_all(&fx.root).is_empty());
    assert!(schedule_ledger::load(&store_root(&fx.root), "ext").is_none());
    save_state(&fx.root, &ScheduleState::default()).unwrap();
    run("plain").unwrap();
    assert_eq!(fx.calls(), vec!["doctor"]);
    drop(lock);
    run("ext").unwrap();
    assert!(fx.ran("aida-ext"));
}

// g) A repository entry without a cadence is shown as not allowed.
#[test]
fn story_4615_repository_entry_without_cadence_is_not_allowed() {
    let fx = fx();
    let prog = fx.program(&fx.bin, "aida-nocad");
    fx.repo(&format!(
        "[[schedule.jobs]]\nname = \"nocad\"\nextension = \"{}\"\nproject = \"{}\"\n",
        prog.display(),
        fx.root.display()
    ));
    let rows = fx.rows(&fx.root);
    let r = row(&rows, "nocad");
    assert_eq!(r.status, "invalid");
    assert_eq!(r.problem.as_deref(), Some(NOT_ALLOWED));
}

// h) An extension named `landing-health-guard`: its first timeout writes
// the failure event and reaches the guard's route.
#[test]
fn story_4615_extension_named_like_the_guard_reports_its_first_timeout() {
    let fx = fx();
    let prog = fx.program(&fx.bin, "aida-guard");
    fx.personal(&fx.job("landing-health-guard", &prog, &fx.root));
    fx.repo(
        "[[schedule.jobs]]\nname = \"landing-health-guard-route\"\nseats = [\"advisor\"]\non = [\"CronJobFailed:landing-health-guard\"]\nprompt = \"look\"\nenabled = true\n",
    );
    tick(&fx.root, false, None).unwrap();
    let tasks = load_registry(&fx.root).unwrap().unwrap().tasks;
    let task = tasks
        .iter()
        .find(|t| t.name == "landing-health-guard")
        .unwrap();
    let mut state = load_state(&fx.root).unwrap();
    let timed_out = TaskOutcome {
        status: TIMEOUT_EXIT_STATUS,
        stdout: String::new(),
        stderr: "timed out: landing-health-guard did not complete within 120s (killed)".into(),
    };
    record_outcome_local(&fx.root, &mut state, task, Utc::now(), &timed_out, None);
    let failed = events::read_all(&fx.root).into_iter().any(|e| {
        matches!(&e.kind, EventKind::CronJobFailed { job, .. } if job == "landing-health-guard")
    });
    assert!(failed, "no CronJobFailed for the first timeout");
    state.last_tick_at = state.last_tick_at.map(|t| t - Duration::minutes(5));
    save_state(&fx.root, &state).unwrap();
    let lines = tick(&fx.root, false, None).unwrap();
    assert!(
        lines
            .iter()
            .any(|l| l.starts_with("schedule tick: landing-health-guard-route due")),
        "{lines:?}"
    );
}

// h) An extension named `shift tick` gets no phase trace.
#[test]
fn story_4615_extension_named_shift_tick_gets_no_phase_trace() {
    let fx = fx();
    let prog = fx.program(&fx.bin, "aida-shift");
    fx.personal(&fx.job("shift tick", &prog, &fx.root));
    let task = load_registry(&fx.root).unwrap().unwrap().tasks.remove(0);
    let env = aida_core::exec_context::Environment::capture();
    let ext = task.extension.as_ref().unwrap();
    let out = run_extension(&fx.root, &task, ext, &env, SCHEDULED_COMMAND_TIMEOUT);
    assert_eq!(out.status, 0, "{out:?}");
    let seen = std::fs::read_to_string(fx.out("aida-shift").with_extension("env")).unwrap();
    assert!(!seen.contains(crate::shift::PHASE_TRACE_ENV), "{seen}");
}

// ---- Round 5: every refusal has its test ---------------------------------

// A named run ignores `enabled`: a refused entry, of the repository or of a
// file that is not the person's own, starts nothing by its name either.
#[test]
fn story_4615_named_run_of_a_refused_entry_starts_nothing() {
    for (of_repository, why) in [(true, NOT_ALLOWED), (false, NOT_PERSONAL)] {
        let mut fx = fx();
        if of_repository {
            let prog = fx.program(&fx.bin, "aida-ext");
            fx.repo(&fx.job("ext", &prog, &fx.root));
        } else {
            fx.personal_in(&fx.root, &fx.root);
            let home = fx.root.clone();
            fx._env.set_key("AIDA_HOME", &home);
        }
        fx.command(&["run", "ext"]).unwrap();
        let never = |_: &Path, _: &ScheduledCommand| -> Result<TaskOutcome> { unreachable!() };
        let lines = run_now(&fx.root, Some("ext"), never).unwrap();
        assert_eq!(lines, [format!("schedule run: ext not started: {why}")]);
        // The start itself refuses too, whoever calls it.
        let task = load_registry(&fx.root).unwrap().unwrap().tasks.remove(0);
        let env = aida_core::exec_context::Environment::capture();
        let second = std::time::Duration::from_secs(1);
        let ext = task.extension.clone().unwrap();
        let out = run_extension(&fx.root, &task, &ext, &env, second);
        assert_eq!(out.stderr, "not started: invalid job");
        assert!(!fx.ran("aida-ext"), "{why}");
    }
}

// Nonsense in the project's own `.git`: nothing shows whose the file is, so
// it does not count as the person's own; its other jobs run.
#[test]
fn story_4615_unreadable_git_of_the_project_starts_nothing() {
    let fx = fx();
    let _aida = fx.fake_aida();
    fx.personal_in(&fx.home, &fx.root);
    std::fs::write(fx.root.join(".git"), "nonsense\n").unwrap();
    fx.assert_not_personal(&fx.root);
}

// The start asks for the project once more: a job of another project is
// left out of the list before, so only a direct call shows this check.
#[test]
fn story_4615_the_start_refuses_another_project() {
    let fx = fx();
    let ext = ExtensionJob {
        path: fx.program(&fx.bin, "aida-ext"),
        args: Vec::new(),
        project: Some(fx.home.clone()),
    };
    let refusal = check_extension(&ext, &fx.root).unwrap_err();
    assert_eq!(refusal.short, "other project");
}
