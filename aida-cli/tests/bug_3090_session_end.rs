#![cfg(target_os = "linux")]
// trace:BUG-3090 | ai:codex
#[path = "support/test_git.rs"]
mod test_git;

use aida_core::exec_context::Environment;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

const ID: &str = "c0ffee003090";
const OTHER: &str = "c0ffee003091";

struct Project {
    _temp: tempfile::TempDir,
    repo: PathBuf,
    home: PathBuf,
    seat: PathBuf,
}

fn isolated(cmd: &mut Command, cwd: &Path, home: &Path) {
    cmd.env_clear()
        .current_dir(cwd)
        .env("HOME", home)
        .env("PATH", "/usr/bin:/bin")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("NO_COLOR", "1")
        .env("AIDA_TELEMETRY", "0")
        .env("AIDA_TRUST_PID_NAMESPACE", "1");
}

fn success(out: Output) -> String {
    assert!(out.status.success(), "{out:?}");
    String::from_utf8(out.stdout).unwrap()
}

impl Project {
    fn new() -> Self {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        let p = Self {
            _temp: temp,
            repo: root.join("repo"),
            home: root.join("home"),
            seat: root.join("aida-seat-repo-task-3090"),
        };
        fs::create_dir(&p.home).unwrap();
        fs::create_dir(&p.repo).unwrap();
        p.git(&p.repo, &["init", "-q", "-b", "main"]);
        p.git(&p.repo, &["config", "user.name", "test"]);
        p.git(&p.repo, &["config", "user.email", "test@example.org"]);
        p.git(&p.repo, &["commit", "-q", "--allow-empty", "-m", "initial"]);
        p.git(&p.repo, &["init", "-q", "--bare", "../origin.git"]);
        p.git(
            &p.repo,
            &[
                "remote",
                "add",
                "origin",
                root.join("origin.git").to_str().unwrap(),
            ],
        );
        p.git(&p.repo, &["push", "-q", "origin", "main"]);
        success(
            p.cli(&p.repo)
                .args([
                    "init",
                    "--no-hooks",
                    "--no-skills",
                    "--no-agent-config",
                    "--no-roles",
                ])
                .output()
                .unwrap(),
        );
        fs::create_dir_all(p.repo.join(".aida/sessions")).unwrap();
        p
    }

    fn git(&self, cwd: &Path, args: &[&str]) -> String {
        let mut cmd = test_git::git_command();
        isolated(&mut cmd, cwd, &self.home);
        success(cmd.args(args).output().unwrap()).trim().to_owned()
    }

    fn cli(&self, cwd: &Path) -> Command {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_aida"));
        isolated(&mut cmd, cwd, &self.home);
        cmd
    }

    fn lease(&self, id: &str, path: &Path, kind: &str, pid: Option<u32>) {
        let scope = if id == ID { "TASK-3090" } else { "TASK-3091" };
        let mut body = format!(
            "id = {id:?}\nscope = {scope:?}\nslug = {scope:?}\nowner = \"test\"\n\
             worktree_path = {path:?}\nbranch = \"feat\"\nstarted_at = \"2026-10-21T00:00:00Z\"\n\
             hostname = \"test\"\nrole = \"implementer\"\ntree_kind = {kind:?}\n"
        );
        if let Some(pid) = pid {
            body.push_str(&format!("creator_pid = {pid}\n"));
        }
        fs::write(self.repo.join(format!(".aida/sessions/{id}.toml")), body).unwrap();
    }

    fn clone_seat(&self, pid: Option<u32>) {
        let origin = self.repo.parent().unwrap().join("origin.git");
        let pin = "refs/aida/seats/aida-seat-repo-task-3090";
        let sha = self.git(&self.repo, &["rev-parse", "HEAD"]);
        self.git(&self.repo, &["update-ref", pin, &sha]);
        self.git(
            &self.repo,
            &[
                "clone",
                "-q",
                "--no-checkout",
                "--no-hardlinks",
                "--reference",
                self.repo.to_str().unwrap(),
                origin.to_str().unwrap(),
                self.seat.to_str().unwrap(),
            ],
        );
        self.git(
            &self.seat,
            &["checkout", "-q", "--no-track", "-b", "feat", &sha],
        );
        fs::write(self.seat.join(".git/info/exclude"), ".aida/\n").unwrap();
        fs::create_dir(self.seat.join(".aida")).unwrap();
        fs::write(self.seat.join(".aida/seat-clone.toml"), format!(
            "main = {:?}\nbranch = \"feat\"\nbase_sha = {sha:?}\norigin_url = {origin:?}\npin = {pin:?}\n",
            self.repo
        )).unwrap();
        assert!(self.git(&self.seat, &["status", "--porcelain"]).is_empty());
        self.lease(ID, &self.seat, "clone", pid);
        fs::write(
            self.repo.join(".aida/sessions/mcp-claim.task-3090.toml"),
            "spec_id = \"TASK-3090\"\n",
        )
        .unwrap();
    }

    fn end(&self, cwd: &Path, args: &[&str], env_id: Option<&str>) -> Output {
        let mut cmd = self.cli(cwd);
        cmd.env("AIDA_SHELL_WRAPPER", "session,eval-block");
        if let Some(id) = env_id {
            cmd.env("AIDA_SESSION_ID", id);
        }
        let status = success(
            self.cli(&self.repo)
                .args(["status", "--full", "--format", "human"])
                .output()
                .unwrap(),
        );
        let expected = format!("Store path:   {}", self.repo.join(".aida-store").display());
        assert!(
            status.lines().any(|line| line.trim() == expected),
            "{status}"
        );
        assert_eq!(
            self.git(
                cwd,
                &["rev-parse", "--path-format=absolute", "--git-common-dir"]
            ),
            self.repo.join(".git").to_str().unwrap()
        );
        cmd.args(["session", "end"]).args(args).output().unwrap()
    }

    fn lease_path(&self, id: &str) -> PathBuf {
        self.repo.join(format!(".aida/sessions/{id}.toml"))
    }

    fn worktree(&self, path: &Path, id: &str, branch: &str) {
        self.git(
            &self.repo,
            &[
                "worktree",
                "add",
                "-q",
                "-b",
                branch,
                path.to_str().unwrap(),
            ],
        );
        self.lease(id, path, "worktree", None);
        let file = self.lease_path(id);
        let body = fs::read_to_string(&file).unwrap();
        fs::write(
            file,
            body.replace("branch = \"feat\"", &format!("branch = {branch:?}")),
        )
        .unwrap();
    }

    fn snapshot(&self) -> std::collections::BTreeMap<PathBuf, Vec<u8>> {
        let mut files = std::collections::BTreeMap::new();
        let mut paths = vec![
            self.lease_path(ID),
            self.repo.join(".aida/sessions/mcp-claim.task-3090.toml"),
            self.repo
                .join(".git/refs/aida/seats/aida-seat-repo-task-3090"),
            self.seat.clone(),
        ];
        while let Some(path) = paths.pop() {
            let bytes = if path.is_dir() {
                paths.extend(
                    fs::read_dir(&path)
                        .unwrap()
                        .map(|entry| entry.unwrap().path()),
                );
                Vec::new()
            } else {
                fs::read(&path).unwrap()
            };
            files.insert(path, bytes);
        }
        files
    }
}

fn outside(rule: &str) -> (Project, String) {
    let p = Project::new();
    p.clone_seat((rule == "ancestor").then(std::process::id));
    if rule != "single" {
        p.worktree(&p.home.join("other"), OTHER, "other");
    }
    let before = p.snapshot();
    let env_id = (rule == "env").then_some(ID);
    let mut command = String::new();
    for args in [&["--yes"][..], &["--force"], &[]] {
        let out = p.end(&p.repo, args, env_id);
        assert!(!out.status.success() && out.stdout.is_empty(), "{out:?}");
        let err = String::from_utf8(out.stderr).unwrap();
        for text in [
            "no session of its own",
            "TASK-3090",
            "implementer",
            "Active sessions:",
            p.seat.to_str().unwrap(),
        ] {
            assert!(err.contains(text), "{err}");
        }
        command = err
            .lines()
            .map(|line| line.trim().trim_start_matches("- "))
            .find(|line| *line == format!("aida session end {ID}"))
            .unwrap_or_else(|| panic!("{err}"))
            .to_owned();
        assert!(!err.contains("End it?"), "{err}");
        assert!(
            p.snapshot() == before,
            "clone, lease, claim or branch changed"
        );
    }

    (p, command)
}

/// Whether the program can read a seat clone with the bubblewrap on `path`.
/// The live gate (`AIDA_REQUIRE_BWRAP_LIVE`) does not accept a no.
// trace:BUG-3090 | ai:claude
fn bwrap_usable(env: &Environment, path: &std::ffi::OsStr) -> bool {
    let usable = Command::new("bwrap")
        .env("PATH", path)
        .args(["--unshare-all", "--new-session", "--die-with-parent"])
        .args(["--ro-bind", "/", "/", "--dev", "/dev", "--proc", "/proc"])
        .args(["--tmpfs", "/dev/shm", "true"])
        .output()
        .is_ok_and(|out| out.status.success());
    assert!(
        usable || env.get("AIDA_REQUIRE_BWRAP_LIVE").is_none(),
        "AIDA_REQUIRE_BWRAP_LIVE=1 but bwrap is absent or cannot unshare namespaces here"
    );
    usable
}

#[cfg(target_os = "linux")]
fn execute_hint(rule: &str) {
    let (p, command) = outside(rule);
    let peer = p.home.join("other");
    let other_lease = p.lease_path(OTHER);
    let before = (rule != "single").then(|| {
        let marker = peer.join("keep");
        fs::write(&marker, "other session").unwrap();
        (fs::read(&other_lease).unwrap(), marker)
    });

    let mut shell = Command::new("sh");
    isolated(&mut shell, &p.repo, &p.home);
    std::os::unix::fs::symlink(env!("CARGO_BIN_EXE_aida"), p.home.join("aida")).unwrap();
    // The check and the program find bubblewrap on the same PATH.
    let env = Environment::capture();
    let mut path = p.home.clone().into_os_string();
    path.push(":");
    path.push(env.get("PATH").unwrap());
    let out = shell
        .env("PATH", &path)
        .args(["-c", &format!("{command} --yes")])
        .output()
        .unwrap();

    // With bubblewrap the command names the session it is about to end; the
    // host's mail writers can still prevent removal after that. Without it
    // the clone cannot be read, and the refusal names the folder: the two IDs
    // share the eight characters that a refusal shows.
    let stderr = String::from_utf8(out.stderr).unwrap();
    let selected: Vec<_> = stderr
        .lines()
        .filter(|line| line.starts_with("About to end session "))
        .collect();
    if bwrap_usable(&env, &path) {
        let expected = format!("About to end session {ID}:");
        assert_eq!(selected, [expected], "{stderr}");
    } else {
        let refusal = format!(
            "works in the seat clone {}, whose state could not be read",
            p.seat.display()
        );
        assert!(
            !out.status.success() && selected.is_empty() && stderr.contains(&refusal),
            "{stderr}"
        );
        assert!(!stderr.contains(peer.to_str().unwrap()), "{stderr}");
        assert!(p.seat.is_dir() && p.lease_path(ID).exists());
    }
    if let Some((lease, marker)) = before {
        assert_eq!(fs::read(other_lease).unwrap(), lease);
        assert_eq!(fs::read_to_string(marker).unwrap(), "other session");
    }
}

#[test]
fn bug_3090_printed_commands_select_only_the_named_clone() {
    for rule in ["env", "ancestor", "single"] {
        execute_hint(rule);
    }
}

#[test]
fn bug_3090_env() {
    outside("env");
}

#[test]
fn bug_3090_ancestor() {
    outside("ancestor");
}

#[test]
fn bug_3090_single() {
    outside("single");
}

#[test]
fn bug_3090_zero_and_blank_selectors() {
    let p = Project::new();
    let out = p.end(&p.repo, &["--yes"], None);
    assert!(out.status.success() && out.stdout.is_empty(), "{out:?}");
    assert!(String::from_utf8_lossy(&out.stderr).contains("no active sessions"));
    for leased in [false, true] {
        if leased {
            p.clone_seat(None);
        }
        for blank in ["", "  "] {
            for args in [
                &[blank, "--yes"][..],
                &["--spec", blank, "--yes"],
                &["--branch", blank, "--yes"],
            ] {
                let out = p.end(&p.repo, args, None);
                assert!(!out.status.success() && out.stdout.is_empty(), "{out:?}");
                assert_eq!(p.lease_path(ID).exists(), leased);
                assert_eq!(p.seat.exists(), leased);
            }
        }
    }
}

#[test]
fn bug_3090_local_without_yes_keeps_session() {
    let p = Project::new();
    let local = p.home.join("local");
    p.worktree(&local, ID, "local");
    let lease = p.lease_path(ID);
    let before = fs::read(&lease).unwrap();

    let out = p.end(&local, &[], None);
    assert!(!out.status.success() && out.stdout.is_empty(), "{out:?}");
    let err = String::from_utf8(out.stderr).unwrap();
    let refusal = format!(
        "session {ID} was NOT ended — confirmation is required and stdin is not a terminal, \
         so nobody can answer the prompt. The lease at {} is still held. \
         Re-run with `--yes` (or `--force`) to confirm non-interactively.",
        lease.display()
    );
    assert!(err.contains(&refusal), "{err}");
    assert_eq!(fs::read(lease).unwrap(), before);
    assert!(local.is_dir());
}

#[test]
fn bug_3090_local_and_nested() {
    for below in [false, true] {
        let p = Project::new();
        let outer = p.home.join("outer");
        p.worktree(&outer, OTHER, "outer");
        let inner = outer.join("inner");
        p.worktree(&inner, ID, "inner");
        let cwd = if below {
            inner.join("sub")
        } else {
            inner.clone()
        };
        fs::create_dir_all(&cwd).unwrap();
        let out = p.end(&cwd, &["--yes", "--skip-ci"], Some(OTHER));
        assert!(out.status.success(), "{out:?}");
        assert!(!p.lease_path(ID).exists() && !inner.exists());
        assert!(p.lease_path(OTHER).exists() && outer.exists());
    }
}

#[test]
fn bug_3090_unleased_nested_git_worktree() {
    let p = Project::new();
    let outer = p.home.join("outer");
    p.worktree(&outer, ID, "outer");
    let child = outer.join(".claude/worktrees/child");
    p.git(
        &p.repo,
        &["worktree", "add", "-q", "--detach", child.to_str().unwrap()],
    );
    let other = p.home.join("other");
    p.lease(OTHER, &other, "worktree", None);
    let before = fs::read(p.lease_path(ID)).unwrap();
    let out = p.end(&child, &["--yes"], None);
    assert!(!out.status.success() && out.stdout.is_empty(), "{out:?}");
    let err = String::from_utf8(out.stderr).unwrap();
    assert!(
        err.contains("no session of its own") && err.contains(&format!("aida session end {ID}")),
        "{err}"
    );
    assert!(child.exists() && outer.exists());
    assert_eq!(fs::read(p.lease_path(ID)).unwrap(), before);
}
