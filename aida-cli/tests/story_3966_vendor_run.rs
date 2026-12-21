//! `aida vendor run` through the real binary, with fake vendor programs.
// trace:STORY-3966 | ai:claude
#![cfg(target_os = "linux")]

use serde_json::{json, Value};
use std::io::Write;
use std::os::fd::AsRawFd;
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::time::{Duration, Instant};

#[path = "support/test_git.rs"]
mod test_git;

const CUSTOM: &str = "AIDA_REVIEW_RUNNER_CMD";
/// A bwrap that runs its command without a sandbox, with shell builtins only.
const BWRAP: &str = "for a; do shift; [ \"$a\" = -- ] && break; done\nexec \"$@\"";

struct Host {
    dir: tempfile::TempDir,
    start: PathBuf,
    vars: Vec<(&'static str, String)>,
}

impl Host {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        for name in ["bin", "home", "start"] {
            std::fs::create_dir(dir.path().join(name)).unwrap();
        }
        let start = dir.path().join("start");
        let vars = vec![];
        Host { dir, start, vars }
    }

    /// install(1), not an open write fd: a parallel fork would hold it (ETXTBSY).
    fn script(&self, path: &str, body: &str) -> String {
        let (src, path) = (self.dir.path().join("src"), self.dir.path().join(path));
        std::fs::write(&src, format!("#!/bin/sh\n{body}\n")).unwrap();
        let mut install = Command::new("install");
        let done = install.arg("-m755").args([&src, &path]).status();
        assert!(done.unwrap().success());
        path.display().to_string()
    }

    fn custom(body: &str) -> Self {
        let mut host = Host::new();
        let tool = host.script("bin/tool", body);
        host.vars.push((CUSTOM, tool));
        host
    }

    fn command(&self) -> Command {
        self.aida(&["run"])
    }

    fn aida(&self, args: &[&str]) -> Command {
        let root = self.dir.path();
        let mut command = Command::new(env!("CARGO_BIN_EXE_aida"));
        command
            .arg("vendor")
            .args(args)
            .env_clear()
            .env("PATH", format!("{}/bin:/usr/bin:/bin", root.display()))
            .env("HOME", root.join("home"))
            .env("AIDA_TELEMETRY", "0")
            .envs(self.vars.iter().map(|(k, v)| (k, v)))
            .current_dir(&self.start)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped());
        command
    }

    fn send(&self, request: &[u8]) -> (Value, i32) {
        let mut child = self.command().spawn().unwrap();
        // A request over the cap is answered before it is read whole.
        let _ = child.stdin.take().unwrap().write_all(request);
        let out = child.wait_with_output().unwrap();
        let text = String::from_utf8(out.stdout).unwrap();
        let answer = serde_json::from_str(&text).unwrap_or_else(|e| panic!("{e}: {text:?}"));
        (answer, out.status.code().unwrap())
    }

    fn ask(&self, more: Value) -> (Value, i32) {
        self.send(request(more).to_string().as_bytes())
    }

    /// Refused in `start` before any fake writes `ran`, and for no other reason:
    /// the same request runs in a folder without a repository. Gives the detail.
    fn refused_only_in(&mut self, start: &Path, more: Value) -> String {
        let ran = self.dir.path().join("ran");
        let plain = std::mem::replace(&mut self.start, start.to_owned());
        let (answer, code) = self.ask(more.clone());
        self.start = plain;
        let got = (&answer["outcome"], &answer["program"], code);
        assert_eq!(got, (&json!("refused"), &Value::Null, 10), "{answer}");
        assert!(!ran.exists(), "started in {}", start.display());
        let (control, code) = self.ask(more);
        assert_eq!(code, 0, "{control}");
        std::fs::remove_file(ran).unwrap();
        answer["detail"].as_str().unwrap().to_owned()
    }
}

fn git(args: &[&str], paths: &[&Path]) {
    let done = test_git::git_command().args(args).args(paths).status();
    assert!(done.unwrap().success(), "{args:?}");
}

/// A minimal valid request with `more` laid over it.
fn request(more: Value) -> Value {
    let mut base = json!({"schema": 1, "vendor": "claude", "pass": "finder",
        "prompt": "hi", "deadline_ms": 60000});
    let fields = more.as_object().unwrap().clone();
    base.as_object_mut().unwrap().extend(fields);
    base
}

/// Every answer field, compared whole: a missing, renamed or new one fails.
#[test]
fn story3966_every_outcome_has_its_whole_answer_and_exit_code() {
    let mut full = Host::new();
    full.vars.push(("ANTHROPIC_API_KEY", "key-1234".into()));
    let claude = full.script(
        "bin/claude",
        "echo \"$AIDA_REVIEW_PASS $(cat) ${ANTHROPIC_API_KEY} $AIDA_REVIEW_RESOLVED_MODEL \
         $AIDA_REVIEW_RESOLVED_EFFORT\"; echo \"$@\" | grep -o 'model m-1 --effort max'",
    );
    let every_field = json!({"schema": 1, "vendor": "claude", "pass": "finder", "prompt": "hi",
        "checkout": full.dir.path().join("home"), "deadline_ms": 900000, "stdout_max": 4194304,
        "stderr_max": 1048576, "model": "m-1", "effort": "max"});
    let check = |(mut got, code): (Value, i32), want: Value, want_code: i32| {
        assert!(got["elapsed_ms"].is_u64(), "{got}");
        got["elapsed_ms"] = json!(0);
        assert_eq!((got, code), (want, want_code));
    };
    check(
        full.send(every_field.to_string().as_bytes()),
        json!({"schema": 1, "outcome": "completed",
            "text": "finder hi [REDACTED] m-1 max\nmodel m-1 --effort max\n", "redacted": 1,
            "vendor": "claude", "program": claude, "detail": null, "stream": null,
            "sign_in": null, "elapsed_ms": 0}),
        0,
    );
    let failed = |body: &str, outcome: &str, detail: &str, stream: Value, sign_in: Value| {
        let host = Host::new();
        let program = host.script("bin/claude", body);
        let want = json!({"schema": 1, "outcome": outcome, "text": null, "redacted": 0,
            "vendor": "claude", "program": program, "detail": detail, "stream": stream,
            "sign_in": sign_in, "elapsed_ms": 0});
        (
            host.ask(json!({"deadline_ms": 5000, "stderr_max": 1000})),
            want,
        )
    };
    let (got, want) = failed(
        "cat >/dev/null; echo 'Not logged in'; exit 1",
        "signed_out",
        "Not logged in",
        json!("stdout"),
        json!("run `claude` and use /login"),
    );
    check(got, want, 11);
    let limit = "You hit your usage limit.";
    let body = format!("cat >/dev/null; echo '{limit}' >&2; exit 1");
    let (got, want) = failed(&body, "usage_limit", limit, json!("stderr"), Value::Null);
    check(got, want, 12);
    let late = "review runner exceeded its 5s deadline";
    let (mut got, want) = failed("sleep 30", "timed_out", late, Value::Null, Value::Null);
    assert!(got.0["elapsed_ms"].as_u64().unwrap() >= 5000);
    // What was left of the deadline at the start, not a fixed number.
    assert!(got.0["detail"].as_str().unwrap().contains("deadline"));
    got.0["detail"] = json!(late);
    check(got, want, 13);
    let (got, want) = failed(
        "cat >/dev/null; echo boom >&2; exit 3",
        "vendor_error",
        "boom",
        json!("stderr"),
        Value::Null,
    );
    check(got, want, 14);
    let mut missing = Host::new();
    missing.vars.push((CUSTOM, "/nonexistent/tool".into()));
    let (mut got, code) = missing.ask(json!({}));
    assert!(got["detail"].as_str().unwrap().contains("not found"));
    got["detail"] = json!("");
    check(
        (got, code),
        json!({"schema": 1, "outcome": "refused", "text": null, "redacted": 0,
            "vendor": "custom", "program": null, "detail": "", "stream": null,
            "sign_in": null, "elapsed_ms": 0}),
        10,
    );
}

#[test]
fn story3966_untyped_failures_after_the_start_are_vendor_errors() {
    for (body, more) in [
        (
            "head -c 5000 /dev/zero; sleep 30",
            json!({"stdout_max": 1000}),
        ),
        (
            "head -c 5000 /dev/zero >&2; sleep 30",
            json!({"stderr_max": 1000}),
        ),
        (
            "exec <&-; echo '{}'",
            json!({"prompt": "x".repeat(1 << 20)}),
        ),
        ("cat >/dev/null; setsid sleep 30 & sleep 0.5", json!({})),
        ("cat >/dev/null; printf '\\377'", json!({})),
    ] {
        let (answer, code) = Host::custom(body).ask(more);
        assert_eq!((&answer["outcome"], code), (&json!("vendor_error"), 14));
        assert!(answer["stream"].is_null() && answer["text"].is_null());
    }
    // No bubblewrap that starts: refused before the vendor runs.
    let host = Host::new();
    host.script("bin/codex", "echo ran");
    host.script("bin/bwrap", "exit 1");
    let (answer, code) = host.ask(json!({"vendor": "codex"}));
    assert_eq!((&answer["program"], code), (&Value::Null, 10), "{answer}");
}

#[test]
fn story3966_a_bad_request_is_refused_and_starts_nothing() {
    let host = Host::custom("touch \"$(dirname \"$0\")/ran\"");
    let refused = |raw: &[u8], why: &str| {
        let (answer, code) = host.send(raw);
        let got = (&answer["outcome"], code);
        assert_eq!(got, (&json!("refused"), 10), "{why}");
        let detail = answer["detail"].as_str().unwrap();
        assert!(detail.contains(why), "{why}: {detail}");
    };
    for (more, why) in [
        (json!({"network": true}), "unknown field `network`"),
        (json!({"schema": 2}), "schema"),
        (json!({"vendor": "opencode"}), "opencode"),
        (json!({"effort": "extreme"}), "effort"),
        (json!({"effort": " "}), "effort"),
        (json!({"model": "--yolo"}), "model"),
        (json!({"pass": "a\nb"}), "pass"),
        (json!({"checkout": "home"}), "absolute"),
        (
            json!({"deadline_ms": 900001}),
            "deadline_ms must be 1 to 900000",
        ),
        (json!({"deadline_ms": 0}), "deadline_ms"),
        (json!({"stdout_max": 4194305}), "stdout_max"),
        (json!({"stderr_max": 1048577}), "stderr_max"),
        (json!({"stderr_max": 0}), "stderr_max"),
    ] {
        refused(request(more).to_string().as_bytes(), why);
    }
    refused(b"", "one JSON object");
    let list = br#"[1,"claude","p","hi",null,1000,null,null,null,null]"#;
    refused(list, "one JSON object");
    refused(
        format!("{} {{}}", request(json!({}))).as_bytes(),
        "trailing",
    );
    let huge = request(json!({"prompt": "x".repeat(16 << 20)}));
    refused(huge.to_string().as_bytes(), "larger than 16777216");
    assert!(!host.dir.path().join("bin/ran").exists());
}

/// The start repository is always forbidden, whatever the request and the
/// environment say; `checkout` only adds a folder.
#[test]
fn story3966_the_start_repository_never_holds_the_vendor_program() {
    let mut host = Host::new();
    let at = |name: &str| host.dir.path().join(name);
    let (repo, git, other) = (at("repo"), at("gitfolder"), at("home"));
    let init = Command::new("git")
        .args(["init", "-q", "--separate-git-dir"])
        .args([&git, &repo])
        .status();
    assert!(init.unwrap().success());
    std::fs::create_dir(repo.join("sub")).unwrap();
    let outside = host.start.clone();
    host.vars = vec![
        ("GIT_DIR", other.display().to_string()),
        ("GIT_WORK_TREE", other.display().to_string()),
        ("PWD", other.display().to_string()),
    ];
    for place in ["repo/tool", "gitfolder/tool"] {
        let tool = host.script(place, "cat >/dev/null; echo ran");
        host.vars.push((CUSTOM, tool));
        host.start = repo.join("sub");
        let (answer, code) = host.ask(json!({"checkout": other}));
        assert_eq!((&answer["outcome"], code), (&json!("refused"), 10));
        assert!(answer["detail"].as_str().unwrap().contains("outside"));
        // The same program runs from elsewhere, until `checkout` forbids it.
        host.start = outside.clone();
        assert_eq!(host.ask(json!({"checkout": other})).1, 0, "{place}");
        let folder = Path::new(host.vars.pop().unwrap().1.as_str()).to_owned();
        host.vars.push((CUSTOM, folder.display().to_string()));
        let more = json!({"checkout": folder.parent().unwrap()});
        assert_eq!(host.ask(more).1, 10, "{place}");
        host.vars.pop();
    }
}

/// A broken `.git` hides no repository above it, and a linked worktree forbids
/// the git folder it shares.
#[test]
fn story3966_every_git_folder_around_the_start_is_forbidden() {
    let mut host = Host::new();
    let repo = host.dir.path().join("repo");
    let linked = host.dir.path().join("linked");
    git(&["init", "-q"], &[&repo]);
    let body = format!(
        "cat >/dev/null; : >{}/ran",
        host.dir.path().to_str().unwrap()
    );
    for name in ["empty", "garbage", "nowhere"] {
        std::fs::create_dir(repo.join(name)).unwrap();
    }
    std::fs::create_dir(repo.join("empty/.git")).unwrap();
    std::fs::write(repo.join("garbage/.git"), "\0 no git file").unwrap();
    std::fs::write(repo.join("nowhere/.git"), "gitdir: /nonexistent/git").unwrap();
    let tool = host.script("repo/tool", &body);
    host.vars = vec![(CUSTOM, tool)];
    for name in ["empty", "garbage", "nowhere"] {
        let detail = host.refused_only_in(&repo.join(name), json!({}));
        assert!(detail.contains("outside"), "{name}: {detail}");
    }
    let at = repo.to_str().unwrap();
    let who = ["-c", "user.name=t", "-c", "user.email=t@example.com"];
    let commit = ["commit", "-q", "--no-verify", "--allow-empty", "-m", "c"];
    git(&[&["-C", at][..], &who, &commit].concat(), &[]);
    git(&["-C", at, "worktree", "add", "-q"], &[&linked]);
    let tool = host.script("repo/.git/tool", &body);
    host.vars = vec![(CUSTOM, tool)];
    let detail = host.refused_only_in(&linked, json!({}));
    assert!(detail.contains("outside"), "{detail}");
}

/// Neither bwrap nor the vendor's sign-in files come from the start repository,
/// also when `checkout` names another folder.
#[test]
fn story3966_the_start_repository_never_holds_bwrap_or_the_sign_in_files() {
    let mut host = Host::new();
    let root = host.dir.path().canonicalize().unwrap();
    let repo = root.join("repo");
    git(&["init", "-q"], &[&repo]);
    let mark = format!(": >{}/ran", root.display());
    // Builtins only: PATH has no system folder, so no other bwrap either.
    let codex = format!("{mark}; while read -r _; do :; done; echo ok");
    host.script("bin/codex", &codex);
    host.script("repo/bwrap", &format!("{mark}\n{BWRAP}"));
    let path = format!("{0}/bin:{0}/repo", root.display());
    host.vars = vec![("PATH", path)];
    let more = json!({"vendor": "codex", "checkout": root.join("start")});
    let detail = host.refused_only_in(&repo, more);
    assert!(detail.contains("bwrap"), "{detail}");

    host.script("bin/bwrap", BWRAP);
    let auth = r#"{"tokens":{"access_token":"staged-sign-in-1"}}"#;
    std::fs::write(repo.join("auth.json"), auth).unwrap();
    let own = root.join("own");
    std::fs::create_dir(&own).unwrap();
    std::os::unix::fs::symlink(repo.join("auth.json"), own.join("auth.json")).unwrap();
    for source in [&repo, &own] {
        host.vars = vec![("CODEX_HOME", source.display().to_string())];
        let more = json!({"vendor": "codex", "checkout": root.join("start")});
        let detail = host.refused_only_in(&repo, more);
        let folder = format!("lies inside {};", repo.display());
        assert!(detail.contains(&folder), "{detail}");
    }
}

#[test]
fn story3966_no_secret_is_left_in_text_or_detail() {
    let secret = r#"pw"mid\end-tail"#;
    let escaped = r#"pw\"mid\\end-tail"#;
    let mut host = Host::custom(&format!(
        "cat >/dev/null\ncat <<'EOF'\n{{\"a\":\"x {escaped} y\",\"b\":\"plain-token\"}}\nEOF"
    ));
    let secrets = [("A_PASSWORD", secret), ("B_TOKEN", "plain-token")];
    host.vars
        .extend(secrets.map(|(key, value)| (key, value.to_owned())));
    let (answer, code) = host.ask(json!({}));
    assert_eq!((&answer["redacted"], code), (&json!(2), 0), "{answer}");
    let text: Value = serde_json::from_str(answer["text"].as_str().unwrap()).unwrap();
    assert_eq!(text, json!({"a": "x [REDACTED] y", "b": "[REDACTED]"}));
    // Both forms lie across the 600-character cut.
    for form in [secret, escaped] {
        host.script(
            "bin/tool",
            &format!(
                "cat >/dev/null\nprintf '%s' '{form}' >&2\nhead -c 592 /dev/zero | tr '\\0' z >&2\nexit 1"
            ),
        );
        let (answer, code) = host.ask(json!({}));
        let detail = answer["detail"].as_str().unwrap();
        assert_eq!((code, &answer["stream"]), (14, &json!("stderr")));
        assert!(!detail.contains("tail") && detail.ends_with("zzz"));
    }
    // A secret that is itself JSON, as a value inside the vendor's JSON.
    let key = r#"{"type":"service_account","private_key":"abc-1234"}"#;
    host.vars.push(("GCP_SA_KEY", key.into()));
    let said = format!(r#"{{"evidence":{key},"n":1}}"#);
    let body = format!("cat >/dev/null; echo '{said}' >&2; exit 1");
    host.script("bin/tool", &body);
    let (answer, code) = host.ask(json!({}));
    let clean = r#"{"evidence":"[REDACTED]","n":1}"#;
    assert_eq!((&answer["detail"], code), (&json!(clean), 14));
}

/// A sign-in value staged for codex is no environment variable, and is redacted.
#[test]
fn story3966_a_staged_sign_in_value_is_replaced_and_counted() {
    let host = Host::new();
    host.script(
        "bin/codex",
        "cat >/dev/null; echo 'it is staged-sign-in-1 ok'",
    );
    host.script("bin/bwrap", BWRAP);
    let home = host.dir.path().join("home/.codex");
    std::fs::create_dir(&home).unwrap();
    let auth = r#"{"tokens":{"access_token":"staged-sign-in-1"}}"#;
    std::fs::write(home.join("auth.json"), auth).unwrap();
    let (answer, code) = host.ask(json!({"vendor": "codex"}));
    assert_eq!((code, &answer["redacted"]), (0, &json!(1)), "{answer}");
    assert_eq!(answer["text"], "it is [REDACTED] ok\n");
}

/// The command under test; never left behind by a failed test.
struct Running(Child);

impl Drop for Running {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

impl Running {
    /// Started with the default action for TERM and INT, and `hup` for HUP.
    fn start(mut command: Command, hup: libc::sighandler_t) -> Self {
        // SAFETY: signal(2) is async-signal-safe and changes only the child.
        unsafe {
            command.pre_exec(move || {
                libc::signal(libc::SIGTERM, libc::SIG_DFL);
                libc::signal(libc::SIGINT, libc::SIG_DFL);
                libc::signal(libc::SIGHUP, hup);
                Ok(())
            });
        }
        Running(command.spawn().unwrap())
    }

    fn ask(host: &Host, hup: libc::sighandler_t) -> Self {
        Running::ask_for(host, hup, json!({}))
    }

    fn ask_for(host: &Host, hup: libc::sighandler_t, more: Value) -> Self {
        let mut running = Running::start(host.command(), hup);
        let request = request(more).to_string();
        let mut stdin = running.0.stdin.take().unwrap();
        stdin.write_all(request.as_bytes()).unwrap();
        running
    }

    fn signal(&self, signal: i32) {
        // SAFETY: kill(2) on our own, still unreaped, child.
        assert_eq!(unsafe { libc::kill(self.0.id() as i32, signal) }, 0);
    }

    fn end(&mut self) -> ExitStatus {
        until("the command did not end", || self.0.try_wait().unwrap())
    }

    /// Everything on stdout, once the command has ended.
    fn said(&mut self) -> String {
        std::io::read_to_string(self.0.stdout.take().unwrap()).unwrap()
    }
}

fn until<T>(what: &str, mut found: impl FnMut() -> Option<T>) -> T {
    let end = Instant::now() + Duration::from_secs(20);
    loop {
        if let Some(found) = found() {
            return found;
        }
        assert!(Instant::now() < end, "{what}");
        std::thread::sleep(Duration::from_millis(10));
    }
}

fn unread(pipe: &impl AsRawFd) -> i32 {
    let mut bytes = 0;
    // SAFETY: FIONREAD writes one int.
    let done = unsafe { libc::ioctl(pipe.as_raw_fd(), libc::FIONREAD, &mut bytes) };
    assert_eq!(done, 0);
    bytes
}

/// Session and start time of a live process; a zombie has ended.
#[cfg(target_os = "linux")]
fn process(pid: u32) -> Option<(String, String)> {
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let fields: Vec<_> = stat.rsplit_once(") ")?.1.split(' ').collect();
    (!"ZX".contains(fields[0])).then(|| (fields[3].to_owned(), fields[19].to_owned()))
}

/// Two children, the second in a session of its own and without our pipes, then itself.
const FAMILY: &str = "cd \"$(dirname \"$0\")\"\nsleep 60 &\na=$!\n\
    setsid sleep 60 </dev/null >/dev/null 2>&1 &\necho $a $! $$ >pids\nexec sleep 60";

/// Pid and start time of each process of a running [`FAMILY`].
fn family(host: &Host) -> Vec<(u32, String)> {
    until("the vendor did not start", || {
        let text = std::fs::read_to_string(host.dir.path().join("bin/pids")).ok()?;
        let pids: Vec<u32> = text.split_whitespace().flat_map(str::parse).collect();
        let found: Vec<_> = pids.iter().filter_map(|pid| process(*pid)).collect();
        let own = found.len() == 3 && found[1].0 == pids[1].to_string();
        own.then(|| {
            pids.into_iter()
                .zip(found.into_iter().map(|p| p.1))
                .collect()
        })
    })
}

fn all_ended(processes: &[(u32, String)]) {
    for (pid, began) in processes {
        until(&format!("process {pid} of the vendor lives on"), || {
            (process(*pid).map(|p| p.1).as_ref() != Some(began)).then_some(())
        });
    }
}

#[test]
fn story3966_a_signal_ends_the_vendor_and_then_the_command() {
    for signal in [libc::SIGTERM, libc::SIGINT, libc::SIGHUP] {
        let host = Host::custom(FAMILY);
        let mut command = Running::ask(&host, libc::SIG_DFL);
        let vendor = family(&host);
        command.signal(signal);
        assert_eq!(command.end().signal(), Some(signal));
        assert_eq!(command.said(), "");
        all_ended(&vendor);
    }
}

#[test]
fn story3966_a_reader_that_is_gone_ends_the_vendor_and_the_command() {
    let host = Host::custom(FAMILY);
    let mut command = Running::ask(&host, libc::SIG_DFL);
    let vendor = family(&host);
    drop(command.0.stdout.take());
    assert_eq!(command.end().code(), Some(15));
    all_ended(&vendor);
}

#[test]
fn story3966_a_signal_while_the_request_is_read_ends_the_command() {
    let host = Host::custom("echo ok");
    let mut command = Running::start(host.command(), libc::SIG_DFL);
    let mut stdin = command.0.stdin.take().unwrap();
    stdin.write_all(b"{").unwrap();
    until("not read", || (unread(&stdin) == 0).then_some(()));
    command.signal(libc::SIGTERM);
    assert_eq!(command.end().signal(), Some(libc::SIGTERM));
    drop(stdin);
}

#[test]
fn story3966_an_ignored_hup_stays_ignored() {
    let host = Host::custom(
        "cd \"$(dirname \"$0\")\"\n: >up\nwhile [ ! -e go ]; do sleep 0.05; done\necho ok",
    );
    let mut command = Running::ask(&host, libc::SIG_IGN);
    let at = |name: &str| host.dir.path().join("bin").join(name);
    until("no vendor", || at("up").exists().then_some(()));
    command.signal(libc::SIGHUP);
    std::fs::write(at("go"), "").unwrap();
    assert_eq!(command.end().code(), Some(0));
    let answer: Value = serde_json::from_str(&command.said()).unwrap();
    assert_eq!(answer["text"], "ok\n");
}

#[test]
fn story3966_a_command_killed_hard_takes_an_unconfined_vendor_with_it() {
    let host = Host::new();
    // The helpers of a real vendor end by themselves; this one has none.
    host.script("bin/claude", "echo $$ >\"$0.pid\"\nexec sleep 60");
    let mut command = Running::ask(&host, libc::SIG_DFL);
    let vendor = until("the vendor did not start", || {
        let text = std::fs::read_to_string(host.dir.path().join("bin/claude.pid"));
        let pid = text.ok()?.trim().parse().ok()?;
        Some(vec![(pid, process(pid)?.1)])
    });
    command.signal(libc::SIGKILL);
    assert_eq!(command.end().signal(), Some(libc::SIGKILL));
    all_ended(&vendor);
}

#[test]
fn story3966_a_file_as_stdout_gets_the_answer() {
    let host = Host::custom("cat >/dev/null; echo ok");
    let path = host.dir.path().join("answer");
    let mut command = host.command();
    command.stdout(std::fs::File::create(&path).unwrap());
    let mut command = Running(command.spawn().unwrap());
    let request = request(json!({})).to_string();
    let mut stdin = command.0.stdin.take().unwrap();
    stdin.write_all(request.as_bytes()).unwrap();
    drop(stdin);
    assert_eq!(command.end().code(), Some(0));
    let answer: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    assert_eq!(answer["text"], "ok\n");
}

/// A codex that does `status` for `login status`, and for `exec` leaves the
/// file `bin/codex.exec` and does `exec`. The sandbox is passed through.
fn codex(status: &str, exec: &str) -> Host {
    let host = Host::new();
    host.script("bin/bwrap", BWRAP);
    let body = format!(
        "if [ \"$1 $2\" = 'login status' ]; then\n: >\"$0.asked\"\n{status}\nexit 0\nfi\n\
         : >\"$0.exec\"; cat >/dev/null; {exec}"
    );
    host.script("bin/codex", &body);
    host
}

/// Whether `login status` and `exec` were started.
fn started(host: &Host) -> (bool, bool) {
    let at = |name: &str| host.dir.path().join("bin").join(name).exists();
    (at("codex.asked"), at("codex.exec"))
}

#[test]
fn story3966_a_signed_out_codex_is_named_before_its_run() {
    let host = codex("echo 'Not logged in' >&2; exit 1", "sleep 600");
    let (answer, code) = host.ask(json!({"vendor": "codex", "stderr_max": 5}));
    assert_eq!((&answer["outcome"], code), (&json!("signed_out"), 11));
    assert_eq!(answer["detail"], "Not logged in");
    assert_eq!(answer["sign_in"], "run `codex login`");
    assert_eq!(answer["stream"], "stderr");
    let program = host.dir.path().join("bin/codex").canonicalize().unwrap();
    assert_eq!(answer["program"], json!(program));
    assert!(answer["elapsed_ms"].as_u64().unwrap() < 15_000, "{answer}");
    assert_eq!(started(&host), (true, false));
}

#[test]
fn story3966_an_unclear_or_needless_sign_in_check_lets_codex_run() {
    let old = codex(
        "echo \"unrecognized subcommand 'login'\" >&2; exit 2",
        "echo ok",
    );
    let mut command = old.command();
    let mut child = command.stderr(Stdio::piped()).spawn().unwrap();
    let request = request(json!({"vendor": "codex"})).to_string();
    let mut stdin = child.stdin.take().unwrap();
    stdin.write_all(request.as_bytes()).unwrap();
    drop(stdin);
    let out = child.wait_with_output().unwrap();
    let answer: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(
        (&answer["text"], out.status.code()),
        (&json!("ok\n"), Some(0))
    );
    assert_eq!(String::from_utf8_lossy(&out.stderr), "");
    assert_eq!(started(&old), (true, true));

    let mut key = codex("echo 'Not logged in' >&2; exit 1", "echo ok");
    key.vars.push(("OPENAI_API_KEY", "sk-test".into()));
    let (answer, code) = key.ask(json!({"vendor": "codex"}));
    assert_eq!((&answer["text"], code), (&json!("ok\n"), 0), "{answer}");
    assert_eq!(started(&key), (false, true));
}

#[test]
fn story3966_the_deadline_also_ends_the_sign_in_check() {
    let host = codex("sleep 60", "echo ok");
    let (answer, code) = host.ask(json!({"vendor": "codex", "deadline_ms": 3000}));
    assert_eq!((&answer["outcome"], code), (&json!("timed_out"), 13));
    assert_eq!(
        (&answer["program"], started(&host)),
        (&Value::Null, (true, false))
    );
}

#[test]
fn story3966_a_signal_during_the_sign_in_check_ends_codex_and_the_command() {
    let host = codex(FAMILY, "echo ok");
    let more = json!({"vendor": "codex"});
    let mut command = Running::ask_for(&host, libc::SIG_DFL, more);
    let (vendor, sent) = (family(&host), Instant::now());
    command.signal(libc::SIGTERM);
    assert_eq!(command.end().signal(), Some(libc::SIGTERM));
    assert!(sent.elapsed() < Duration::from_secs(10), "not cancelled");
    assert_eq!(command.said(), "");
    all_ended(&vendor);
    assert_eq!(started(&host), (true, false));
}

/// The value the check staged stays a secret after codex has renewed it.
#[test]
fn story3966_the_secrets_of_the_sign_in_check_are_redacted() {
    let auth = |value: &str| format!(r#"{{"tokens":{{"access_token":"{value}"}}}}"#);
    let renew = format!(
        "echo '{}' >\"$HOME/.codex/auth.json\"",
        auth("staged-new-2")
    );
    for (status, code, field, want) in [
        (
            "echo 'Not logged in: staged-old-1' >&2; exit 1",
            11,
            "detail",
            "Not logged in: [REDACTED]",
        ),
        (renew.as_str(), 0, "text", "[REDACTED] [REDACTED]\n"),
    ] {
        let host = codex(status, "echo staged-old-1 staged-new-2");
        let home = host.dir.path().join("home/.codex");
        std::fs::create_dir(&home).unwrap();
        std::fs::write(home.join("auth.json"), auth("staged-old-1")).unwrap();
        let (answer, got) = host.ask(json!({"vendor": "codex"}));
        assert_eq!((&answer[field], got), (&json!(want), code), "{answer}");
    }
}

/// The answer is larger than the pipe and nobody reads it.
#[test]
fn story3966_a_signal_while_the_answer_is_written_ends_the_command() {
    let host = Host::custom("cat >/dev/null; head -c 300000 /dev/zero | tr '\\0' x");
    let mut command = Running::ask(&host, libc::SIG_DFL);
    let stdout = command.0.stdout.take().unwrap();
    until("no answer", || (unread(&stdout) > 0).then_some(()));
    command.signal(libc::SIGTERM);
    assert_eq!(command.end().signal(), Some(libc::SIGTERM));
    drop(stdout);
}

/// `aida vendor check ARGS`, its answer without the time, and its exit code;
/// `ready` is true exactly when the exit code is 0.
fn check(host: &Host, args: &[&str]) -> (Value, i32) {
    let out = host.aida(&[&["check"], args].concat()).output().unwrap();
    let mut answer: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert!(answer["elapsed_ms"].as_u64().unwrap() < 30_000, "{answer}");
    answer["elapsed_ms"] = json!(0);
    let code = out.status.code().unwrap();
    assert_eq!(answer["ready"], json!(code == 0), "{answer}");
    (answer, code)
}

/// A whole check answer: the states of program, sandbox and sign-in, the
/// program's path and the sign-in's detail; the other details are null.
fn checked(ready: bool, vendor: Value, steps: [&str; 3], path: Value, said: Value) -> Value {
    json!({"schema": 1, "ready": ready, "vendor": vendor,
        "program": {"state": steps[0], "path": path, "detail": null},
        "sandbox": {"state": steps[1], "detail": null},
        "sign_in": {"state": steps[2], "detail": said, "how": null}, "elapsed_ms": 0})
}

#[test]
fn story3966_list_names_every_vendor_and_the_limits_and_reads_nothing() {
    let want: Value = serde_json::from_str(include_str!("story_3966_vendor_list.json")).unwrap();
    let host = Host::new();
    let empty = || {
        host.aida(&["list"])
            .env_clear()
            .current_dir(host.dir.path())
            .output()
    };
    for out in [host.aida(&["list"]).output(), empty()] {
        let out = out.unwrap();
        assert_eq!(out.status.code(), Some(0));
        assert_eq!(serde_json::from_slice::<Value>(&out.stdout).unwrap(), want);
    }
}

// trace:BUG-2967 | ai:codex
#[test]
fn bug2967_discovery_schema_and_exit_codes() {
    use std::ffi::OsStr;
    use std::os::unix::{ffi::OsStrExt, fs::symlink};

    let host = Host::custom("exit 99");
    let legacy: Value = serde_json::from_str(include_str!("story_3966_vendor_list.json")).unwrap();
    let vendors: Vec<_> = legacy["vendors"]
        .as_array()
        .unwrap()
        .iter()
        .map(|vendor| {
            json!({
                "vendor": vendor["vendor"],
                "name": vendor["name"],
                "limits": {"deadline_ms": 900000, "stdout_max": 4194304, "stderr_max": 1048576},
                "has_sign_in_check": vendor["sign_in_checked"],
            })
        })
        .collect();
    let probe = |args: &[&str], code| {
        let out = host.aida(args).output().unwrap();
        assert_eq!(out.status.code(), Some(code), "{out:?}");
        serde_json::from_slice::<Value>(&out.stdout).unwrap()
    };
    assert_eq!(
        probe(&["list", "--format", "json"], 0),
        json!({"schema": 1, "vendors": vendors})
    );
    let vendor = legacy["vendors"][0]["vendor"].as_str().unwrap();
    let mut want = json!({
        "schema": 1, "vendor": "custom", "can_run": true, "reason": null,
        "program": {"state": "ok", "path": null, "detail": null},
        "sandbox": {"state": "not_needed", "detail": null},
        "sign_in": {"state": "not_checked", "detail": "the custom command has no sign-in check", "how": null},
    });
    assert_eq!(probe(&["check", vendor, "--format", "json"], 0), want);
    assert_eq!(probe(&["check", "--format", "json", "--", vendor], 0), want);
    let reason = "the custom command is not an absolute, safe program outside the repository";
    std::fs::remove_file(host.dir.path().join("bin/tool")).unwrap();
    want["can_run"] = json!(false);
    want["program"] = json!({"state": "failed", "path": null, "detail": reason});
    want["sandbox"]["state"] = json!("not_checked");
    want["sign_in"]["detail"] = Value::Null;
    want["reason"] = json!(reason);
    assert_eq!(probe(&["check", vendor, "--format", "json"], 10), want);

    let host = Host::new();
    let program = host.script(&format!("bin/{vendor}"), "exit 99");
    let target = host.dir.path().join(OsStr::from_bytes(b"runner-\xff"));
    std::fs::rename(&program, &target).unwrap();
    symlink(&target, &program).unwrap();
    let out = host
        .aida(&["check", vendor, "--format", "json"])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(0), "{out:?}");
    let answer = serde_json::from_slice::<Value>(&out.stdout).unwrap();
    assert_eq!(answer["can_run"], true);
    assert_eq!(
        answer["program"],
        json!({"state": "ok", "path": target.canonicalize().unwrap().to_string_lossy(), "detail": null, "program_lossy": true})
    );
}

// trace:BUG-2967 | ai:codex
#[test]
fn bug2967_human_and_toon_keep_legacy_bytes() {
    let host = Host::custom("exit 99");
    for args in [&["list"][..], &["check", "unknown-discovery-fixture"]] {
        let run = |args: &[&str]| {
            let out = host.aida(args).output().unwrap();
            let stdout = String::from_utf8(out.stdout).unwrap();
            // The legacy check prints a live duration as its final field.
            let stdout = match stdout.rsplit_once(",\"elapsed_ms\":") {
                Some((prefix, suffix)) => {
                    suffix.strip_suffix("}\n").unwrap().parse::<u64>().unwrap();
                    prefix.to_owned()
                }
                None => stdout,
            };
            (out.status.code(), stdout)
        };
        let legacy = run(args);
        assert_eq!(run(&[args, &["--format", "human"]].concat()), legacy);
        assert_eq!(run(&[args, &["--format", "toon"]].concat()), legacy);
    }
}

#[test]
fn story3966_check_runs_the_checks_of_run_and_starts_no_run() {
    let host = codex("echo 'Logged in using ChatGPT'", "echo ok");
    let program = json!(host.dir.path().join("bin/codex").canonicalize().unwrap());
    let want = checked(
        true,
        json!("codex"),
        ["ok", "ok", "signed_in"],
        program,
        Value::Null,
    );
    assert_eq!(check(&host, &["codex"]), (want, 0));
    assert_eq!(started(&host), (true, false));

    let host = codex("echo 'Not logged in' >&2; exit 1", "sleep 600");
    let (mut answer, code) = check(&host, &["codex"]);
    assert_eq!(
        (code, &answer["sign_in"]["how"]),
        (11, &json!("run `codex login`"))
    );
    answer["sign_in"]["how"] = Value::Null;
    let program = json!(host.dir.path().join("bin/codex").canonicalize().unwrap());
    let said = json!("Not logged in");
    let want = checked(
        false,
        json!("codex"),
        ["ok", "ok", "signed_out"],
        program,
        said,
    );
    assert_eq!((answer, started(&host)), (want, (true, false)));

    // An answer that says nothing about the sign-in does not stand against a run.
    let old = codex("echo 'no such command' >&2; exit 2", "echo ok");
    let (answer, code) = check(&old, &["codex"]);
    assert_eq!((&answer["sign_in"]["state"], code), (&json!("unclear"), 0));
    assert_eq!(started(&old), (true, false));

    let mut key = codex("exit 1", "echo ok");
    key.vars.push(("OPENAI_API_KEY", "sk-test".into()));
    let (answer, code) = check(&key, &["codex"]);
    let why = "the Codex CLI runs on an API key without a sign-in, so it is not asked";
    let got = (&answer["sign_in"]["state"], &answer["sign_in"]["detail"]);
    assert_eq!(
        (got, code, started(&key)),
        ((&json!("not_checked"), &json!(why)), 0, (false, false))
    );

    let host = Host::new();
    let claude = host.script("bin/claude", ": >\"$0.ran\"");
    let why = "Claude Code has no sign-in check; a sign-in failure shows when it runs";
    let steps = ["ok", "not_needed", "not_checked"];
    let want = checked(true, json!("claude"), steps, json!(claude), json!(why));
    assert_eq!(check(&host, &["claude"]), (want, 0));
    assert!(!host.dir.path().join("bin/claude.ran").exists());
}

/// The start repository is forbidden also when `--checkout` names another
/// folder; a bad argument is refused in the same shape.
#[test]
fn story3966_check_refuses_what_run_refuses_and_starts_nothing() {
    let mut host = Host::new();
    let root = host.dir.path().canonicalize().unwrap();
    git(&["init", "-q"], &[&root.join("repo")]);
    host.script("repo/claude", ": >\"$0.ran\"");
    host.vars = vec![("PATH", format!("{}/repo:/usr/bin:/bin", root.display()))];
    host.start = root.join("repo");
    let home = root.join("home");
    let failed = ["failed", "not_checked", "not_checked"];
    for (args, vendor, said) in [
        (
            ["claude", "--checkout", home.to_str().unwrap()],
            json!("claude"),
            "outside",
        ),
        (["nope", "--checkout", "/"], Value::Null, "nope"),
        (["codex", "--checkout", "rel"], Value::Null, "absolute"),
    ] {
        let (mut answer, code) = check(&host, &args);
        let detail = answer["program"]["detail"].take();
        let named = detail.as_str().is_some_and(|d| d.contains(said));
        assert!(named, "{answer} {detail}");
        let want = checked(false, vendor, failed, Value::Null, Value::Null);
        assert_eq!((answer, code), (want, 10));
    }
    assert!(!root.join("repo/claude.ran").exists());
}

#[test]
fn story3966_a_signal_during_check_ends_the_sign_in_check_and_the_command() {
    let host = codex(FAMILY, "echo ok");
    let mut command = Running::start(host.aida(&["check", "codex"]), libc::SIG_DFL);
    let (vendor, sent) = (family(&host), Instant::now());
    command.signal(libc::SIGTERM);
    assert_eq!(command.end().signal(), Some(libc::SIGTERM));
    assert!(sent.elapsed() < Duration::from_secs(10), "not cancelled");
    assert_eq!(command.said(), "");
    all_ended(&vendor);
}

/// No value of the sign-in and no word of a custom command appears.
#[test]
fn story3966_check_shows_no_secret_and_no_custom_command() {
    let host = codex("echo 'Not logged in: staged-old-1' >&2; exit 1", "echo ok");
    std::fs::create_dir(host.dir.path().join("home/.codex")).unwrap();
    let auth = r#"{"tokens":{"access_token":"staged-old-1"}}"#;
    std::fs::write(host.dir.path().join("home/.codex/auth.json"), auth).unwrap();
    let (answer, code) = check(&host, &["codex"]);
    assert_eq!(
        (&answer["sign_in"]["detail"], code),
        (&json!("Not logged in: [REDACTED]"), 11)
    );

    let mut host = Host::new();
    for (tool, code) in [
        (host.script("bin/marker-word", "echo ok"), 0),
        ("/no/marker-word".into(), 10),
    ] {
        host.vars = vec![(CUSTOM, tool)];
        let (answer, got) = check(&host, &["claude"]);
        assert!(!answer.to_string().contains("marker"), "{answer}");
        let states = [
            &answer["vendor"],
            &answer["program"]["state"],
            &answer["sandbox"]["state"],
        ];
        let want = if code == 0 {
            ["custom", "ok", "not_needed"]
        } else {
            ["custom", "failed", "not_checked"]
        };
        assert_eq!((got, states.map(|s| s.as_str().unwrap())), (code, want));
        assert_eq!(answer["program"]["path"], Value::Null);
    }
}
