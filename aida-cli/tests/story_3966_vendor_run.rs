//! `aida vendor run` through the real binary, with fake vendor programs.
// trace:STORY-3966 | ai:claude
#![cfg(target_os = "linux")]

use serde_json::{json, Value};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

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

    fn send(&self, request: &[u8]) -> (Value, i32) {
        let root = self.dir.path();
        let mut child = Command::new(env!("CARGO_BIN_EXE_aida"))
            .args(["vendor", "run"])
            .env_clear()
            .env("PATH", format!("{}/bin:/usr/bin:/bin", root.display()))
            .env("HOME", root.join("home"))
            .env("AIDA_TELEMETRY", "0")
            .envs(self.vars.iter().map(|(k, v)| (k, v)))
            .current_dir(&self.start)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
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
