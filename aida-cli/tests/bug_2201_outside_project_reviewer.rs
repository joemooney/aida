// Binary-driving e2e suite; Linux-only like its siblings (BUG-688).
#![cfg(target_os = "linux")]
//! BUG-2201: a contained headless reviewer launched for a project other than
//! aida records its verdict.
//!
//! In aida-relay the reviewer's `aida review record` never ran: the contained
//! launch drops user-level allows (`--setting-sources project`), the project's
//! own `.claude/settings.json` had no `permissions`, and the child had no
//! agent identity, so the record refused and its `AIDA_AGENT_TYPE=… aida …`
//! retry was denied. The fixture here is a fresh temp project with a
//! hooks-only `.claude/settings.json`. The fake `claude` stands in for
//! `dontAsk`: it runs `aida review record` only when the launch's `--settings`
//! allow `Bash(aida *)`, and otherwise reports the call as a permission denial
//! the way Claude Code's stream-json `result` event does.
// trace:BUG-2201 | ai:claude

#[path = "support/test_git.rs"]
mod test_git;

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

mod support;

const FAKE_CLAUDE: &str = r#"#!/bin/sh
env -0 > "$BUG2201_ENV_DUMP"
for a in "$@"; do printf '%s\n' "$a"; done > "$BUG2201_ARGV_DUMP"
if [ -n "$BUG2201_FORCE_DENY" ] || ! grep -qF '"Bash(aida *)"' "$BUG2201_ARGV_DUMP"; then
  printf '%s\n' '{"type":"result","subtype":"success","is_error":false,"permission_denials":[{"tool_name":"Bash","tool_use_id":"t1","tool_input":{"command":"aida review record --pr 7 --verdict approved"}},{"tool_name":"Read","tool_use_id":"t2","tool_input":{"file_path":"/primary/.aida-store/objects/x.yaml"}}]}'
  exit 0
fi
# trace:BUG-2517 | ai:codex
# Fetching used the local origin; recording now needs a pinned forge identity.
git remote set-url origin https://github.com/test/repo.git
aida review record "$BUG2201_SPEC" --pr 7 --sha "$BUG2201_SHA" --verdict request-changes --summary "fixture review" --finding "fixture finding" >&2
rc=$?
printf '{"type":"result","subtype":"success","is_error":false,"permission_denials":[],"result":"record rc=%s"}\n' "$rc"
exit 0
"#;

struct Fixture {
    _tmp: tempfile::TempDir,
    base: PathBuf,
    repo: PathBuf,
    home: PathBuf,
    bin: PathBuf,
    spec: String,
    advisor: String,
    sha: String,
}

fn git(repo: &Path, args: &[&str]) -> String {
    let out = test_git::git_command()
        .current_dir(repo)
        .args(args)
        .output()
        .expect("run git");
    assert!(out.status.success(), "git {args:?} failed: {out:?}");
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

fn aida(fx: &Fixture) -> Command {
    aida_command(fx, Command::new(env!("CARGO_BIN_EXE_aida")))
}

fn aida_command(fx: &Fixture, mut cmd: Command) -> Command {
    cmd.current_dir(&fx.repo);
    cmd.env("HOME", &fx.home);
    cmd.env("AIDA_HOME", &fx.home);
    cmd.env("AIDA_TELEMETRY", "0");
    let path = std::env::join_paths(
        std::iter::once(fx.bin.clone())
            .chain(std::env::split_paths(&std::env::var_os("PATH").unwrap())),
    )
    .unwrap();
    cmd.env("PATH", path);
    for key in [
        "AIDA_SESSION_ROLE",
        "AIDA_SESSION_GRANT",
        "AIDA_SESSION_PURPOSE",
        "AIDA_PERMISSION_MODE",
        "AIDA_AGENT_OUTPUT",
        "AIDA_HEADLESS_VENDOR",
        "AIDA_AGENT_MODEL",
        "AIDA_AGENT_CMD",
        "AIDA_REVIEW_VERDICT_FILE",
        "AIDA_AGENT_NAME",
        "AIDA_AGENT_TYPE",
        "AIDA_SESSION_ID",
        "AIDA_CONTAINED",
        "AIDA_AUTO_COMPLETE_PHASE",
        "AIDA_DRIVE_ROOT",
        "AIDA_PROJECT_ROOT",
    ] {
        cmd.env_remove(key);
    }
    cmd.env("BUG2201_ENV_DUMP", fx.base.join("child-env"))
        .env("BUG2201_ARGV_DUMP", fx.base.join("child-argv"))
        .env("BUG2201_SPEC", &fx.spec)
        .env("BUG2201_SHA", &fx.sha);
    cmd
}

fn as_advisor(fx: &Fixture) -> Command {
    let mut cmd = aida(fx);
    cmd.env("AIDA_SESSION_ROLE", "advisor")
        .env("AIDA_SESSION_GRANT", &fx.advisor);
    cmd
}

fn text(out: &Output) -> String {
    format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    )
}

fn spec_id(stdout: &str, prefix: &str) -> String {
    stdout
        .split(|c: char| c.is_whitespace() || c == ',')
        .find(|t| {
            t.split_once('-').is_some_and(|(p, n)| {
                p == prefix && !n.is_empty() && n.chars().all(|c| c.is_ascii_digit())
            })
        })
        .unwrap_or_else(|| panic!("no {prefix} id in {stdout}"))
        .to_string()
}

/// A project outside the aida repo with a hooks-only `.claude/settings.json`,
/// a spec, a queued `Review PR-7` story, and a local `origin` carrying
/// `refs/pull/7/head`. When `reviewer_config` is set, the PR head also
/// commits the reviewer allow entries and the contained egress allowlist the
/// BUG-014 launch preflight requires; without it the launch is refused.
fn fixture_with(reviewer_config: bool) -> Fixture {
    use std::os::unix::fs::PermissionsExt;
    let tmp = tempfile::tempdir().unwrap();
    let base = tmp.path().canonicalize().unwrap();
    let repo = base.join("relay");
    let home = base.join("home");
    let bin = base.join("bin");
    for dir in [&repo, &home, &bin] {
        std::fs::create_dir_all(dir).unwrap();
    }
    let claude = bin.join("claude");
    std::fs::write(&claude, FAKE_CLAUDE).unwrap();
    std::fs::set_permissions(&claude, std::fs::Permissions::from_mode(0o755)).unwrap();
    let gh = bin.join("gh");
    std::fs::write(&gh, "#!/bin/sh\nexit 1\n").unwrap();
    std::fs::set_permissions(&gh, std::fs::Permissions::from_mode(0o755)).unwrap();

    git(&repo, &["init", "-q", "-b", "main"]);
    // trace:BUG-2017 | ai:codex — explicit positive global-ID fixture.
    test_git::enroll_synthetic_home(&repo);
    git(&repo, &["config", "user.email", "t@t.t"]);
    git(&repo, &["config", "user.name", "t"]);
    std::fs::create_dir_all(repo.join(".claude")).unwrap();
    std::fs::write(
        repo.join(".claude/settings.json"),
        "{\"hooks\":{\"PreToolUse\":[]}}\n",
    )
    .unwrap();
    git(&repo, &["add", ".claude/settings.json"]);
    git(&repo, &["commit", "-q", "-m", "init"]);
    let sha = git(&repo, &["rev-parse", "HEAD"]);
    let mut fx = Fixture {
        _tmp: tmp,
        base,
        repo,
        home,
        bin,
        spec: String::new(),
        advisor: String::new(),
        sha,
    };
    let init = aida(&fx)
        .args([
            "init",
            // The fixture relies on committed scaffolding. trace:TASK-3952 | ai:claude
            "--commit",
            "--no-skills",
            "--no-hooks",
            "--no-agent-config",
            "--no-roles",
        ])
        .output()
        .unwrap();
    assert!(init.status.success(), "{init:?}");
    std::fs::write(
        fx.repo.join(".aida/config.toml"),
        "[agents]\nenabled = [\"claude\"]\n",
    )
    .unwrap();
    // trace:BUG-b6b1278890774ef993d2ebc327862470-014 | ai:claude
    // `aida init` already commits the contained egress allowlist; the PR
    // head also needs the reviewer allow entries.
    if reviewer_config {
        std::fs::write(
            fx.repo.join(".claude/settings.json"),
            "{\"hooks\":{\"PreToolUse\":[]},\"permissions\":{\"allow\":[\"Bash(aida)\",\"Bash(aida *)\"]}}\n",
        )
        .unwrap();
        git(&fx.repo, &["add", ".claude/settings.json"]);
        git(&fx.repo, &["commit", "-q", "-m", "reviewer config"]);
        fx.sha = git(&fx.repo, &["rev-parse", "HEAD"]);
    }
    fx.advisor = support::ensure_seat(&fx.home, &fx.repo, "advisor", &["implementer", "reviewer"])
        .expect("initialized");
    let add = as_advisor(&fx)
        .args([
            "add",
            "--type",
            "task",
            "--status",
            "approved",
            "--title",
            "relay version probe",
        ])
        .output()
        .unwrap();
    assert!(add.status.success(), "{add:?}");
    fx.spec = spec_id(&String::from_utf8_lossy(&add.stdout), "TASK");

    let origin = fx.base.join("origin.git");
    git(
        &fx.base,
        &["init", "-q", "--bare", origin.to_str().unwrap()],
    );
    git(
        &fx.repo,
        &["remote", "add", "origin", origin.to_str().unwrap()],
    );
    git(
        &fx.repo,
        &["push", "-q", "origin", "main", "HEAD:refs/pull/7/head"],
    );
    // BUG-b6b1278890774ef993d2ebc327862470-013: `aida init` adds a scaffold
    // commit, and `review record --sha` now refuses anything but the head
    // under review — so the reviewer's sha is the HEAD just pushed as PR-7.
    fx.sha = git(&fx.repo, &["rev-parse", "HEAD"]);
    support::pinned_review_head(&fx.bin, 7, &fx.sha);
    let review = as_advisor(&fx)
        .args([
            "add",
            "--type",
            "story",
            "--status",
            "approved",
            "--title",
            &format!("Review PR-7: relay version probe ({})", fx.spec),
        ])
        .output()
        .unwrap();
    assert!(review.status.success(), "{review:?}");
    let story = spec_id(&String::from_utf8_lossy(&review.stdout), "STORY");
    let queued = as_advisor(&fx)
        .args(["queue", "add", &story, "--for", "reviewer"])
        .output()
        .unwrap();
    assert!(queued.status.success(), "{queued:?}");
    let settle = aida(&fx).args(["queue", "list", "--all"]).output().unwrap();
    assert!(settle.status.success(), "{settle:?}");
    fx
}

fn fixture() -> Fixture {
    fixture_with(true)
}

// trace:BUG-3078 | ai:codex
fn bug_3078_fixture() -> Fixture {
    use std::os::unix::fs::PermissionsExt;
    let fx = fixture();
    support::contained_lane_host(&fx.home, &fx.bin);
    // Keep fetches local while letting the pinned forge read use the gh fixture.
    let git = fx.bin.join("git");
    std::fs::write(
        &git,
        r#"#!/bin/sh
case "$*" in
  *"remote get-url origin") echo https://github.com/test/repo.git ;;
  *) exec /usr/bin/git "$@" ;;
esac
"#,
    )
    .unwrap();
    std::fs::set_permissions(git, std::fs::Permissions::from_mode(0o755)).unwrap();
    let metadata = serde_json::json!({
        "number": 7, "title": format!("Review ({})", fx.spec), "body": "",
        "headRefName": "fixture-head", "baseRefName": "main",
        "headRefOid": fx.sha, "baseRefOid": fx.sha, "labels": [],
        "url": "https://github.com/test/repo/pull/7", "state": "OPEN", "isDraft": false,
        "files": [{"path": "src.rs"}]
    });
    std::fs::write(fx.bin.join("gh"), format!(
        "#!/bin/sh\ncase \"$*\" in\n--version) echo 'gh version 2.0.0' ;;\n*--jq*) echo '{}' ;;\n*\"repo view\"*) echo '{{\"nameWithOwner\":\"test/repo\"}}' ;;\n*\"pr view\"*) echo '{}' ;;\n*) exit 1 ;;\nesac\n",
        fx.sha, metadata
    )).unwrap();
    fx
}

fn bug_3078_start(fx: &Fixture) -> Command {
    bug_3078_start_with(fx, "claude")
}

fn bug_3078_start_with(fx: &Fixture, vendor: &str) -> Command {
    let mut cmd = as_advisor(fx);
    cmd.env_remove("AIDA_REVIEW_WATCH_HEAD").args([
        "queue",
        "work",
        "PR-7",
        "--role",
        "reviewer",
        "--no-human",
        "--fresh",
        "--no-pull",
        "--vendor",
        vendor,
    ]);
    cmd
}

fn bug_3078_marker(fx: &Fixture) -> PathBuf {
    fx.repo.join(".aida/review-in-progress/PR-7")
}

// trace:BUG-3078 | ai:codex
fn bug_3078_r3_locked_claim(fx: &Fixture) -> (std::fs::File, Vec<u8>) {
    let out = aida(fx)
        .args(["review", "claim", "--pr", "7", "--sha", &fx.sha])
        .output()
        .unwrap();
    assert!(out.status.success(), "{}", text(&out));
    let path = bug_3078_marker(fx);
    let lock = std::fs::File::open(path.parent().unwrap()).unwrap();
    fs2::FileExt::lock_exclusive(&lock).unwrap();
    (lock, std::fs::read(path).unwrap())
}

#[test]
fn bug_3078_r3_busy_release_retains_claim() {
    let fx = bug_3078_fixture();
    let (lock, original) = bug_3078_r3_locked_claim(&fx);
    let release = || {
        aida(&fx)
            .args(["review", "claim", "--pr", "7", "--release"])
            .output()
            .unwrap()
    };
    let start = std::time::Instant::now();
    let out = release();
    assert!(start.elapsed() >= std::time::Duration::from_secs(2));
    let log = text(&out);
    assert!(out.status.code().is_some_and(|code| code != 0), "{log}");
    assert!(
        log.contains("review claim on PR-7 is still there") && log.contains("try again"),
        "{log}"
    );
    assert!(!log.contains("nothing to release"), "{log}");
    assert_eq!(std::fs::read(bug_3078_marker(&fx)).unwrap(), original);
    drop(lock);
    let out = release();
    assert!(
        out.status.success() && text(&out).contains("released the review claim on PR-7"),
        "{}",
        text(&out)
    );
    assert!(!bug_3078_marker(&fx).exists());
    for missing_folder in [false, true] {
        if missing_folder {
            std::fs::remove_dir(bug_3078_marker(&fx).parent().unwrap()).unwrap();
        }
        let out = release();
        assert_eq!(out.status.code(), Some(0), "{}", text(&out));
        assert_eq!(
            String::from_utf8_lossy(&out.stdout).trim(),
            "no review claim on PR-7 — nothing to release"
        );
    }
}

#[test]
fn bug_3078_r3_fifo_release_refuses_promptly() {
    let fx = bug_3078_fixture();
    let marker = bug_3078_marker(&fx);
    let folder = marker.parent().unwrap();
    assert!(Command::new("mkfifo")
        .arg(folder)
        .status()
        .unwrap()
        .success());
    let mut timeout = Command::new("timeout");
    timeout.args(["--kill-after=1s", "3s", env!("CARGO_BIN_EXE_aida")]);
    let start = std::time::Instant::now();
    let out = aida_command(&fx, timeout)
        .args(["review", "claim", "--pr", "7", "--release"])
        .output()
        .unwrap();
    let log = text(&out);
    assert!(start.elapsed() < std::time::Duration::from_secs(2), "{log}");
    assert!(out.status.code().is_some_and(|code| code != 0), "{log}");
    assert!(
        log.contains("Not a directory") && log.contains("try again"),
        "{log}"
    );
}

#[test]
fn bug_3078_r3_verdict_warns_on_busy_claim() {
    let fx = bug_3078_fixture();
    let (_lock, original) = bug_3078_r3_locked_claim(&fx);
    let out = aida(&fx)
        .env("AIDA_AGENT_TYPE", "claude")
        .env("AIDA_SESSION_ROLE", "reviewer")
        .env(
            "AIDA_SESSION_GRANT",
            support::grant_seat(&fx.home, &fx.repo, "reviewer", &[]),
        )
        .args([
            "review",
            "record",
            &fx.spec,
            "--pr",
            "7",
            "--sha",
            &fx.sha,
            "--verdict",
            "request-changes",
            "--summary",
            "fixture review",
            "--finding",
            "fixture finding",
        ])
        .output()
        .unwrap();
    let log = text(&out);
    assert_eq!(out.status.code(), Some(0), "{log}");
    let warning = String::from_utf8_lossy(&out.stderr);
    assert!(
        warning.contains("review claim on PR-7 is still there") && warning.contains("try again"),
        "{log}"
    );
    let ledger = std::fs::read_to_string(fx.repo.join(".aida/gate-ledger/PR-7.jsonl"))
        .unwrap_or_else(|e| panic!("{e}: {log}"));
    let verdict = ledger
        .lines()
        .map(|line| serde_json::from_str::<serde_json::Value>(line).unwrap())
        .filter(|event| event["kind"] == "verdict")
        .last()
        .unwrap();
    assert_eq!(verdict["record"]["reviewed_sha"], fx.sha);
    assert!(
        verdict["record"].to_string().contains("fixture finding"),
        "{verdict}"
    );
    assert_eq!(std::fs::read(bug_3078_marker(&fx)).unwrap(), original);
}

fn bug_3078_reviewer(fx: &Fixture, action: &str) {
    let action = action
        .replace("{aida}", env!("CARGO_BIN_EXE_aida"))
        .replace("{base}", fx.base.to_str().unwrap())
        .replace("{spec}", &fx.spec)
        .replace("{sha}", &fx.sha);
    let script = format!(
        r#"#!/bin/sh
set -eu
if [ "${{1-}}" = --version ]; then echo "2.0.0"; exit 0; fi
export PATH='{bin}':"$PATH"
# Use the fixture's shared mailbox. A private mailbox would require a
# machine-wide writer scan, including processes outside the test sandbox.
if [ ! -e .aida/mailbox ]; then ln -s '{main}/.aida/mailbox' .aida/mailbox; fi
printf '%s' "${{AIDA_SESSION_ID-}}" > '{base}/session'
if [ -f '{base}/check-lease' ]; then
  set -- '{main}'/.aida/sessions/????????????.toml
  [ "$#" = 1 ] && [ -f "$1" ]
  basename "$1" .toml > '{base}/lease'
fi
'{aida}' review claim --pr 7 --sha '{sha}' >&2
marker='{marker}'
{action}
if [ -f "$marker" ]; then cp "$marker" '{base}/claimed'; fi
printf '%s\n' '{{"type":"result","subtype":"success","is_error":false,"permission_denials":[],"result":"no verdict"}}'
"#,
        base = fx.base.display(),
        bin = fx.bin.display(),
        main = fx.repo.display(),
        aida = env!("CARGO_BIN_EXE_aida"),
        sha = fx.sha,
        marker = bug_3078_marker(fx).display(),
    );
    std::fs::write(fx.bin.join("claude"), script).unwrap();
}

fn bug_3078_restart(caller: Option<&str>) {
    let fx = bug_3078_fixture();
    bug_3078_reviewer(&fx, "");
    let mut launches = String::new();
    for _ in 0..2 {
        let mut cmd = bug_3078_start(&fx);
        if let Some(id) = caller {
            cmd.env("AIDA_SESSION_ID", id);
        }
        let out = cmd.output().unwrap();
        launches.push_str(&text(&out));
        let session = std::fs::read_to_string(fx.base.join("session"))
            .unwrap_or_else(|_| panic!("{launches}"));
        assert!(
            !session.is_empty() && Some(session.as_str()) != caller,
            "session={session:?}"
        );
        let claim = std::fs::read_to_string(fx.base.join("claimed"))
            .unwrap_or_else(|_| panic!("{}", text(&out)));
        assert!(claim.ends_with(&format!("session={session}\n")), "{claim}");
        assert!(claim.contains(&format!("head_sha={}\n", fx.sha)), "{claim}");
        assert!(!bug_3078_marker(&fx).exists(), "{}", text(&out));
        assert!(!fx.repo.join(".aida/review-verdicts/PR-7.json").exists());
        std::fs::remove_file(fx.base.join("session")).unwrap();
        std::fs::remove_file(fx.base.join("claimed")).unwrap();
    }
}

// A native codex whose fake runs the claude fixture script with the tool
// environment of its -c overrides. trace:BUG-3078 | ai:codex
fn bug_3078_native_codex(fx: &Fixture) {
    use std::os::unix::fs::PermissionsExt;
    let config = ".aida/config.toml";
    let existing = std::fs::read_to_string(fx.repo.join(config)).unwrap();
    let native = existing.replace("enabled = [\"claude\"]", "enabled = [\"codex\"]");
    std::fs::write(
        fx.repo.join(config),
        format!("{native}\n[contained.vendors]\ncodex = \"native\"\n"),
    )
    .unwrap();
    let home = fx.home.join(".codex");
    std::fs::create_dir_all(&home).unwrap();
    std::fs::write(home.join("config.toml"), "sandbox_mode='workspace-write'\napproval_policy='never'\n[sandbox_workspace_write]\nnetwork_access=true\nwritable_roots=[]\n").unwrap();
    git(&fx.repo, &["add", "-f", config]);
    git(&fx.repo, &["commit", "-qm", "trusted native policy"]);
    git(&fx.repo, &["push", "-q", "origin", "main"]);
    git(
        &fx.repo,
        &[
            "symbolic-ref",
            "refs/remotes/origin/HEAD",
            "refs/remotes/origin/main",
        ],
    );
    // The fake runs the real seat probe with the tool environment Codex
    // receives from its -c overrides, then runs the same claim as Claude.
    let codex = fx.bin.join("codex");
    std::fs::write(
        &codex,
        format!(
            r#"#!/usr/bin/python3
import os, sys, tomllib
args = sys.argv[1:]
if '--version' in args:
    print('codex-cli 1.0.0')
    sys.exit(0)
env = os.environ.copy()
env.pop('AIDA_SESSION_ID', None)
for i, arg in enumerate(args):
    if arg == '-c':
        env.update(tomllib.loads(args[i+1]).get('shell_environment_policy', {{}}).get('set', {{}}))
if 'sandbox' in args:
    command = args[args.index('--')+1:]
    os.execve(command[0], command, env)
os.execve('{script}', ['reviewer'], env)
"#,
            script = fx.bin.join("claude").display()
        ),
    )
    .unwrap();
    std::fs::set_permissions(codex, std::fs::Permissions::from_mode(0o755)).unwrap();
}

// trace:BUG-3078 | ai:codex
fn bug_3078_s1b_launch(vendor: &str, action: &str) -> (Fixture, String, String) {
    let fx = bug_3078_fixture();
    std::fs::write(fx.base.join("check-lease"), "").unwrap();
    bug_3078_reviewer(&fx, action);
    if !action.is_empty() {
        let author = serde_json::json!({
            "scope": fx.spec, "branch": "fixture-head", "lease_id": "123456789abc",
            "tokens": ["session:original-author"], "recorded_at": "2026-01-01T00:00:00Z"
        });
        std::fs::write(
            fx.repo.join(".aida/review-authorship.jsonl"),
            format!("{author}\n"),
        )
        .unwrap();
    }
    if vendor == "codex" {
        bug_3078_native_codex(&fx);
    }
    let out = bug_3078_start_with(&fx, vendor)
        .env("CODEX_HOME", fx.home.join(".codex"))
        .env("AIDA_SESSION_ID", "parent-session")
        .output()
        .unwrap();
    let log = text(&out);
    let read = |name: &str| {
        std::fs::read_to_string(fx.base.join(name))
            .unwrap_or_else(|_| panic!("missing {name}: {log}"))
    };
    let lease = read("lease").trim().to_owned();
    assert_ne!(lease, "parent-session");
    if action.is_empty() {
        let claim = read("claimed");
        assert_eq!(
            read("session"),
            lease,
            "claim={claim}, retained={}",
            bug_3078_marker(&fx).exists()
        );
        assert!(claim.ends_with(&format!("session={lease}\n")), "{claim}");
        assert!(!bug_3078_marker(&fx).exists(), "{log}");
    }
    (fx, lease, log)
}

// The real last lines of a refused codex run, word for word.
const BUG_3078_ERROR: &str = r#"{"type":"error","message":"This content was flagged for possible cybersecurity risk. If this seems wrong, try rephrasing your request. If you’re doing authorized security work that requires more cyber permissive safeguards, apply for Daybreak access via https://platform.openai.com/settings/organization/status-and-access before retrying."}"#;
const BUG_3078_FAILED: &str = r#"{"type":"turn.failed","error":{"message":"This content was flagged for possible cybersecurity risk. If this seems wrong, try rephrasing your request. If you’re doing authorized security work that requires more cyber permissive safeguards, apply for Daybreak access via https://platform.openai.com/settings/organization/status-and-access before retrying."}}"#;

/// The watch's state for PR-7: `attempts` as given.
fn bug_3078_s2a_state(fx: &Fixture, attempts: serde_json::Value) {
    use std::os::unix::fs::PermissionsExt;
    let state = fx.repo.join(".aida/review-watch/state.json");
    std::fs::create_dir_all(state.parent().unwrap()).unwrap();
    let data = serde_json::json!({
        "version": 1, "repository": "github:github.com/test/repo", "max_concurrent": 2,
        "entries": if attempts.is_null() { serde_json::json!({}) }
            else { serde_json::json!({"PR-7": {"notices": {}, "attempts": attempts}}) }
    });
    std::fs::write(&state, data.to_string()).unwrap();
    std::fs::set_permissions(state, std::fs::Permissions::from_mode(0o600)).unwrap();
}

/// A review the watch started (its queue work at the reserved head) with a
/// fake codex that claims the review, ends with the refusal and exits 1.
// trace:BUG-3078 | ai:claude
fn bug_3078_s2a_refused(claim: &str) -> (Fixture, String) {
    let fx = bug_3078_fixture();
    // A watch reads the change's author.
    let gh = fx.bin.join("gh");
    let script = std::fs::read_to_string(&gh).unwrap();
    let authored = r#""author":{"login":"writer"},"files":["#;
    std::fs::write(&gh, script.replace(r#""files":["#, authored)).unwrap();
    bug_3078_reviewer(
        &fx,
        &format!("{claim}\nprintf '%s\\n' '{BUG_3078_ERROR}' '{BUG_3078_FAILED}'\nexit 1"),
    );
    bug_3078_native_codex(&fx);
    bug_3078_s2a_state(
        &fx,
        serde_json::json!([{
            "head": fx.sha, "phase": "running", "spawning": true, "vendor": "codex",
            "identity": {"pid": std::process::id(), "start": "dispatcher", "boot": "fixture"},
            "token": "00000000-0000-4000-8000-000000000007"
        }]),
    );
    let out = bug_3078_start_with(&fx, "codex")
        .env("AIDA_REVIEW_WATCH_HEAD", &fx.sha)
        .env("CODEX_HOME", fx.home.join(".codex"))
        .output()
        .unwrap();
    let log = text(&out);
    let held = fx
        .repo
        .join(format!(".aida/review-watch/refused-PR-7-{}.json", fx.sha));
    assert!(held.is_file(), "the refusal is remembered: {log}");
    (fx, log)
}

// After the first refusal the watch starts no review of that head by itself,
// with any vendor: the refused review's claim ends, the head is held, and the
// next passes start nothing.
#[test]
fn bug_3078_s2a_refused_watch_review_holds_its_head() {
    let (fx, log) = bug_3078_s2a_refused("");
    assert!(
        !bug_3078_marker(&fx).exists(),
        "the claim is released: {log}"
    );
    let status = as_advisor(&fx)
        .args(["review", "watch", "status", "--format", "json"])
        .output()
        .unwrap();
    let json: serde_json::Value =
        serde_json::from_slice(&status.stdout).unwrap_or_else(|_| panic!("{}", text(&status)));
    let rows = json["filter_refusals"].as_array().unwrap();
    assert_eq!(rows.len(), 1, "{json}");
    assert_eq!(rows[0]["head"], fx.sha.as_str(), "{json}");
    assert_eq!(rows[0]["vendor"], "codex", "{json}");
    // No attempt is left, as after a close and reopen; two passes follow.
    bug_3078_s2a_state(&fx, serde_json::Value::Null);
    let gh = fx.bin.join("gh");
    let script = std::fs::read_to_string(&gh).unwrap();
    let row = serde_json::json!([{"number": 7, "headRefOid": fx.sha, "headRefName": "fixture-head",
        "baseRefName": "main", "isDraft": false, "state": "OPEN", "author": {"login": "writer"},
        "title": format!("Review ({})", fx.spec)}]);
    std::fs::write(
        &gh,
        script.replace(
            "case \"$*\" in",
            &format!("case \"$*\" in\n*\"pr list\"*) echo '{row}' ;;"),
        ),
    )
    .unwrap();
    for pass in 0..2 {
        let out = as_advisor(&fx)
            .args(["review", "watch", "--once"])
            .output()
            .unwrap();
        let log = text(&out);
        assert!(
            log.contains("held: the content filter of codex refused its review"),
            "pass {pass}: {log}"
        );
        let state = std::fs::read_to_string(fx.repo.join(".aida/review-watch/state.json")).unwrap();
        let state: serde_json::Value = serde_json::from_str(&state).unwrap();
        let attempts = state["entries"]["PR-7"]["attempts"].as_array();
        assert!(
            attempts.is_none_or(Vec::is_empty),
            "pass {pass} started a review: {state}"
        );
    }
}

// After the first refusal the watch starts no review of that head by itself,
// with any vendor; a claim of somebody else stays.
#[test]
fn bug_3078_s2a_refused_watch_review_keeps_another_claim() {
    let (fx, log) = bug_3078_s2a_refused(
        "AIDA_SESSION_ID=other '{aida}' review claim --pr 7 --sha '{sha}' >&2",
    );
    let marker = std::fs::read_to_string(bug_3078_marker(&fx))
        .unwrap_or_else(|_| panic!("the other claim stays: {log}"));
    assert!(marker.contains("session=other"), "{marker}");
}

#[test]
fn bug_3078_s1b_codex_claim_ends_with_lease() {
    bug_3078_s1b_launch("codex", "");
}

#[test]
fn bug_3078_s1b_claude_claim_ends_with_lease() {
    bug_3078_s1b_launch("claude", "");
}

#[test]
fn bug_3078_s1b_independent_approval_records_review_lease() {
    for vendor in ["claude", "codex"] {
        let (fx, lease, log) = bug_3078_s1b_launch(
            vendor,
            r#"
git remote set-url origin https://github.com/test/repo.git
'{aida}' review record '{spec}' --pr 7 --sha '{sha}' --verdict approved --summary "independent review" >&2
"#,
        );
        // The gate ledger keeps the recorded verdict of either vendor (a
        // Codex child's verdict files are collected by its launcher).
        let ledger = std::fs::read_to_string(fx.repo.join(".aida/gate-ledger/PR-7.jsonl"))
            .unwrap_or_else(|_| panic!("{log}"));
        fn attested(v: &serde_json::Value) -> Option<&serde_json::Value> {
            match v {
                serde_json::Value::Object(map) if map.contains_key("recorder_attestation") => {
                    Some(v)
                }
                serde_json::Value::Object(map) => map.values().find_map(attested),
                serde_json::Value::Array(items) => items.iter().find_map(attested),
                _ => None,
            }
        }
        let values: Vec<serde_json::Value> = ledger
            .lines()
            .filter_map(|line| serde_json::from_str(line).ok())
            .collect();
        let verdict = values
            .iter()
            .rev()
            .find_map(attested)
            .unwrap_or_else(|| panic!("{ledger}\n{log}"));
        let body = verdict.to_string();
        assert!(body.to_ascii_lowercase().contains("approved"), "{body}");
        let identity = verdict["recorder_attestation"]["identity"]
            .as_array()
            .unwrap();
        assert_eq!(
            identity
                .iter()
                .filter_map(|v| v.as_str()?.strip_prefix("session:"))
                .collect::<Vec<_>>(),
            [lease.as_str()],
            "{body}"
        );
    }
}

#[test]
fn bug_3078_s1b_codex_author_cannot_approve_own_head() {
    let (fx, _, log) = bug_3078_s1b_launch(
        "codex",
        r#"
git remote set-url origin https://github.com/test/repo.git
if AIDA_SESSION_ID=original-author '{aida}' review record '{spec}' --pr 7 --sha '{sha}' --verdict approved --summary "self review" >&2; then exit 1; fi
"#,
    );
    assert!(log.contains("cannot approve its own work"), "{log}");
    assert!(!fx.repo.join(".aida/review-verdicts/PR-7.json").exists());
    assert!(!bug_3078_marker(&fx).exists(), "{log}");
}

#[test]
fn bug_3078_s1b_inherited_head_is_manual() {
    let fx = bug_3078_fixture();
    let claim = as_advisor(&fx)
        .args(["review", "claim", "--pr", "7", "--sha", &fx.sha])
        .output()
        .unwrap();
    assert!(claim.status.success(), "{}", text(&claim));
    let out = bug_3078_start(&fx)
        .env("AIDA_REVIEW_WATCH_HEAD", &fx.sha)
        .output()
        .unwrap();
    let log = text(&out);
    assert_eq!(out.status.code(), Some(44), "{log}");
    for expected in [
        "started reviewing",
        "expires in 30m",
        "aida review claim --pr 7 --release",
    ] {
        assert!(log.contains(expected), "{log}");
    }
}

#[test]
fn bug_3078_reviewer_claim_ends_and_restart_succeeds() {
    bug_3078_restart(None);
}

#[test]
fn bug_3078_reviewer_has_own_session() {
    bug_3078_restart(Some("caller"));
}

fn bug_3078_keeps_replacement(action: &str) {
    let fx = bug_3078_fixture();
    bug_3078_reviewer(&fx, action);
    let out = bug_3078_start(&fx).output().unwrap();
    let before =
        std::fs::read(fx.base.join("claimed")).unwrap_or_else(|_| panic!("{}", text(&out)));
    assert_eq!(std::fs::read(bug_3078_marker(&fx)).unwrap(), before);
}

#[test]
fn bug_3078_another_session_stays() {
    bug_3078_keeps_replacement(
        "AIDA_SESSION_ID=other '{aida}' review claim --pr 7 --sha '{sha}' >&2",
    );
}

#[test]
fn bug_3078_empty_session_stays() {
    bug_3078_keeps_replacement(
        "unset AIDA_SESSION_ID; '{aida}' review claim --pr 7 --sha '{sha}' >&2",
    );
}

#[test]
fn bug_3078_another_head_stays() {
    bug_3078_keeps_replacement(
        "'{aida}' review claim --pr 7 --sha 1111111111111111111111111111111111111111 >&2",
    );
}

#[test]
fn bug_3078_process_marker_stays() {
    bug_3078_keeps_replacement("sed -i 's/^pid=0$/pid=42/' \"$marker\"");
}

#[test]
fn bug_3078_recorded_verdict_survives_cleanup() {
    let fx = bug_3078_fixture();
    bug_3078_reviewer(
        &fx,
        r#"
git remote set-url origin https://github.com/test/repo.git
'{aida}' review record '{spec}' --pr 7 --sha '{sha}' --verdict request-changes --summary "fixture review" --finding "fixture finding" >&2
"#,
    );
    let out = bug_3078_start(&fx).output().unwrap();
    let path = fx.repo.join(".aida/review-verdicts/PR-7.json");
    let verdict = std::fs::read_to_string(path).unwrap_or_else(|_| panic!("{}", text(&out)));
    assert!(verdict.contains("fixture finding"), "{verdict}");
    assert!(!bug_3078_marker(&fx).exists());
}

#[test]
fn bug_3078_hand_refuses_claim_and_process() {
    let fx = bug_3078_fixture();
    let claim = as_advisor(&fx)
        .args(["review", "claim", "--pr", "7", "--sha", &fx.sha])
        .env("AIDA_AGENT_NAME", "test-holder")
        .output()
        .unwrap();
    assert!(claim.status.success(), "{}", text(&claim));
    let path = bug_3078_marker(&fx);
    let body = std::fs::read_to_string(&path).unwrap();
    let holder = body.lines().find_map(|s| s.strip_prefix("by=")).unwrap();
    for (marker, end) in [
        (body.clone(), "expires in 30m"),
        (
            body.replace("pid=0\n", &format!("pid={}\n", std::process::id()))
                .replace(
                    body.lines().find(|s| s.starts_with("pid_start=")).unwrap(),
                    &format!(
                        "pid_start={}",
                        aida_core::liveness::process_start_identity(std::process::id()).unwrap()
                    ),
                ),
            "a new start waits until that process ends",
        ),
    ] {
        std::fs::write(&path, &marker).unwrap();
        let out = bug_3078_start(&fx).output().unwrap();
        let log = text(&out);
        assert_eq!(out.status.code(), Some(44), "{log}");
        for expected in [
            holder,
            "started reviewing",
            "0m ago",
            end,
            "aida review claim --pr 7 --release",
        ] {
            assert!(log.contains(expected), "{expected}: {log}");
        }
        assert_eq!(std::fs::read_to_string(&path).unwrap(), marker);
    }
}

// trace:BUG-3078 | ai:codex
#[test]
fn bug_3078_r2_empty_watch_head_exits_44() {
    let fx = bug_3078_fixture();
    let claim = as_advisor(&fx)
        .args(["review", "claim", "--pr", "7", "--sha", &fx.sha])
        .output()
        .unwrap();
    assert!(claim.status.success(), "{}", text(&claim));
    let out = bug_3078_start(&fx)
        .env("AIDA_REVIEW_WATCH_HEAD", "")
        .output()
        .unwrap();
    let log = text(&out);
    assert_eq!(out.status.code(), Some(44), "{log}");
    assert!(log.contains("started reviewing"), "{log}");
}

#[test]
fn bug_3078_r2_unknown_head_unicode_claim_exits_44() {
    let fx = bug_3078_fixture();
    let gh = fx.bin.join("gh");
    let script = std::fs::read_to_string(&gh).unwrap();
    std::fs::write(
        &gh,
        script.replace(
            "case \"$*\" in",
            "case \"$*\" in\n*url,state,headRefOid,labels*) exit 1 ;;",
        ),
    )
    .unwrap();
    let path = bug_3078_marker(&fx);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs();
    std::fs::write(
        &path,
        format!("pr=7\nhead_sha=12345678é\nby=holder\npid=0\nstarted_at={now}\nttl_secs=1800\n"),
    )
    .unwrap();
    let out = bug_3078_start(&fx).output().unwrap();
    let log = text(&out);
    assert_eq!(out.status.code(), Some(44), "{log}");
    assert!(log.contains("head 12345678é"), "{log}");
}

#[test]
fn bug_3078_watch_child_keeps_exit_and_last_line() {
    let fx = bug_3078_fixture();
    let state = fx.repo.join(".aida/review-watch/state.json");
    std::fs::create_dir_all(state.parent().unwrap()).unwrap();
    let data = serde_json::json!({
        "version": 1, "repository": "github:github.com/test/repo", "max_concurrent": 2,
        "entries": {"PR-7": {"notices": {}, "attempts": [{
            "head": fx.sha, "phase": "running", "spawning": true,
            "identity": {"pid": std::process::id(), "start": "dispatcher", "boot": "fixture"},
            "token": "00000000-0000-4000-8000-000000000007"
        }]}}
    });
    use std::os::unix::fs::PermissionsExt;
    std::fs::write(&state, data.to_string()).unwrap();
    std::fs::set_permissions(state, std::fs::Permissions::from_mode(0o600)).unwrap();
    let claim = as_advisor(&fx)
        .args(["review", "claim", "--pr", "7", "--sha", &fx.sha])
        .output()
        .unwrap();
    assert!(claim.status.success(), "{}", text(&claim));
    let path = fx.base.join("watch.log");
    let file = std::fs::File::create(&path).unwrap();
    let status = bug_3078_start(&fx)
        .env("AIDA_REVIEW_WATCH_HEAD", &fx.sha)
        .stdout(file.try_clone().unwrap())
        .stderr(file)
        .status()
        .unwrap();
    let log = std::fs::read_to_string(path).unwrap();
    assert!(status.success(), "{log}");
    let expected = format!(
        "PR-7 at {}: a review is already running (marker); not launching",
        &fx.sha[..9]
    );
    assert_eq!(log.lines().last(), Some(expected.as_str()), "{log}");
}

#[test]
fn bug_3078_hand_refuses_reservation() {
    let fx = bug_3078_fixture();
    let state = fx.repo.join(".aida/review-watch/state.json");
    std::fs::create_dir_all(state.parent().unwrap()).unwrap();
    let data = serde_json::json!({
        "version": 1, "repository": "github:github.com/test/repo", "max_concurrent": 2,
        "entries": {"PR-7": {"notices": {}, "attempts": [{
            "head": fx.sha, "phase": "reserved", "token": "00000000-0000-4000-8000-000000000007"
        }]}}
    });
    use std::os::unix::fs::PermissionsExt;
    std::fs::write(&state, data.to_string()).unwrap();
    std::fs::set_permissions(state, std::fs::Permissions::from_mode(0o600)).unwrap();
    let out = bug_3078_start(&fx).output().unwrap();
    let log = text(&out);
    assert_eq!(out.status.code(), Some(44), "{log}");
    for expected in [
        "review-watch reservation PR-7",
        "since an unknown time",
        "until the attempt ends",
        "aida review watch status",
    ] {
        assert!(log.contains(expected), "{log}");
    }
}

fn contained_review(fx: &Fixture, force_deny: bool) -> Output {
    // Configure the fake itself; production children deliberately drop fixture env.
    // trace:STORY-2326 | ai:codex
    let script = FAKE_CLAUDE
        .replace(
            "$BUG2201_ENV_DUMP",
            fx.base.join("child-env").to_str().unwrap(),
        )
        .replace(
            "$BUG2201_ARGV_DUMP",
            fx.base.join("child-argv").to_str().unwrap(),
        )
        .replace("$BUG2201_FORCE_DENY", if force_deny { "1" } else { "" })
        .replace("$BUG2201_SPEC", &fx.spec)
        .replace("$BUG2201_SHA", fx.sha.trim());
    std::fs::write(fx.bin.join("claude"), script).unwrap();
    let mut cmd = as_advisor(fx);
    cmd.env("AIDA_CONTAINED", "1");
    if force_deny {
        cmd.env("BUG2201_FORCE_DENY", "1");
    }
    cmd.args([
        "queue",
        "work",
        "PR-7",
        "--role",
        "reviewer",
        "--no-human",
        "--fresh",
        "--no-pull",
        "--vendor",
        "claude",
    ])
    .output()
    .unwrap()
}

fn child_env(fx: &Fixture) -> Vec<(String, String)> {
    let raw = std::fs::read(fx.base.join("child-env")).expect("the fake vendor ran");
    raw.split(|b| *b == 0)
        .filter_map(|kv| {
            let kv = String::from_utf8_lossy(kv);
            kv.split_once('=')
                .map(|(k, v)| (k.to_string(), v.to_string()))
        })
        .collect()
}

#[test]
fn contained_reviewer_in_outside_project_records_its_verdict() {
    let fx = fixture();
    let out = contained_review(&fx, false);
    let log = text(&out);
    let argv = std::fs::read_to_string(fx.base.join("child-argv")).expect("the fake vendor ran");
    assert!(argv.contains("\"Bash(aida *)\""), "{argv}\n{log}");
    let lines: Vec<&str> = argv.lines().collect();
    let settings_at = lines
        .iter()
        .position(|a| *a == "--settings")
        .expect("contained launch passes --settings");
    let settings: serde_json::Value = serde_json::from_str(lines[settings_at + 1]).unwrap();
    let allow: Vec<&str> = settings["permissions"]["allow"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|r| r.as_str())
        .collect();
    assert!(
        !allow.iter().any(|r| r.starts_with("Bash(git")),
        "no git allow rule: {allow:?}"
    );
    assert!(
        child_env(&fx)
            .iter()
            .any(|(k, v)| k == "AIDA_AGENT_TYPE" && v == "claude"),
        "the reviewer child carries its agent identity: {log}"
    );
    // The reviewer's own record, in its review worktree.
    let record = fx
        .base
        .join("relay-pr-7/.aida/review-verdicts")
        .join("PR-7.json");
    assert!(record.is_file(), "the reviewer recorded its verdict: {log}");
    // The phase-3 handshake at the launcher's anchor (the fake vendor runs
    // outside Claude Code's OS sandbox, so the write lands in place).
    let verdict = fx.repo.join(".aida/review-verdicts/PR-7.json");
    assert!(
        verdict.is_file(),
        "the reviewer's verdict reaches the launcher: {log}"
    );
    let body: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&verdict).unwrap()).unwrap();
    // A request-changes verdict: the pinned fixture supplies the current
    // head, but no author evidence for an approval.
    assert!(
        body["verdict"]
            .as_str()
            .is_some_and(|v| v.to_ascii_lowercase().contains("request")),
        "{body}"
    );
    // Not the exit status: BUG-2149's collection then checks the verdict
    // against the PR's live head through the launcher's local origin, which
    // cannot answer a forge read. What BUG-2201 broke is upstream of it.
    assert!(!log.contains("permission layer denied"), "{log}");
    assert!(!log.contains("no agent identity is set"), "{log}");
}

#[test]
fn denied_reviewer_error_names_the_denied_calls() {
    let fx = fixture();
    let out = contained_review(&fx, true);
    let log = text(&out);
    assert_eq!(out.status.code(), Some(30), "no verdict exit: {log}");
    assert!(log.contains("permission layer denied 2"), "{log}");
    assert!(
        log.contains("Bash `aida review record --pr 7 --verdict approved`"),
        "{log}"
    );
    assert!(
        log.contains("Read `/primary/.aida-store/objects/x.yaml`"),
        "{log}"
    );
}

/// BUG-014: a PR branch without the reviewer config is refused before any
/// lease or worktree, naming what is missing; the vendor never runs.
// trace:BUG-b6b1278890774ef993d2ebc327862470-014 | ai:claude
#[test]
fn contained_reviewer_without_reviewer_config_is_refused_before_launch() {
    let fx = fixture_with(false);
    let out = contained_review(&fx, false);
    let log = text(&out);
    assert!(!out.status.success(), "{log}");
    assert!(
        log.contains("refusing to launch a contained reviewer for PR-7"),
        "{log}"
    );
    // `aida init` now scaffolds the egress allowlist, so only the allow
    // entries are missing from this hooks-only settings file.
    assert!(log.contains("`Bash(aida *)`"), "{log}");
    // The vendor preflight's `--version` probe may run; the review launch
    // (which passes `--settings`) must not.
    let argv = std::fs::read_to_string(fx.base.join("child-argv")).unwrap_or_default();
    assert!(
        !argv.contains("--settings"),
        "the reviewer never launched: {log}"
    );
    assert!(
        !fx.base.join("relay-pr-7").exists(),
        "no review worktree: {log}"
    );
}
