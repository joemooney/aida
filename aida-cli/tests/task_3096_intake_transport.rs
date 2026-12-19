//! Independent intake transport against local remotes; no real store or network.
// trace:TASK-3096 | ai:codex
mod support;
#[path = "support/test_git.rs"]
mod test_git;
use serde_json::{json, Value};
use std::fs;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use tempfile::TempDir;

struct Fixture {
    _temp: TempDir,
    root: PathBuf,
    home: PathBuf,
}
impl Fixture {
    fn new() -> Self {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("repo");
        let home = temp.path().join("home");
        fs::create_dir(&root).unwrap();
        fs::create_dir(&home).unwrap();
        let f = Self {
            _temp: temp,
            root,
            home,
        };
        f.git(&["init", "-q", "-b", "main"]);
        // Transport trust must not depend on the launching host's umask.
        // trace:STORY-2493 | ai:codex
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(f.root.join(".git"), fs::Permissions::from_mode(0o700)).unwrap();
        f.git(&["commit", "-q", "--allow-empty", "-m", "product"]);
        f.git(&["branch", "aida-store"]);
        f
    }
    fn cmd(&self, args: &[&str]) -> Command {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_aida"));
        // Restrict only the forked child; never race a process-wide test umask.
        // trace:STORY-2493 | ai:codex
        use std::os::unix::process::CommandExt;
        unsafe {
            cmd.pre_exec(|| {
                libc::umask(0o077);
                Ok(())
            });
        }
        for (key, _) in std::env::vars_os() {
            if key.to_string_lossy().starts_with("AIDA_")
                || key.to_string_lossy().starts_with("GIT_")
                || key.to_string_lossy().starts_with("REQ_")
            {
                cmd.env_remove(key);
            }
        }
        cmd.current_dir(&self.root)
            .args(args)
            .env("HOME", &self.home)
            .env("XDG_CONFIG_HOME", self.home.join("config"))
            .env("XDG_CACHE_HOME", self.home.join("cache"))
            .env("AIDA_TELEMETRY", "0")
            .env("AIDA_USER", "intake-test")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", "/dev/null");
        if self.root.join(".aida/config.toml").exists() {
            let grant =
                support::ensure_seat_for(&self.home, &self.root, "intake-test", "advisor", &[])
                    .unwrap();
            let grant_path = self.home.join(format!(".aida/session-grants/{grant}.json"));
            let mut record: Value =
                serde_json::from_slice(&fs::read(&grant_path).unwrap()).unwrap();
            let pid = std::process::id();
            let start = aida_core::liveness::process_start_identity(pid).unwrap();
            let ns = aida_core::local_pid_ns().unwrap();
            let start = if ns.trim().parse::<u64>().unwrap()
                == aida_core::process_probe::INITIAL_PID_NAMESPACE_INODE
            {
                start
            } else {
                format!("pidns-{}/{start}", ns.trim())
            };
            record["binding"] = json!([format!("proc:{pid}@{start}")]);
            fs::write(grant_path, serde_json::to_vec(&record).unwrap()).unwrap();
            cmd.env("AIDA_SESSION_GRANT", grant)
                .env("AIDA_SESSION_ROLE", "advisor");
        }
        cmd
    }
    fn run(&self, args: &[&str]) -> Output {
        self.cmd(args).output().unwrap()
    }
    fn git(&self, args: &[&str]) -> String {
        git(&self.root, args)
    }
    fn intake(&self) -> PathBuf {
        self.root.join(".git/aida-intake/worktree")
    }
    fn enroll(&self, remote: &Path) {
        good(&self.run(&[
            "intent",
            "enroll",
            "--remote",
            remote.to_str().unwrap(),
            "--reviewed",
        ]));
    }
    fn note(&self, title: &str) -> String {
        fs::write(
            self.root.join("body.md"),
            "Untrusted text: $(touch NEVER)\n",
        )
        .unwrap();
        let title_arg = format!("--title={title}");
        let out = self.run(&[
            "intent",
            "note",
            "--category",
            "observation",
            &title_arg,
            "--file",
            "body.md",
        ]);
        good(&out);
        fs::write(self.root.join("envelope.json"), &out.stdout).unwrap();
        serde_json::from_slice::<Value>(&out.stdout).unwrap()["checksum"]
            .as_str()
            .unwrap()
            .into()
    }
    fn publish(&self) -> Output {
        self.run(&["intent", "publish", "--file", "envelope.json", "--reviewed"])
    }
    fn snapshot(&self) -> (String, Option<Vec<u8>>) {
        (
            self.git(&["show-ref"]),
            fs::read(self.root.join(".git/index")).ok(),
        )
    }
}
fn git(root: &Path, args: &[&str]) -> String {
    let name = if root.file_name().is_some_and(|name| name == "worktree") {
        "AIDA Intake"
    } else {
        "Fixture"
    };
    let email = if name == "AIDA Intake" {
        "intake@invalid"
    } else {
        "fixture@invalid"
    };
    let out = test_git::git_command()
        .current_dir(root)
        .args(args)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_AUTHOR_NAME", name)
        .env("GIT_AUTHOR_EMAIL", email)
        .env("GIT_COMMITTER_NAME", name)
        .env("GIT_COMMITTER_EMAIL", email)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8(out.stdout).unwrap().trim().into()
}
fn good(out: &Output) {
    assert!(
        out.status.success(),
        "{} {}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
}
fn bad(out: &Output, reason: &str) {
    assert!(!out.status.success(), "unexpected success");
    assert!(
        String::from_utf8_lossy(&out.stderr).contains(reason),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
}
fn remote(temp: &TempDir) -> PathBuf {
    let path = temp.path().join("remote.git");
    git(
        temp.path(),
        &["init", "--bare", "-q", path.to_str().unwrap()],
    );
    path
}

// A git that runs ON_INIT for `git init`. trace:BUG-2883 | ai:claude
const SHIM: &str = "#!/bin/sh\nPATH=${PATH#*:}\ncase \" $* \" in *' init '*) eval \"$ON_INIT\";; *) exec git \"$@\";; esac\n";
const EMPTY: &str = "git \"$@\"; umask 022; mkdir worktree; ls -di worktree > ../ino";
const FULL: &str = "git \"$@\"; umask 022; mkdir -p worktree/.git/objects worktree/.git/refs";
const SWAP: &str = "git \"$@\"; cd ..; mv aida-intake held; mkdir -m 700 aida-intake; cd aida-intake; umask 022; mkdir -p worktree/.git/objects worktree/.git/refs";
fn enroll_0002(f: &Fixture, on_init: &str) -> Output {
    use std::os::unix::{fs::PermissionsExt, process::CommandExt};
    let tmp = f._temp.path();
    git(tmp, &["init", "--bare", "-q", "remote.git"]);
    fs::create_dir_all(tmp.join("bin")).unwrap();
    fs::write(tmp.join("bin/git"), SHIM).unwrap();
    fs::set_permissions(tmp.join("bin/git"), fs::Permissions::from_mode(0o755)).unwrap();
    let mut path = tmp.join("bin:").into_os_string();
    let env = aida_core::exec_context::Environment::capture();
    path.push(env.get("PATH").unwrap());
    let remote = tmp.join("remote.git").display().to_string();
    let mut cmd = f.cmd(&["intent", "enroll", "--remote", &remote, "--reviewed"]);
    cmd.env("PATH", path).env("ON_INIT", on_init);
    unsafe { cmd.pre_exec(|| Ok(drop(libc::umask(0o002)))) };
    cmd.output().unwrap()
}
fn modes(f: &Fixture) -> Vec<u32> {
    let mode = |n| fs::symlink_metadata(f.intake().join(n)).unwrap().mode() & 0o7777;
    ["", ".git", ".git/objects", ".git/refs"].map(mode).to_vec()
}
// trace:BUG-2883.ac789d14 | ai:claude
#[test]
fn bug_2883_enroll_works_with_umask_0002() {
    use std::os::unix::fs::PermissionsExt;
    for parent in [0o700, 0o2775] {
        let f = Fixture::new();
        fs::set_permissions(f.root.join(".git"), fs::Permissions::from_mode(parent)).unwrap();
        good(&enroll_0002(&f, "git \"$@\""));
        let parent_mode = fs::metadata(f.root.join(".git")).unwrap().mode() & 0o7777;
        assert_eq!((modes(&f), parent_mode), (vec![0o700; 4], parent));
    }
}
// trace:BUG-2883.ac789d14 | ai:claude
#[test]
fn bug_2883_failed_init_then_retry() {
    for on_init in ["git \"$@\"; exit 1", "exit 1"] {
        let f = Fixture::new();
        bad(&enroll_0002(&f, on_init), "refused (init)");
        assert!(!f.intake().exists(), "{on_init}");
        good(&enroll_0002(&f, "git \"$@\""));
        good(&f.run(&["intent", "list"]));
    }
}
// trace:BUG-2883.ac789d14 | ai:claude
#[test]
fn bug_2883_checkout_that_appears_is_not_changed() {
    let f = Fixture::new();
    bad(&enroll_0002(&f, EMPTY), "not be put in place");
    let meta = fs::symlink_metadata(f.intake()).unwrap();
    let ino = fs::read_to_string(f.intake().join("../../ino")).unwrap();
    let ino: u64 = ino.split_whitespace().next().unwrap().parse().unwrap();
    assert_eq!((meta.mode() & 0o7777, meta.ino()), (0o755, ino));
    assert!(fs::read_dir(f.intake()).unwrap().next().is_none());
    let f = Fixture::new();
    bad(&enroll_0002(&f, FULL), "not be put in place");
    assert_eq!(modes(&f), [0o755; 4]);
}
// trace:BUG-2883.ac789d14 | ai:claude
#[test]
fn bug_2883_replaced_intake_folder_is_not_changed() {
    let f = Fixture::new();
    bad(&enroll_0002(&f, SWAP), "private directory changed; refused");
    assert_eq!(modes(&f), [0o755; 4]);
}
// trace:BUG-2883.ac789d14 | ai:claude
#[cfg(unix)]
#[test]
fn bug_2883_enroll_under_default_acl() {
    use std::os::unix::fs::PermissionsExt;
    let f = Fixture::new();
    let parent = f.root.join(".git");
    fs::set_permissions(&parent, fs::Permissions::from_mode(0o2775)).unwrap();
    let sh = |c: &str| {
        let mut cmd = Command::new("sh");
        cmd.args(["-c", c, "sh"]).arg(&parent).env("LC_ALL", "C");
        cmd.output().unwrap()
    };
    let set = sh("setfacl -d -m g::rwx,o::rx \"$1\"");
    let err = String::from_utf8_lossy(&set.stderr);
    if ["not found", "not supported", "not implemented"]
        .iter()
        .any(|e| err.contains(e))
    {
        return eprintln!("skipped: no setfacl or no default ACLs: {err}");
    }
    good(&set);
    let acl = || {
        let out = sh("getfacl -cp \"$1\"");
        good(&out);
        out.stdout
    };
    let state = || (fs::metadata(&parent).unwrap().mode() & 0o7777, acl());
    let before = state();
    let text = String::from_utf8_lossy(&before.1).into_owned();
    for line in [
        "default:user::rwx",
        "default:group::rwx",
        "default:other::r-x",
    ] {
        assert!(text.lines().any(|l| l == line), "{line} missing: {text}");
    }
    good(&enroll_0002(&f, "git \"$@\""));
    assert_eq!((modes(&f), state()), (vec![0o700; 4], before));
}
// trace:BUG-2883.ac789d14 | ai:claude
#[test]
fn bug_2883_existing_writable_worktree_refuses_unchanged() {
    use std::os::unix::fs::PermissionsExt;
    let f = Fixture::new();
    good(&enroll_0002(&f, "git \"$@\""));
    for dir in ["", ".git", ".git/objects", ".git/refs"] {
        fs::set_permissions(f.intake().join(dir), fs::Permissions::from_mode(0o775)).unwrap();
    }
    let remote = f._temp.path().join("remote.git").display().to_string();
    for args in [
        &["intent", "enroll", "--remote", &remote, "--reviewed"][..],
        &["intent", "list"],
    ] {
        bad(&f.run(args), "not group- or other-writable");
        assert_eq!(modes(&f), [0o775; 4]);
    }
}
// trace:BUG-2883.ac7c0d05 | ai:codex
#[test]
fn bug_2883_list_says_when_it_last_pulled() {
    use chrono::{DateTime, TimeDelta, Utc};
    let start = Utc::now();
    let (sender, receiver) = (Fixture::new(), Fixture::new());
    let remote = remote(&sender._temp);
    sender.enroll(&remote);
    receiver.enroll(&remote);
    sender.note("Waiting observation");
    good(&sender.publish());
    let list = || {
        let out = receiver.run(&["intent", "list", "--json"]);
        good(&out);
        serde_json::from_slice::<Value>(&out.stdout).unwrap()
    };
    assert_eq!(list(), json!({"last_pull": null, "messages": []}));
    let out = receiver.run(&["intent", "list"]);
    good(&out);
    assert!(out.stdout.is_empty());
    assert!(String::from_utf8_lossy(&out.stderr).contains("No pull in this clone yet"));
    good(&receiver.run(&["intent", "pull"]));
    let pulled = list();
    assert!(DateTime::parse_from_rfc3339(pulled["last_pull"].as_str().unwrap()).unwrap() >= start);
    assert_eq!(pulled["messages"].as_array().unwrap().len(), 1);
    let old = (Utc::now() - TimeDelta::days(3)).to_rfc3339();
    fs::write(receiver.intake().join(".git/aida-last-pull"), &old).unwrap();
    let out = receiver.run(&["intent", "list"]);
    good(&out);
    assert!(String::from_utf8_lossy(&out.stderr).contains("3 days ago"));
    fs::rename(&remote, remote.with_file_name("moved.git")).unwrap();
    bad(&receiver.run(&["intent", "pull"]), "refused");
    assert_eq!(list()["last_pull"], old);
}

// trace:BUG-2883.ac7c0d05 | ai:codex
#[test]
fn bug_2883_recreated_checkout_shows_no_old_stamp() {
    let (sender, f) = (Fixture::new(), Fixture::new());
    let remote = remote(&sender._temp);
    sender.enroll(&remote);
    f.enroll(&remote);
    sender.note("Waiting observation");
    good(&sender.publish());
    let list = || {
        let out = f.run(&["intent", "list", "--json"]);
        good(&out);
        serde_json::from_slice::<Value>(&out.stdout).unwrap()
    };
    let profile = f.intake().with_file_name("profile.json");
    let saved = fs::read(&profile).unwrap();
    good(&f.run(&["intent", "pull"]));
    assert!(
        list()["last_pull"].is_string(),
        "expected a stamp after pull"
    );
    fs::remove_dir_all(f.intake()).unwrap();
    assert_eq!(list(), json!({"last_pull": null, "messages": []}));
    assert!(f.intake().join(".git").is_dir());
    assert_eq!(fs::read(profile).unwrap(), saved);
    good(&f.run(&["intent", "pull"]));
    let pulled = list();
    assert!(chrono::DateTime::parse_from_rfc3339(pulled["last_pull"].as_str().unwrap()).is_ok());
    assert_eq!(pulled["messages"].as_array().unwrap().len(), 1);
}

#[test]
fn round_trip_receipts_duplicates_and_product_store_index_isolation() {
    let temp = tempfile::tempdir().unwrap();
    let remote = remote(&temp);
    let sender = Fixture::new();
    let receiver = Fixture::new();
    init_fixture_store(&receiver);
    let before = sender.snapshot();
    let other_before = receiver.snapshot();
    bad(&sender.run(&["intent", "publish"]), "not enrolled");
    good(&enroll_writer(&sender, &remote, false));
    good(&enroll_with_inbox(&receiver, &remote, true, true));
    let checksum = sender.note("Review this");
    bad(
        &sender.run(&["intent", "publish", "--file", "envelope.json"]),
        "--reviewed",
    );
    good(&sender.publish());
    let branch = format!("refs/heads/aida-feedback-{PRODUCER}");
    let tip = git(&sender.intake(), &["rev-parse", &branch]);
    good(&sender.publish());
    assert_eq!(tip, git(&sender.intake(), &["rev-parse", &branch]));
    assert_eq!(
        git(&remote, &["for-each-ref", "--format=%(refname)"]),
        branch
    );
    good(&receiver.run(&["intent", "pull"]));
    let out = receiver.run(&["--format", "json", "intent", "list"]);
    good(&out);
    let rows = &serde_json::from_slice::<Value>(&out.stdout).unwrap()["messages"];
    assert_eq!(rows[0]["state"], "pending");
    assert_eq!(rows[0]["checksum"], checksum);
    good(&receiver.run(&["intent", "process", &checksum, "--action", "pending"]));
    assert!(!receiver
        .intake()
        .join(format!("receipts/{checksum}.json"))
        .exists());
    good(&receiver.run(&["intent", "process", &checksum, "--action", "dismiss"]));
    good(&receiver.run(&["intent", "process", &checksum, "--action", "dismiss"]));
    bad(
        &receiver.run(&["intent", "process", &checksum, "--action", "create"]),
        "already processed",
    );
    let out = receiver.run(&["intent", "list", "--json"]);
    good(&out);
    assert_eq!(
        serde_json::from_slice::<Value>(&out.stdout).unwrap()["messages"],
        json!([])
    );
    let out = receiver.run(&["intent", "list", "--all", "--json"]);
    good(&out);
    assert_eq!(
        serde_json::from_slice::<Value>(&out.stdout).unwrap()["messages"][0]["state"],
        "processed"
    );
    good(&sender.run(&["intent", "pull"]));
    assert_eq!(sender.snapshot(), before);
    assert_eq!(receiver.snapshot(), other_before);
    assert!(!sender.root.join(".aida").exists());
    assert!(!receiver.root.join("NEVER").exists());
    assert!(!sender.root.join(".git/FETCH_HEAD").exists());
    assert!(sender
        .intake()
        .join(format!("receipts/{checksum}.json"))
        .is_file());
}

#[test]
fn concurrent_duplicate_publication_serializes_interleaves_and_rewrite_refuses() {
    let temp = tempfile::tempdir().unwrap();
    let remote = remote(&temp);
    let a = Fixture::new();
    let b = Fixture::new();
    a.enroll(&remote);
    b.enroll(&remote);
    a.note("one");
    let mut children: Vec<_> = (0..3)
        .map(|_| {
            a.cmd(&["intent", "publish", "--file", "envelope.json", "--reviewed"])
                .stdout(std::process::Stdio::piped())
                .stderr(std::process::Stdio::piped())
                .spawn()
                .unwrap()
        })
        .collect();
    for child in children.drain(..) {
        good(&child.wait_with_output().unwrap());
    }
    assert_eq!(git(&a.intake(), &["rev-list", "--count", "HEAD"]), "1");
    good(&b.run(&["intent", "pull"]));
    a.note("two");
    good(&a.publish());
    // b never pulled "two": publication syncs first and appends on the new tip.
    // trace:TASK-3096 | ai:claude
    b.note("three");
    good(&b.publish());
    good(&a.run(&["intent", "pull"]));
    assert_eq!(git(&a.intake(), &["rev-list", "--count", "HEAD"]), "3");
    assert_eq!(
        git(&a.intake(), &["rev-parse", "HEAD"]),
        git(&b.intake(), &["rev-parse", "HEAD"])
    );
    // Divergence now only arises from a rewrite outside AIDA (force push).
    let four = a.note("four");
    git(&a.intake(), &["reset", "-q", "--hard", "HEAD~1"]);
    fs::copy(
        a.root.join("envelope.json"),
        a.intake().join(format!("observations/{four}.json")),
    )
    .unwrap();
    git(&a.intake(), &["add", "."]);
    git(
        &a.intake(),
        &["commit", "-qm", "Record reviewed intake data"],
    );
    git(
        &a.intake(),
        &[
            "push",
            "--force",
            remote.to_str().unwrap(),
            "HEAD:refs/heads/aida-intent",
        ],
    );
    let tip = git(&b.intake(), &["rev-parse", "HEAD"]);
    bad(&b.run(&["intent", "pull"]), "diverged");
    b.note("five");
    bad(&b.publish(), "diverged");
    assert_eq!(tip, git(&b.intake(), &["rev-parse", "HEAD"]));
}

/// Review round 2 finding 1: the receiver processes while the sender keeps
/// publishing without pulling. No step diverges or needs manual recovery.
// trace:TASK-3096 | ai:claude
#[test]
fn two_site_process_and_publication_interleave_without_divergence() {
    let temp = tempfile::tempdir().unwrap();
    let remote = remote(&temp);
    let work = Fixture::new();
    let home = Fixture::new();
    good(&enroll_writer(&work, &remote, false));
    home.git(&["branch", "-D", "aida-store"]);
    good(&home.run(&[
        "init",
        "--no-skills",
        "--no-hooks",
        "--no-agent-config",
        "--no-roles",
    ]));
    good(&enroll_with_inbox(&home, &remote, true, true));
    let first = work.note("First observation");
    good(&work.publish());
    // Home never ran pull: process synchronizes, writes, and publishes the receipt.
    good(&home.run(&["intent", "process", &first, "--action", "create"]));
    // Work is stale (no receipt) and publishes between home's process and publish.
    let second = work.note("Second observation");
    good(&work.publish());
    good(&home.run(&["intent", "pull"]));
    let out = home.run(&["intent", "list", "--json"]);
    good(&out);
    let rows = &serde_json::from_slice::<Value>(&out.stdout).unwrap()["messages"];
    assert_eq!(rows.as_array().unwrap().len(), 1);
    assert_eq!(rows[0]["checksum"], second);
    good(&home.run(&["intent", "process", &second, "--action", "dismiss"]));
    good(&work.run(&["intent", "pull"]));
    for checksum in [&first, &second] {
        assert!(work
            .intake()
            .join(format!("receipts/{checksum}.json"))
            .is_file());
    }
    let published = git(
        &remote,
        &[
            "ls-tree",
            "-r",
            "--name-only",
            &format!("refs/heads/aida-feedback-receipts-{PROCESSOR}"),
        ],
    );
    assert!(published.contains(&format!("receipts/{first}.json")));
    assert!(published.contains(&format!("receipts/{second}.json")));
    // Repeating the create on the synchronized home reuses the receipt.
    good(&home.run(&["intent", "process", &first, "--action", "create"]));
    let store_path = aida_core::store_locate::detect_distributed_store_from(&home.root).unwrap();
    let backend = aida_core::GitBackend::new(&store_path).unwrap();
    let store = aida_core::DatabaseBackend::load(&backend).unwrap();
    assert_eq!(
        store
            .requirements
            .iter()
            .filter(|r| r.title == "First observation")
            .count(),
        1
    );
}

/// A receipt that cannot be published after a confirmed spec write keeps the
/// journal; rerunning the same command publishes it without a second write.
// trace:TASK-3096 | ai:claude
#[test]
fn unpublishable_receipt_retries_without_a_second_spec_write() {
    use std::os::unix::fs::PermissionsExt;
    let temp = tempfile::tempdir().unwrap();
    let remote = remote(&temp);
    let work = Fixture::new();
    let home = Fixture::new();
    good(&enroll_writer(&work, &remote, false));
    home.git(&["branch", "-D", "aida-store"]);
    good(&home.run(&[
        "init",
        "--no-skills",
        "--no-hooks",
        "--no-agent-config",
        "--no-roles",
    ]));
    good(&enroll_with_inbox(&home, &remote, true, true));
    let checksum = work.note("Receipt retry");
    good(&work.publish());
    // Fetch still works from a read-only object database; push cannot write.
    let objects = remote.join("objects");
    fs::set_permissions(&objects, fs::Permissions::from_mode(0o555)).unwrap();
    if fs::write(objects.join("probe"), b"").is_ok() {
        // Running as a superuser: permissions cannot simulate a refused push.
        fs::remove_file(objects.join("probe")).unwrap();
        fs::set_permissions(&objects, fs::Permissions::from_mode(0o755)).unwrap();
        return;
    }
    good(&home.run(&["intent", "pull"]));
    let checkpoint = home.root.join(format!(
        ".git/aida-intake/validated-tip-aida-feedback-{PRODUCER}"
    ));
    let accepted = fs::read(&checkpoint).unwrap();
    let failed = home.run(&["intent", "process", &checksum, "--action", "create"]);
    assert_eq!(fs::read(&checkpoint).unwrap(), accepted);
    fs::set_permissions(&objects, fs::Permissions::from_mode(0o755)).unwrap();
    bad(&failed, "rerun the same process command");
    bad(&failed, "Intake push refused:");
    assert!(!String::from_utf8_lossy(&failed.stderr).contains("lost the race"));
    assert!(home
        .root
        .join(format!(".git/aida-intake/operation-{checksum}.json"))
        .exists());
    assert!(!home
        .intake()
        .join(format!("receipts/{checksum}.json"))
        .exists());
    let store_path = aida_core::store_locate::detect_distributed_store_from(&home.root).unwrap();
    let count = || {
        let backend = aida_core::GitBackend::new(&store_path).unwrap();
        aida_core::DatabaseBackend::load(&backend)
            .unwrap()
            .requirements
            .iter()
            .filter(|r| r.title == "Receipt retry")
            .count()
    };
    assert_eq!(count(), 1);
    good(&home.run(&["intent", "process", &checksum, "--action", "create"]));
    assert_eq!(count(), 1);
    assert!(!home
        .root
        .join(format!(".git/aida-intake/operation-{checksum}.json"))
        .exists());
    good(&work.run(&["intent", "pull"]));
    assert!(work
        .intake()
        .join(format!("receipts/{checksum}.json"))
        .is_file());
}

#[test]
fn configured_sensitive_content_conflicting_bytes_and_unknown_schema_refuse() {
    let temp = tempfile::tempdir().unwrap();
    let remote = remote(&temp);
    let f = Fixture::new();
    good(&f.run(&[
        "intent",
        "enroll",
        "--remote",
        remote.to_str().unwrap(),
        "--reviewed",
        "--deny-pattern",
        "SECRET",
    ]));
    f.note("SECRET");
    bad(&f.publish(), "Sensitive content");
    f.note("clean");
    good(&f.publish());
    let raw = fs::read(f.root.join("envelope.json")).unwrap();
    let value: Value = serde_json::from_slice(&raw).unwrap();
    fs::write(
        f.root.join("envelope.json"),
        serde_json::to_vec_pretty(&value).unwrap(),
    )
    .unwrap();
    bad(&f.publish(), "Conflicting bytes");
    let mut value = value;
    value["unexpected"] = json!(true);
    fs::write(
        f.root.join("envelope.json"),
        serde_json::to_vec(&value).unwrap(),
    )
    .unwrap();
    bad(&f.publish(), "Invalid envelope schema");
    bad(
        &f.run(&["intent", "enroll", "--remote", "/different", "--reviewed"]),
        "already enrolled",
    );
}

#[test]
fn hostile_intermediate_history_never_moves_accepted_branch() {
    let temp = tempfile::tempdir().unwrap();
    let remote = remote(&temp);
    let sender = Fixture::new();
    let receiver = Fixture::new();
    sender.enroll(&remote);
    receiver.enroll(&remote);
    sender.note("safe");
    good(&sender.publish());
    good(&receiver.run(&["intent", "pull"]));
    let accepted = git(&receiver.intake(), &["rev-parse", "HEAD"]);
    // A hostile file is introduced then deleted: validating only the tip would miss it.
    fs::write(sender.intake().join("leak.txt"), "private").unwrap();
    git(&sender.intake(), &["add", "leak.txt"]);
    git(
        &sender.intake(),
        &["commit", "-qm", "Record reviewed intake data"],
    );
    git(&sender.intake(), &["rm", "-q", "leak.txt"]);
    git(
        &sender.intake(),
        &["commit", "-qm", "Record reviewed intake data"],
    );
    git(
        &sender.intake(),
        &[
            "push",
            remote.to_str().unwrap(),
            "HEAD:refs/heads/aida-intent",
        ],
    );
    bad(&receiver.run(&["intent", "pull"]), "Unexpected intake path");
    assert_eq!(accepted, git(&receiver.intake(), &["rev-parse", "HEAD"]));
}

#[test]
fn incoming_policy_violation_and_symlink_modes_refuse_before_acceptance() {
    let temp = tempfile::tempdir().unwrap();
    let remote = remote(&temp);
    let sender = Fixture::new();
    let receiver = Fixture::new();
    sender.enroll(&remote);
    good(&receiver.run(&[
        "intent",
        "enroll",
        "--remote",
        remote.to_str().unwrap(),
        "--reviewed",
        "--deny-pattern",
        "SECRET",
    ]));
    sender.note("SECRET");
    good(&sender.publish());
    bad(&receiver.run(&["intent", "pull"]), "Sensitive content");
    assert!(receiver.run(&["intent", "list", "--json"]).status.success());
    // Refuse a replaced private directory, before any Git helper can use it.
    let third = Fixture::new();
    std::os::unix::fs::symlink(temp.path(), third.root.join(".git/aida-intake")).unwrap();
    bad(
        &third.run(&[
            "intent",
            "enroll",
            "--remote",
            remote.to_str().unwrap(),
            "--reviewed",
        ]),
        "private directory unavailable",
    );
}

#[test]
fn explicit_create_comment_and_recovery_do_not_repeat_spec_writes() {
    let temp = tempfile::tempdir().unwrap();
    let remote = remote(&temp);
    let f = Fixture::new();
    let work = Fixture::new();
    good(&enroll_writer(&work, &remote, false));
    f.git(&["branch", "-D", "aida-store"]);
    good(&f.run(&[
        "init",
        "--no-skills",
        "--no-hooks",
        "--no-agent-config",
        "--no-roles",
    ]));
    good(&enroll_with_inbox(&f, &remote, true, true));
    let store_before_publication = f.snapshot();
    let checksum = work.note("--an-untrusted-title");
    good(&work.publish());
    assert_eq!(f.snapshot(), store_before_publication);
    let out = f.run(&[
        "intent", "process", &checksum, "--action", "create", "--json",
    ]);
    good(&out);
    let receipt: Value = serde_json::from_slice(&out.stdout).unwrap();
    let create_output = out.stdout;
    let receipt_bytes = fs::read(f.intake().join(format!("receipts/{checksum}.json"))).unwrap();
    let wire_receipt: Value = serde_json::from_slice(&receipt_bytes).unwrap();
    let destination = wire_receipt["destination"].as_str().unwrap();
    let store_path = aida_core::store_locate::detect_distributed_store_from(&f.root).unwrap();
    let load = || {
        let backend = aida_core::GitBackend::new(&store_path).unwrap();
        aida_core::DatabaseBackend::load(&backend).unwrap()
    };
    let first = load();
    let req = first
        .get_requirement_unambiguous(destination)
        .unwrap()
        .unwrap();
    assert_eq!(receipt["destination"], req.friendly_id());
    assert_eq!(req.title, "--an-untrusted-title");
    assert_eq!(req.status, aida_core::RequirementStatus::Draft);
    let count = first.requirements.len();
    good(&f.run(&["intent", "process", &checksum, "--action", "create"]));
    assert_eq!(load().requirements.len(), count);
    let comment_checksum = work.note("Comment title");
    good(&work.publish());
    let out = f.run(&[
        "intent",
        "process",
        &comment_checksum,
        "--action",
        "comment",
        "--target",
        destination,
        "--json",
    ]);
    good(&out);
    let comment_output = out.stdout;
    let comments = load()
        .get_requirement_unambiguous(destination)
        .unwrap()
        .unwrap()
        .comments
        .len();
    good(&f.run(&[
        "intent",
        "process",
        &comment_checksum,
        "--action",
        "comment",
        "--target",
        destination,
    ]));
    assert_eq!(
        load()
            .get_requirement_unambiguous(destination)
            .unwrap()
            .unwrap()
            .comments
            .len(),
        comments
    );

    // Simulate crash after a canonical comment write, before receipt persistence:
    // a durable journal plus exact operation marker recovers without re-execution.
    let recover = work.note("Recover a confirmed operation");
    good(&work.publish());
    let operation = uuid::Uuid::new_v4().to_string();
    let journal = json!({"version":1,"checksum":recover,"action":"comment","target":destination,"operation":operation,"store":store_path.canonicalize().unwrap()});
    let private =
        aida_core::transport_policy::Private::open(&f.root.join(".git/aida-intake")).unwrap();
    private
        .write(
            &format!("operation-{recover}.json"),
            &serde_json::to_vec(&journal).unwrap(),
        )
        .unwrap();
    let current_profile = private.read("profile.json").unwrap().unwrap();
    let mut legacy: Value = serde_json::from_slice(&current_profile).unwrap();
    legacy.as_object_mut().unwrap().remove("inbox").unwrap();
    private
        .write("profile.json", &serde_json::to_vec(&legacy).unwrap())
        .unwrap();
    let writer = temp.path().join("unexpected-writer");
    let started = temp.path().join("writer-started");
    use std::os::unix::fs::PermissionsExt;
    fs::write(&writer, "#!/bin/sh\ntouch \"$WRITER_STARTED\"\nexit 1\n").unwrap();
    fs::set_permissions(&writer, fs::Permissions::from_mode(0o700)).unwrap();
    let before_replay = f.snapshot();
    for (digest, action, expected) in [
        (checksum.as_str(), "create", create_output),
        (comment_checksum.as_str(), "comment", comment_output),
    ] {
        let mut args = vec!["intent", "process", digest, "--action", action, "--json"];
        if action == "comment" {
            args.extend(["--target", destination]);
        }
        let replay = f
            .cmd(&args)
            .env("AIDA_BIN", &writer)
            .env("WRITER_STARTED", &started)
            .output()
            .unwrap();
        good(&replay);
        assert_eq!(replay.stdout, expected);
        assert!(private
            .read(&format!("operation-{digest}.json"))
            .unwrap()
            .is_none());
    }
    assert!(!started.exists());
    assert_eq!(f.snapshot(), before_replay);
    let retry = [
        "intent",
        "process",
        &recover,
        "--action",
        "comment",
        "--target",
        destination,
    ];
    let before_unconfirmed = f.snapshot();
    bad(&f.run(&retry), "requires a marked inbox");
    assert_eq!(before_unconfirmed, f.snapshot());
    assert!(private
        .read(&format!("operation-{recover}.json"))
        .unwrap()
        .is_some());
    let backend = aida_core::GitBackend::new(&store_path).unwrap();
    aida_core::DatabaseBackend::update_atomically(&backend, |store| {
        store
            .get_requirement_unambiguous_mut(destination)
            .unwrap()
            .unwrap()
            .add_comment(aida_core::Comment::new(
                "fixture".into(),
                format!("confirmed\n\n[intake-op:{operation}]"),
            ));
    })
    .unwrap();
    let before = load()
        .get_requirement_unambiguous(destination)
        .unwrap()
        .unwrap()
        .comments
        .len();
    good(&f.run(&retry));
    assert_eq!(
        load()
            .get_requirement_unambiguous(destination)
            .unwrap()
            .unwrap()
            .comments
            .len(),
        before
    );
    assert!(private
        .read(&format!("operation-{recover}.json"))
        .unwrap()
        .is_none());

    // Crash after a successful receipt push, before journal cleanup. Reinstall
    // the same durable journal: retry verifies evidence and removes it.
    // trace:TASK-3096 | ai:codex
    let recovered_journal = json!({"version":1,"checksum":recover,"action":"comment","target":destination,"operation":operation,"store":store_path.canonicalize().unwrap()});
    private
        .write(
            &format!("operation-{recover}.json"),
            &serde_json::to_vec(&recovered_journal).unwrap(),
        )
        .unwrap();
    good(&f.run(&retry));
    assert!(private
        .read(&format!("operation-{recover}.json"))
        .unwrap()
        .is_none());
    assert_eq!(
        load()
            .get_requirement_unambiguous(destination)
            .unwrap()
            .unwrap()
            .comments
            .len(),
        before
    );

    private.write("profile.json", &current_profile).unwrap();

    // Another clone won receipt publication after our separate create write.
    // Retrying must identify the orphan instead of silently returning its receipt.
    let duplicate = work.note("Concurrent duplicate create");
    good(&work.publish());
    good(&f.run(&["intent", "process", &duplicate, "--action", "create"]));
    let out = f.run(&[
        "add",
        "--title=Orphaned local duplicate",
        "--type",
        "task",
        "--status",
        "draft",
        "--tags",
        &format!("intake-op:{operation}"),
    ]);
    good(&out);
    let duplicate_spec = load()
        .requirements
        .into_iter()
        .find(|r| r.title == "Orphaned local duplicate")
        .unwrap();
    let duplicate_journal = json!({"version":1,"checksum":duplicate,"action":"create","target":null,"operation":operation,"store":store_path.canonicalize().unwrap()});
    private
        .write(
            &format!("operation-{duplicate}.json"),
            &serde_json::to_vec(&duplicate_journal).unwrap(),
        )
        .unwrap();
    let out = f.run(&["intent", "process", &duplicate, "--action", "create"]);
    bad(&out, "Orphaned duplicate spec write");
    bad(&out, &duplicate_spec.friendly_id());
    assert!(private
        .read(&format!("operation-{duplicate}.json"))
        .unwrap()
        .is_some());
    let count = load().requirements.len();

    // Crash-before-write: --reconcile drops a journal whose write a complete
    // scan cannot find, and writes nothing.
    let ambiguous = work.note("Ambiguous operation");
    good(&work.publish());
    let journal = json!({"version":1,"checksum":ambiguous,"action":"create","target":null,"operation":uuid::Uuid::new_v4().to_string(),"store":store_path.canonicalize().unwrap()});
    let name = format!("operation-{ambiguous}.json");
    private
        .write(&name, &serde_json::to_vec(&journal).unwrap())
        .unwrap();
    let reconcile = [
        "intent",
        "process",
        &ambiguous,
        "--action",
        "pending",
        "--reconcile",
    ];
    good(&f.run(&reconcile));
    assert!(private.read(&name).unwrap().is_none());
    assert_eq!(load().requirements.len(), count);
}

// A busy store stops the first run with the journal kept and refuses while the
// store cannot be scanned; once it is free, the plain re-run replays the SAME
// operation and finishes with one spec. trace:BUG-2881 | ai:claude
#[test]
fn bug_2881_rerun_after_busy_store_replays_the_same_operation_once() {
    let (f, checksum) = busy_fixture("Busy store retry");
    let store = aida_core::store_locate::detect_distributed_store_from(&f.root).unwrap();
    let args = ["intent", "process", &checksum, "--action", "create"];
    let hold = aida_core::db::hold_store_write(&store).unwrap();
    // T1: the writer cannot take the store lock in time.
    let first = f
        .cmd(&args)
        .env("AIDA_STORE_LOCK_TIMEOUT_SECS", "1")
        .output()
        .unwrap();
    bad(&first, "nothing was written");
    bad(&first, "again is safe");
    let text = String::from_utf8_lossy(&first.stderr);
    assert!(!text.contains("may have written"), "{text}");
    let operation = journal_operation(&f, &checksum);
    // T3: the store cannot be scanned on the re-run: refused, journal kept.
    let refused = f.run(&args);
    bad(&refused, "Cannot verify the prior write");
    bad(&refused, "--reconcile");
    assert_eq!(journal_operation(&f, &checksum), operation);
    drop(hold);
    good(&f.run(&args));
    assert_single_receipted_spec(&f, &checksum, "Busy store retry", &operation);
}

// T2: a write whose result the parent never read, or that a replay made, is
// found by its marker and never repeated. trace:BUG-2881 | ai:claude
#[test]
fn bug_2881_rerun_finds_an_unread_write_and_creates_no_second_spec() {
    use std::os::unix::fs::PermissionsExt;
    let script = |f: &Fixture, body: &str| {
        let path = f._temp.path().join("writer");
        fs::write(&path, format!("#!/bin/sh\nunset AIDA_BIN\n{body}\n")).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o700)).unwrap();
        path
    };
    for (title, first, replay) in [
        // The child wrote, then the parent was killed before reading it.
        (
            "Unread write",
            "\"$REAL_AIDA\" \"$@\"; kill -KILL $PPID",
            None,
        ),
        // Nothing written; the replay's child writes and is then killed, so
        // only the search after the child can report the spec.
        (
            "Replayed write",
            "kill -KILL $$",
            Some("\"$REAL_AIDA\" \"$@\" && kill -KILL $$"),
        ),
    ] {
        let (f, checksum) = busy_fixture(title);
        let args = ["intent", "process", &checksum, "--action", "create"];
        let run = |body: &str| {
            let writer = script(&f, body);
            let cmd = &mut f.cmd(&args);
            cmd.env("AIDA_BIN", writer)
                .env("REAL_AIDA", env!("CARGO_BIN_EXE_aida"));
            cmd.output().unwrap()
        };
        assert!(!run(first).status.success());
        let operation = journal_operation(&f, &checksum);
        good(&replay.map_or_else(|| f.run(&args), run));
        assert_single_receipted_spec(&f, &checksum, title, &operation);
    }
}

fn busy_fixture(title: &str) -> (Fixture, String) {
    let f = Fixture::new();
    let remote = remote(&f._temp);
    let work = Fixture::new();
    good(&enroll_writer(&work, &remote, false));
    f.git(&["branch", "-D", "aida-store"]);
    let init = "init --no-skills --no-hooks --no-agent-config --no-roles";
    good(&f.run(&init.split_whitespace().collect::<Vec<_>>()));
    good(&enroll_with_inbox(&f, &remote, true, true));
    let checksum = work.note(title);
    good(&work.publish());
    (f, checksum)
}

// trace:BUG-2881 | ai:codex
#[test]
fn bug_2881_leftover_intake_git_lock_names_safe_recovery() {
    let (f, checksum) = busy_fixture("Recover a locked intake");
    let lock = f.intake().canonicalize().unwrap().join(".git/index.lock");
    let original = b"leftover index lock";
    fs::write(&lock, original).unwrap();
    let args = ["intent", "process", &checksum, "--action", "dismiss"];
    let refused = f.run(&args);
    bad(&refused, &format!("rm -- '{}'", lock.display()));
    bad(&refused, "left over or still in use");
    bad(
        &refused,
        "only when no Git process is still working in the intake",
    );
    bad(&refused, "run the same aida command again");
    assert_eq!(fs::read(&lock).unwrap(), original);

    fs::remove_file(&lock).unwrap();
    good(&f.run(&args));
    assert_one_receipt(&f, &checksum);
}

fn assert_one_receipt(f: &Fixture, checksum: &str) {
    let branch = format!("refs/heads/aida-feedback-receipts-{PROCESSOR}");
    assert_eq!(
        git(
            &f._temp.path().join("remote.git"),
            &["ls-tree", "-r", "--name-only", &branch, "--", "receipts"]
        ),
        format!("receipts/{checksum}.json")
    );
}

#[cfg(unix)]
#[test]
fn bug_2881_git_lock_recovers_interrupted_ref_deletion_in_one_command() {
    let (f, checksum) = busy_fixture("Recover interrupted ref deletion");
    good(&f.run(&["intent", "pull"]));
    let worktree = f.intake();
    let producer = format!("refs/heads/aida-feedback-{PRODUCER}");
    git(
        &worktree,
        &["update-ref", "refs/intake/incoming", &producer],
    );
    git(&worktree, &["pack-refs", "--all"]);
    let git_dir = worktree.join(".git");
    fs::create_dir_all(git_dir.join("refs/intake")).unwrap();
    for name in [
        "refs/intake/incoming.lock",
        "packed-refs.lock",
        "packed-refs.new",
    ] {
        fs::write(git_dir.join(name), b"leftover").unwrap();
    }
    let args = ["intent", "process", &checksum, "--action", "dismiss"];
    let refused = f.run(&args);
    bad(&refused, "rm --");
    let stderr = String::from_utf8_lossy(&refused.stderr);
    let commands: Vec<_> = stderr
        .lines()
        .filter(|line| line.starts_with("  rm -- "))
        .collect();
    assert_eq!(commands.len(), 1, "{stderr}");
    assert!(Command::new("sh")
        .args(["-c", commands[0]])
        .status()
        .unwrap()
        .success());
    good(&f.run(&args));
    assert_one_receipt(&f, &checksum);
}

fn journal_operation(f: &Fixture, checksum: &str) -> String {
    let path = f
        .root
        .join(format!(".git/aida-intake/operation-{checksum}.json"));
    let journal: Value = serde_json::from_slice(&fs::read(path).unwrap()).unwrap();
    journal["operation"].as_str().unwrap().to_owned()
}

fn assert_single_receipted_spec(f: &Fixture, checksum: &str, title: &str, operation: &str) {
    let path = aida_core::store_locate::detect_distributed_store_from(&f.root).unwrap();
    let backend = aida_core::GitBackend::new(&path).unwrap();
    let store = aida_core::DatabaseBackend::load(&backend).unwrap();
    let specs: Vec<_> = store
        .requirements
        .iter()
        .filter(|r| r.title == title)
        .collect();
    assert_eq!(specs.len(), 1, "exactly one spec for {title}");
    assert!(specs[0].tags.contains(&format!("intake-op:{operation}")));
    let receipt = fs::read(f.intake().join(format!("receipts/{checksum}.json"))).unwrap();
    let receipt: Value = serde_json::from_slice(&receipt).unwrap();
    assert_eq!(receipt["operation"], operation);
    assert_eq!(receipt["destination"], specs[0].id.to_string());
    let journal = format!(".git/aida-intake/operation-{checksum}.json");
    assert!(!f.root.join(journal).exists());
}

#[test]
fn linked_product_worktrees_share_only_intake_state_and_preserve_both_indexes() {
    let temp = tempfile::tempdir().unwrap();
    let remote = remote(&temp);
    let f = Fixture::new();
    f.enroll(&remote);
    f.note("linked worktree");
    let sibling = f._temp.path().join("sibling");
    f.git(&[
        "worktree",
        "add",
        "--detach",
        sibling.to_str().unwrap(),
        "HEAD",
    ]);
    let before = f.snapshot();
    let sibling_index_path = f.root.join(".git/worktrees/sibling/index");
    let sibling_index = fs::read(&sibling_index_path).unwrap();
    good(
        &f.cmd(&[
            "intent",
            "publish",
            "--file",
            f.root.join("envelope.json").to_str().unwrap(),
            "--reviewed",
        ])
        .current_dir(&sibling)
        .output()
        .unwrap(),
    );
    good(
        &f.cmd(&["intent", "list", "--json"])
            .current_dir(&sibling)
            .output()
            .unwrap(),
    );
    assert_eq!(f.snapshot(), before);
    assert_eq!(fs::read(sibling_index_path).unwrap(), sibling_index);
    assert!(!sibling.join(".git/aida-intake").exists());
}

#[test]
fn hostile_file_modes_and_orphan_receipts_are_not_accepted() {
    for attack in ["symlink", "executable", "receipt", "receipt-unknown"] {
        let temp = tempfile::tempdir().unwrap();
        let remote = remote(&temp);
        let sender = Fixture::new();
        let receiver = Fixture::new();
        sender.enroll(&remote);
        receiver.enroll(&remote);
        let checksum = sender.note("safe");
        good(&sender.publish());
        good(&receiver.run(&["intent", "pull"]));
        let accepted = git(&receiver.intake(), &["rev-parse", "HEAD"]);
        let path = sender
            .intake()
            .join(format!("observations/{checksum}.json"));
        match attack {
            "symlink" => {
                fs::remove_file(&path).unwrap();
                std::os::unix::fs::symlink("/etc/passwd", &path).unwrap();
            }
            "executable" => {
                use std::os::unix::fs::PermissionsExt;
                fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
            }
            "receipt" | "receipt-unknown" => {
                fs::create_dir_all(sender.intake().join("receipts")).unwrap();
                let fake = if attack == "receipt" {
                    "0".repeat(64)
                } else {
                    checksum.clone()
                };
                let mut receipt = json!({"version":1,"checksum":fake,"action":"dismiss","operation":uuid::Uuid::new_v4().to_string()});
                if attack == "receipt-unknown" {
                    receipt["SECRET-RECEIPT-KEY"] = json!("sensitive");
                }
                fs::write(
                    sender.intake().join(format!("receipts/{fake}.json")),
                    serde_json::to_vec(&receipt).unwrap(),
                )
                .unwrap();
            }
            _ => unreachable!(),
        }
        git(&sender.intake(), &["add", "."]);
        git(
            &sender.intake(),
            &["commit", "-qm", "Record reviewed intake data"],
        );
        git(
            &sender.intake(),
            &[
                "push",
                remote.to_str().unwrap(),
                "HEAD:refs/heads/aida-intent",
            ],
        );
        let refused = receiver.run(&["intent", "pull"]);
        assert!(!String::from_utf8_lossy(&refused.stderr).contains("SECRET-RECEIPT-KEY"));
        bad(
            &refused,
            if attack == "receipt" {
                "Receipt without observation"
            } else if attack == "receipt-unknown" {
                "Invalid intake receipt schema or JSON"
            } else {
                "ordinary non-executable"
            },
        );
        assert_eq!(accepted, git(&receiver.intake(), &["rev-parse", "HEAD"]));
    }
}

#[test]
fn intake_human_and_json_renderings_are_distinct() {
    let temp = tempfile::tempdir().unwrap();
    let remote = remote(&temp);
    let f = Fixture::new();
    f.enroll(&remote);
    let enrolled = f.run(&[
        "intent",
        "enroll",
        "--remote",
        remote.to_str().unwrap(),
        "--reviewed",
        "--json",
    ]);
    good(&enrolled);
    assert_eq!(
        serde_json::from_slice::<Value>(&enrolled.stdout).unwrap()["enrolled"],
        true
    );
    let checksum = f.note("Title with spaces");
    let published = f.publish();
    good(&published);
    assert!(String::from_utf8_lossy(&published.stdout).starts_with("Published "));
    let published = f.run(&["intent", "publish", "--json"]);
    good(&published);
    let result: Value = serde_json::from_slice(&published.stdout).unwrap();
    assert_eq!(result["published"], false);
    assert_eq!(result["sent"], 0);
    let pulled = f.run(&["intent", "pull"]);
    good(&pulled);
    assert!(String::from_utf8_lossy(&pulled.stdout).starts_with("Pulled "));
    let pulled = f.run(&["--format", "json", "intent", "pull"]);
    good(&pulled);
    assert_eq!(
        serde_json::from_slice::<Value>(&pulled.stdout).unwrap()["pulled"],
        true
    );
    let listed = f.run(&["--format", "human", "intent", "list"]);
    good(&listed);
    assert!(String::from_utf8_lossy(&listed.stdout).ends_with("pending Title with spaces\n"));
    let pending = f.run(&[
        "intent", "process", &checksum, "--action", "pending", "--json",
    ]);
    good(&pending);
    assert_eq!(
        serde_json::from_slice::<Value>(&pending.stdout).unwrap()["state"],
        "pending"
    );
    let dismissed = f.run(&["intent", "process", &checksum, "--action", "dismiss"]);
    good(&dismissed);
    assert_eq!(
        String::from_utf8_lossy(&dismissed.stdout),
        format!("{checksum} dismiss\n")
    );
}

// trace:STORY-2480 | ai:codex
#[test]
fn validated_checkpoint_skips_old_trees_but_checks_new_intermediate_commits() {
    let temp = tempfile::tempdir().unwrap();
    let remote = remote(&temp);
    let sender = Fixture::new();
    let receiver = Fixture::new();
    sender.enroll(&remote);
    receiver.enroll(&remote);
    sender.note("first");
    good(&sender.publish());
    sender.note("second");
    good(&sender.publish());
    good(&receiver.run(&["intent", "pull"]));
    let old = git(&receiver.intake(), &["rev-parse", "HEAD"]);
    let checkpoint = receiver.root.join(".git/aida-intake/validated-tip");
    let cached = fs::read_to_string(&checkpoint).unwrap();
    assert_eq!(serde_json::from_str::<Value>(&cached).unwrap()["tip"], old);
    // Removing an old object proves a second command uses the validated prefix.
    // The tip's live blobs still get validated, so a missing live blob refuses.
    let root_commit = git(&receiver.intake(), &["rev-list", "--max-parents=0", "HEAD"]);
    let root_tree = git(
        &receiver.intake(),
        &["rev-parse", &format!("{root_commit}^{{tree}}")],
    );
    let object = receiver
        .intake()
        .join(".git/objects")
        .join(&root_tree[..2])
        .join(&root_tree[2..]);
    let saved = fs::read(&object).unwrap();
    fs::remove_file(&object).unwrap();
    good(&receiver.run(&["intent", "list", "--json"]));
    sender.note("third, after receiver checkpoint");
    good(&sender.publish());
    good(&receiver.run(&["intent", "pull"]));
    let old = git(&receiver.intake(), &["rev-parse", "HEAD"]);
    let cached = fs::read_to_string(&checkpoint).unwrap();
    assert_eq!(serde_json::from_str::<Value>(&cached).unwrap()["tip"], old);
    let mut stale: Value = serde_json::from_str(&cached).unwrap();
    stale["validator"] = Value::String("stale-validator".to_owned());
    fs::write(&checkpoint, serde_json::to_vec(&stale).unwrap()).unwrap();
    bad(
        &receiver.run(&["intent", "list", "--json"]),
        "Git operation refused",
    );
    fs::write(object, saved).unwrap();
    good(&receiver.run(&["intent", "list", "--json"]));
    assert_eq!(fs::read_to_string(&checkpoint).unwrap(), cached);
    // The checkpoint cannot hide a hostile addition and removal after its tip.
    fs::write(sender.intake().join("leak.txt"), "private").unwrap();
    git(&sender.intake(), &["add", "."]);
    git(
        &sender.intake(),
        &["commit", "-qm", "Record reviewed intake data"],
    );
    git(&sender.intake(), &["rm", "-q", "leak.txt"]);
    git(
        &sender.intake(),
        &["commit", "-qm", "Record reviewed intake data"],
    );
    git(
        &sender.intake(),
        &[
            "push",
            remote.to_str().unwrap(),
            "HEAD:refs/heads/aida-intent",
        ],
    );
    bad(&receiver.run(&["intent", "pull"]), "Unexpected intake path");
    assert_eq!(fs::read_to_string(checkpoint).unwrap(), cached);
    assert_eq!(git(&receiver.intake(), &["rev-parse", "HEAD"]), old);
}

#[test]
fn writer_refusal_is_diagnostic_and_successful_retry_does_not_duplicate() {
    let temp = tempfile::tempdir().unwrap();
    let remote = remote(&temp);
    let f = Fixture::new();
    let work = Fixture::new();
    good(&enroll_writer(&work, &remote, false));
    f.git(&["branch", "-D", "aida-store"]);
    good(&f.run(&[
        "init",
        "--no-skills",
        "--no-hooks",
        "--no-agent-config",
        "--no-roles",
    ]));
    good(&enroll_with_inbox(&f, &remote, true, true));
    let refused = work.note("Retry after a refused writer");
    good(&work.publish());
    // A definite ordinary-writer policy refusal; local intake reads stay available.
    let common = aida_core::transport_policy::Private::open(&f.root.join(".git")).unwrap();
    common.write("aida-transport.json", b"{}").unwrap();
    let failure = f.run(&["intent", "process", &refused, "--action", "create"]);
    bad(&failure, "retry is available");
    assert!(
        String::from_utf8_lossy(&failure.stderr).contains("transport profile"),
        "writer stderr must survive: {}",
        String::from_utf8_lossy(&failure.stderr)
    );
    assert!(!f
        .root
        .join(format!(".git/aida-intake/operation-{refused}.json"))
        .exists());
    common.remove("aida-transport.json").unwrap();
    good(&f.run(&["intent", "process", &refused, "--action", "create"]));
    let out = f.run(&["intent", "list", "--all", "--json"]);
    good(&out);
    let rows = &serde_json::from_slice::<Value>(&out.stdout).unwrap()["messages"];
    let destination = rows[0]["receipt"]["destination"].as_str().unwrap();
    assert!(destination.starts_with("TASK-"));
    let store_path = aida_core::store_locate::detect_distributed_store_from(&f.root).unwrap();
    let backend = aida_core::GitBackend::new(&store_path).unwrap();
    let store = aida_core::DatabaseBackend::load(&backend).unwrap();
    assert_eq!(
        store
            .requirements
            .iter()
            .filter(|r| r.title == "Retry after a refused writer")
            .count(),
        1
    );
}

// trace:BUG-dba5aefa4a8f4b11ae8f4609ac7dd19a-014 | ai:codex
fn writer_recovery(script: &str, spawn_failure: bool) {
    use std::os::unix::fs::PermissionsExt;
    let f = Fixture::new();
    let remote = remote(&f._temp);
    let work = Fixture::new();
    good(&enroll_writer(&work, &remote, false));
    f.git(&["branch", "-D", "aida-store"]);
    let init = "init --no-skills --no-hooks --no-agent-config --no-roles";
    good(&f.run(&init.split_whitespace().collect::<Vec<_>>()));
    good(&enroll_with_inbox(&f, &remote, true, true));
    let checksum = work.note("Writer recovery");
    good(&work.publish());
    let writer = f._temp.path().join("writer");
    fs::write(&writer, script).unwrap();
    fs::set_permissions(&writer, fs::Permissions::from_mode(0o700)).unwrap();
    let args = ["intent", "process", &checksum, "--action", "create"];
    let output = f
        .cmd(&args)
        .env("AIDA_BIN", writer)
        .env("REAL_AIDA", env!("CARGO_BIN_EXE_aida"))
        .output()
        .unwrap();
    if spawn_failure {
        let diagnostic = "retry is available: Transport Git process unavailable";
        bad(&output, diagnostic);
        good(&f.run(&args));
    } else {
        good(&output);
    }
    let receipt = format!("receipts/{checksum}.json");
    assert!(f.intake().join(receipt).is_file());
    let path = aida_core::store_locate::detect_distributed_store_from(&f.root).unwrap();
    let backend = aida_core::GitBackend::new(&path).unwrap();
    let store = aida_core::DatabaseBackend::load(&backend).unwrap();
    let created = store
        .requirements
        .iter()
        .filter(|r| r.title == "Writer recovery");
    assert_eq!(created.count(), 1);
}

#[test]
fn writer_spawn_failure_allows_normal_retry() {
    writer_recovery("#!/nonexistent-intake-fixture-interpreter\n", true);
}

#[test]
fn signalled_writer_with_evidence_publishes_receipt() {
    let script = "#!/bin/sh\nunset AIDA_BIN\n\"$REAL_AIDA\" \"$@\" && kill -KILL $$\n";
    writer_recovery(script, false);
}

// trace:BUG-dba5aefa4a8f4b11ae8f4609ac7dd19a-014 | ai:codex
#[test]
fn intake_reconcile_refuses_orphaned_create_and_comment_writers() {
    use std::os::unix::fs::{symlink, PermissionsExt};
    let env = aida_core::exec_context::Environment::capture();
    if env.get("INTAKE_SUBREAPER").is_none() {
        let output = Command::new("timeout")
            .arg("180")
            .arg(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "intake_reconcile_refuses_orphaned_create_and_comment_writers",
            ])
            .env("INTAKE_SUBREAPER", "1")
            .output()
            .unwrap();
        good(&output);
        return;
    }
    assert_eq!(
        unsafe { libc::prctl(libc::PR_SET_CHILD_SUBREAPER, 1, 0, 0, 0) },
        0
    );
    let temp = tempfile::tempdir().unwrap();
    let f = Fixture::new();
    let remote = remote(&temp);
    let work = Fixture::new();
    good(&enroll_writer(&work, &remote, false));
    f.git(&["branch", "-D", "aida-store"]);
    good(&f.run(&[
        "init",
        "--no-skills",
        "--no-hooks",
        "--no-agent-config",
        "--no-roles",
    ]));
    good(&enroll_with_inbox(&f, &remote, true, true));
    let store_path = aida_core::store_locate::detect_distributed_store_from(&f.root).unwrap();
    let backend = aida_core::GitBackend::new(&store_path).unwrap();
    let load = || aida_core::DatabaseBackend::load(&backend).unwrap();
    let fifo = |path: &Path| {
        assert!(Command::new("mkfifo").arg(path).status().unwrap().success());
    };
    let ready = temp.path().join("ready");
    let release = temp.path().join("release");
    fifo(&ready);
    fifo(&release);
    let writer = temp.path().join("writer");
    fs::write(
        &writer,
        r#"#!/bin/sh
unset AIDA_BIN
case "$1" in add|comment) ;; *) exec "$REAL_AIDA" "$@" ;; esac
cat > "$INTAKE_BARRIER/body" || exit "$?"
exec < "$INTAKE_BARRIER/body" > "$INTAKE_BARRIER/writer.log" 2>&1
if [ "$INTAKE_CASE" = after ]; then "$REAL_AIDA" "$@" || exit "$?"; fi
printf '%s\n' "$$" > "$INTAKE_BARRIER/ready"
cat "$INTAKE_BARRIER/release" >/dev/null
case "$INTAKE_CASE" in after) exit 0 ;; dead) kill -KILL "$$" ;; esac
exec "$REAL_AIDA" "$@"
"#,
    )
    .unwrap();
    fs::set_permissions(&writer, fs::Permissions::from_mode(0o700)).unwrap();
    let pending = work.note("different message");
    good(&work.publish());
    let mut target = String::new();
    for case in ["create", "comment", "after", "dead", "concurrent"] {
        let action = if case == "comment" {
            "comment"
        } else {
            "create"
        };
        let checksum = work.note(case);
        good(&work.publish());
        let mut args = vec!["intent", "process", &checksum, "--action", action];
        if action == "comment" {
            args.extend(["--target", &target]);
        }
        let private = f.root.join(".git/aida-intake");
        let journal = private.join(format!("operation-{checksum}.json"));
        let receipt = f.intake().join(format!("receipts/{checksum}.json"));
        let mut parent = f
            .cmd(&args)
            .env("AIDA_BIN", &writer)
            .env("REAL_AIDA", env!("CARGO_BIN_EXE_aida"))
            .env("INTAKE_BARRIER", temp.path())
            .env("INTAKE_CASE", case)
            .spawn()
            .unwrap();
        let pid: i32 = fs::read_to_string(&ready).unwrap().trim().parse().unwrap();
        let before = fs::read(&journal).unwrap();
        assert!(!receipt.exists());
        if case != "concurrent" {
            parent.kill().unwrap();
            parent.wait().unwrap();
            args.push("--reconcile");
        }
        let refused = f.run(&args);
        let unchanged =
            fs::read(&journal).ok().as_deref() == Some(before.as_slice()) && !receipt.exists();
        if case == "create" {
            good(&f.run(&["intent", "process", &pending, "--action", "pending"]));
        }
        fs::write(&release, b"").unwrap();
        if case == "concurrent" {
            assert!(parent.wait().unwrap().success());
        } else {
            let mut status = 0;
            assert_eq!(unsafe { libc::waitpid(pid, &mut status, 0) }, pid);
            let log = fs::read_to_string(temp.path().join("writer.log")).unwrap();
            let expected = if case == "dead" { libc::SIGKILL } else { 0 };
            assert_eq!(status, expected, "{case}: {log}");
        }
        if case == "dead" {
            let lock = private.join(format!("operation-{checksum}.lock"));
            assert!(!load().requirements.iter().any(|r| r.title == case));
            fs::remove_file(&lock).unwrap();
            for kind in ["symlink", "fifo", "directory", "unreadable"] {
                match kind {
                    "symlink" => symlink(&journal, &lock).unwrap(),
                    "fifo" => fifo(&lock),
                    "directory" => fs::create_dir(&lock).unwrap(),
                    _ => {
                        fs::write(&lock, b"").unwrap();
                        fs::set_permissions(&lock, fs::Permissions::from_mode(0)).unwrap();
                    }
                }
                bad(&f.run(&args), "Transport private file");
                assert_eq!(fs::read(&journal).unwrap(), before);
                assert!(!receipt.exists());
                if kind == "directory" {
                    fs::remove_dir(&lock).unwrap();
                } else {
                    fs::remove_file(&lock).unwrap();
                }
            }
        }
        good(&f.run(&args));
        let store = load();
        let title = if action == "comment" { "create" } else { case };
        let created: Vec<_> = store
            .requirements
            .iter()
            .filter(|r| r.title == title)
            .collect();
        assert_eq!(created.len(), 1, "{case}");
        if case == "create" {
            target = created[0].id.to_string();
        }
        if action == "comment" {
            assert_eq!(
                created[0]
                    .comments
                    .iter()
                    .filter(|c| c.content.contains("[intake-op:"))
                    .count(),
                1
            );
        }
        assert!(receipt.exists() && !journal.exists());
        bad(
            &refused,
            "An earlier run for this message may still be writing",
        );
        assert!(unchanged, "{case}");
    }
}

#[test]
fn escaped_nul_spawn_failure_leaves_pending_and_dismiss_available() {
    let temp = tempfile::tempdir().unwrap();
    let remote = remote(&temp);
    let f = Fixture::new();
    let work = Fixture::new();
    good(&enroll_writer(&work, &remote, false));
    f.git(&["branch", "-D", "aida-store"]);
    good(&f.run(&[
        "init",
        "--no-skills",
        "--no-hooks",
        "--no-agent-config",
        "--no-roles",
    ]));
    good(&enroll_with_inbox(&f, &remote, true, true));
    // A valid escaped NUL is data in an envelope, but cannot be an argv value.
    // A spawn failure must leave pending/dismiss and subsequent work usable.
    let nul = "34663d4588bf11840f31087f115be131de11a7a27dfdf71e8de08ce456a748ce";
    let wire = json!({"version":1,"kind":"observation","category":"observation","title":"NUL\0title","body":"body","checksum":nul});
    fs::write(
        work.root.join("envelope.json"),
        serde_json::to_vec(&wire).unwrap(),
    )
    .unwrap();
    good(&work.publish());
    bad(
        &f.run(&["intent", "process", nul, "--action", "create"]),
        "retry is available",
    );
    assert!(!f
        .root
        .join(format!(".git/aida-intake/operation-{nul}.json"))
        .exists());
    good(&f.run(&["intent", "process", nul, "--action", "pending"]));
    good(&f.run(&["intent", "process", nul, "--action", "dismiss"]));
}

// trace:TASK-3096 | ai:codex
#[test]
fn https_userinfo_refuses_before_persistence_and_ssh_is_supported() {
    // trace:TASK-3839 | ai:codex
    let credential_remote = |userinfo: &str| format!("https://{userinfo}@example.org/intake.git");
    for userinfo in ["token", "user:token"] {
        let remote = credential_remote(userinfo);
        let f = Fixture::new();
        let out = f.run(&["intent", "enroll", "--remote", &remote, "--reviewed"]);
        bad(&out, "HTTPS userinfo is refused");
        assert!(!f.root.join(".git/aida-intake/profile.json").exists());
        assert!(!String::from_utf8_lossy(&out.stderr).contains("token@"));
    }
    for remote in [
        "https://example.org/public.git",
        "ssh://git@example.org/private.git",
    ] {
        let f = Fixture::new();
        good(&f.run(&["intent", "enroll", "--remote", remote, "--reviewed"]));
    }
    // A previously persisted credential-bearing profile must also refuse.
    let f = Fixture::new();
    let temp = tempfile::tempdir().unwrap();
    f.enroll(&remote(&temp));
    let private =
        aida_core::transport_policy::Private::open(&f.root.join(".git/aida-intake")).unwrap();
    private
        .write(
            "profile.json",
            &serde_json::to_vec(
                &json!({"version":1,"remote":credential_remote("token"),"deny_patterns":[]}),
            )
            .unwrap(),
        )
        .unwrap();
    bad(&f.run(&["intent", "list"]), "HTTPS userinfo is refused");
}

// trace:TASK-3096 | ai:codex
#[test]
fn push_hook_refusal_reports_diagnostic_once_and_keeps_accepted_checkpoint() {
    use std::os::unix::fs::PermissionsExt;
    let temp = tempfile::tempdir().unwrap();
    let remote = remote(&temp);
    let f = Fixture::new();
    f.enroll(&remote);
    f.note("accepted");
    good(&f.publish());
    let checkpoint = f.root.join(".git/aida-intake/validated-tip");
    let accepted = fs::read(&checkpoint).unwrap();
    let tip = git(&f.intake(), &["rev-parse", "HEAD"]);
    let hook = remote.join("hooks/pre-receive");
    fs::write(&hook, "#!/bin/sh\necho attempted >> push-attempts\necho 'fixture policy denied this push' >&2\nexit 1\n").unwrap();
    fs::set_permissions(hook, fs::Permissions::from_mode(0o700)).unwrap();
    f.note("refused candidate");
    let out = f.publish();
    bad(&out, "fixture policy denied this push");
    assert!(!String::from_utf8_lossy(&out.stderr).contains("lost the race"));
    assert_eq!(
        fs::read_to_string(remote.join("push-attempts"))
            .unwrap()
            .lines()
            .count(),
        1
    );
    assert_eq!(git(&f.intake(), &["rev-parse", "HEAD"]), tip);
    assert_eq!(fs::read(&checkpoint).unwrap(), accepted);
}

// trace:BUG-2883.ac7bc4c4 | ai:codex
#[test]
fn bug_2883_publish_reports_what_was_sent() {
    let temp = tempfile::tempdir().unwrap();
    let remote = remote(&temp);
    let f = Fixture::new();
    f.enroll(&remote);
    f.note("Accepted record");
    let args = [
        "intent",
        "publish",
        "--file",
        "envelope.json",
        "--reviewed",
        "--json",
    ];
    let first = f.run(&args);
    good(&first);
    let first: Value = serde_json::from_slice(&first.stdout).unwrap();
    assert_eq!(first["published"], true);
    assert_eq!(first["sent"], 1);
    assert!(first.get("already_published").is_none());

    let duplicate = f.run(&args);
    good(&duplicate);
    let duplicate: Value = serde_json::from_slice(&duplicate.stdout).unwrap();
    assert_eq!(duplicate["published"], false);
    assert_eq!(duplicate["sent"], 0);
    assert_eq!(duplicate["already_published"], true);
}

// trace:BUG-2883.ac46b30e | ai:codex
#[test]
fn bug_2883_refused_push_names_the_file_as_data() {
    use std::os::unix::fs::PermissionsExt;
    let temp = tempfile::tempdir().unwrap();
    let remote = remote(&temp);
    let f = Fixture::new();
    f.enroll(&remote);
    f.note("Accepted record");
    good(&f.publish());
    f.note("Retry this record");
    let hook = remote.join("hooks/pre-receive");
    fs::write(&hook, "#!/bin/sh\nexit 1\n").unwrap();
    fs::set_permissions(&hook, fs::Permissions::from_mode(0o700)).unwrap();

    let file = "a $HOME `id`.json";
    fs::rename(f.root.join("envelope.json"), f.root.join(file)).unwrap();
    let args = ["intent", "publish", "--file", file, "--reviewed", "--json"];
    let refused = f.run(&args);
    bad(&refused, "Intake push refused:");
    bad(&refused, "is not saved here");
    let stderr = String::from_utf8_lossy(&refused.stderr);
    assert!(
        stderr.lines().any(|line| line == format!("File: {file}")),
        "{stderr}"
    );
    assert!(
        !stderr
            .lines()
            .any(|line| (line.contains("aida ") || line.contains("--file")) && line.contains(file)),
        "{stderr}"
    );

    let control_file = "a\nsecond line.json";
    fs::copy(f.root.join(file), f.root.join(control_file)).unwrap();
    let control = f.run(&["intent", "publish", "--file", control_file, "--reviewed"]);
    bad(&control, r"File: a\nsecond line.json");
    assert!(!String::from_utf8_lossy(&control.stderr).contains(control_file));

    let bare = f.run(&["intent", "publish", "--json"]);
    good(&bare);
    let result: Value = serde_json::from_slice(&bare.stdout).unwrap();
    assert_eq!(result["published"], false);
    assert_eq!(result["sent"], 0);
    assert!(result.get("already_published").is_none());

    fs::remove_file(hook).unwrap();
    let retried = f.run(&args);
    good(&retried);
    let result: Value = serde_json::from_slice(&retried.stdout).unwrap();
    assert_eq!(result["published"], true);
    assert_eq!(result["sent"], 1);
}

// trace:TASK-3096 | ai:codex
#[test]
fn moved_remote_tip_retries_publication_after_an_actual_push_race() {
    use std::os::unix::fs::PermissionsExt;
    use std::process::Stdio;
    use std::time::{Duration, Instant};
    let temp = tempfile::tempdir().unwrap();
    let remote = remote(&temp);
    let first = Fixture::new();
    let second = Fixture::new();
    first.enroll(&remote);
    second.enroll(&remote);
    first.note("initial tip");
    good(&first.publish());
    // Pause only the first push after both candidates have synchronized. The
    // second publisher wins, making the first's ref update a real lost race.
    let hook = remote.join("hooks/pre-receive");
    fs::write(&hook, "#!/bin/sh\nif mkdir race-gate 2>/dev/null; then\n  i=0\n  while [ ! -f race-release ]; do\n    i=$((i + 1))\n    [ \"$i\" -le 100 ] || exit 1\n    sleep 0.1\n  done\nfi\n").unwrap();
    fs::set_permissions(hook, fs::Permissions::from_mode(0o700)).unwrap();
    first.note("first candidate loses push race");
    let child = first
        .cmd(&["intent", "publish", "--file", "envelope.json", "--reviewed"])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(10);
    while !remote.join("race-gate").exists() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(10));
    }
    let reached_hook = remote.join("race-gate").exists();
    second.note("second candidate wins push race");
    let winner = second.publish();
    fs::write(remote.join("race-release"), b"").unwrap();
    let retried = child.wait_with_output().unwrap();
    assert!(
        reached_hook,
        "first publisher never reached the receive hook"
    );
    good(&winner);
    good(&retried);
    good(&second.run(&["intent", "pull"]));
    assert_eq!(
        git(&first.intake(), &["rev-parse", "HEAD"]),
        git(&second.intake(), &["rev-parse", "HEAD"])
    );
    let out = first.run(&["intent", "list", "--json"]);
    good(&out);
    assert_eq!(
        serde_json::from_slice::<Value>(&out.stdout).unwrap()["messages"]
            .as_array()
            .unwrap()
            .len(),
        3
    );
}

// trace:TASK-3096 | ai:codex
#[test]
fn published_receipt_reconciles_a_crash_before_the_local_writer() {
    let temp = tempfile::tempdir().unwrap();
    let remote = remote(&temp);
    let f = Fixture::new();
    let other = Fixture::new();
    f.enroll(&remote);
    other.enroll(&remote);
    f.git(&["branch", "-D", "aida-store"]);
    good(&f.run(&[
        "init",
        "--no-skills",
        "--no-hooks",
        "--no-agent-config",
        "--no-roles",
    ]));
    let checksum = f.note("Crash before writer");
    good(&f.publish());
    let store_path = aida_core::store_locate::detect_distributed_store_from(&f.root).unwrap();
    let backend = aida_core::GitBackend::new(&store_path).unwrap();
    let before = aida_core::DatabaseBackend::load(&backend)
        .unwrap()
        .requirements
        .len();
    let private =
        aida_core::transport_policy::Private::open(&f.root.join(".git/aida-intake")).unwrap();
    let name = format!("operation-{checksum}.json");
    private.write(&name, &serde_json::to_vec(&json!({"version":1,"checksum":checksum,"action":"create","target":null,"operation":uuid::Uuid::new_v4().to_string(),"store":store_path.canonicalize().unwrap()})).unwrap()).unwrap();
    good(&other.run(&["intent", "process", &checksum, "--action", "dismiss"]));
    let retained = f.run(&["intent", "process", &checksum, "--action", "dismiss"]);
    bad(&retained, "journal retained");
    bad(&retained, "--reconcile");
    good(&f.run(&[
        "intent",
        "process",
        &checksum,
        "--action",
        "pending",
        "--reconcile",
    ]));
    assert!(private.read(&name).unwrap().is_none());
    good(&f.run(&["intent", "process", &checksum, "--action", "dismiss"]));
    assert_eq!(
        aida_core::DatabaseBackend::load(&backend)
            .unwrap()
            .requirements
            .len(),
        before
    );
}

// trace:TASK-3096 | ai:codex
#[test]
fn concurrent_comments_on_one_target_report_the_losing_operation() {
    use std::os::unix::fs::PermissionsExt;
    use std::process::Stdio;
    use std::time::{Duration, Instant};
    let temp = tempfile::tempdir().unwrap();
    let remote = remote(&temp);
    let a = Fixture::new();
    let b = Fixture::new();
    let work = Fixture::new();
    good(&enroll_writer(&work, &remote, false));
    for f in [&a, &b] {
        f.git(&["branch", "-D", "aida-store"]);
        good(&f.run(&[
            "init",
            "--no-skills",
            "--no-hooks",
            "--no-agent-config",
            "--no-roles",
        ]));
        good(&enroll_with_inbox(f, &remote, true, true));
    }
    good(&a.run(&[
        "add",
        "--title=Shared target",
        "--type",
        "task",
        "--status",
        "draft",
    ]));
    let a_path = aida_core::store_locate::detect_distributed_store_from(&a.root).unwrap();
    let a_backend = aida_core::GitBackend::new(&a_path).unwrap();
    let target_req = aida_core::DatabaseBackend::load(&a_backend)
        .unwrap()
        .requirements
        .into_iter()
        .find(|r| r.title == "Shared target")
        .unwrap();
    let target = target_req.id.to_string();
    let b_path = aida_core::store_locate::detect_distributed_store_from(&b.root).unwrap();
    let b_backend = aida_core::GitBackend::new(&b_path).unwrap();
    // Model two home clones with the same canonical target history. Importing
    // via Git preserves allocation provenance instead of minting a foreign ID.
    git(&b_path, &["fetch", a_path.to_str().unwrap(), "HEAD"]);
    git(&b_path, &["reset", "--hard", "FETCH_HEAD"]);
    let checksum = work.note("Concurrent comment");
    good(&work.publish());
    good(&b.run(&["intent", "pull"]));
    let hook = remote.join("hooks/pre-receive");
    fs::write(&hook, "#!/bin/sh\nif mkdir comment-first 2>/dev/null; then\n i=0\n while [ ! -f comment-release ]; do\n  i=$((i+1)); [ \"$i\" -le 200 ] || exit 1; sleep 0.1\n done\nfi\n").unwrap();
    fs::set_permissions(&hook, fs::Permissions::from_mode(0o700)).unwrap();
    let args = [
        "intent", "process", &checksum, "--action", "comment", "--target", &target,
    ];
    let first = a
        .cmd(&args)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(15);
    while !remote.join("comment-first").exists() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(10));
    }
    let reached_hook = remote.join("comment-first").exists();
    let second = b
        .cmd(&args)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(20);
    let second_wrote = loop {
        let store = aida_core::DatabaseBackend::load(&b_backend).unwrap();
        let wrote = store
            .get_requirement_unambiguous(&target)
            .unwrap()
            .unwrap()
            .comments
            .iter()
            .any(|c| c.content.contains("[intake-op:"));
        if wrote || Instant::now() >= deadline {
            break wrote;
        }
        std::thread::sleep(Duration::from_millis(10));
    };
    // Git can refuse the losing update before invoking pre-receive. Store
    // evidence is the barrier: both writers must commit before the first push
    // is released, without requiring the loser to reach a server-side hook.
    fs::write(remote.join("comment-release"), b"").unwrap();
    let first = first.wait_with_output().unwrap();
    let second = second.wait_with_output().unwrap();
    assert!(
        reached_hook && second_wrote,
        "both comments must precede receipt publication: {first:?} {second:?}"
    );
    assert_ne!(first.status.success(), second.status.success());
    let (winner, loser, loser_backend) = if first.status.success() {
        (&a, &b, &b_backend)
    } else {
        (&b, &a, &a_backend)
    };
    let receipt: Value = serde_json::from_slice(
        &fs::read(winner.intake().join(format!("receipts/{checksum}.json"))).unwrap(),
    )
    .unwrap();
    let name = format!("operation-{checksum}.json");
    let private =
        aida_core::transport_policy::Private::open(&loser.root.join(".git/aida-intake")).unwrap();
    let journal: Value = serde_json::from_slice(&private.read(&name).unwrap().unwrap()).unwrap();
    assert_ne!(receipt["operation"], journal["operation"]);
    bad(&loser.run(&args), "Orphaned duplicate spec write");
    bad(
        &loser.run(&[
            "intent",
            "process",
            &checksum,
            "--action",
            "comment",
            "--target",
            &target,
            "--reconcile",
        ]),
        "Orphaned duplicate spec write",
    );
    assert!(private.read(&name).unwrap().is_some());
    let store = aida_core::DatabaseBackend::load(loser_backend).unwrap();
    let comments = &store
        .get_requirement_unambiguous(&target)
        .unwrap()
        .unwrap()
        .comments;
    assert_eq!(
        comments
            .iter()
            .filter(|c| c.content.contains("[intake-op:"))
            .count(),
        1
    );
    good(&winner.run(&args));
}

// trace:TASK-3096 | ai:codex
#[test]
fn sync_failures_preserve_git_stderr_and_local_ahead_push_keeps_policy_error() {
    use std::os::unix::fs::PermissionsExt;
    let temp = tempfile::tempdir().unwrap();
    let unavailable = temp.path().join("missing.git");
    let f = Fixture::new();
    f.enroll(&unavailable);
    let out = f.run(&["intent", "pull"]);
    bad(&out, "Intake Git operation refused (ls-remote)");
    bad(&out, "does not appear to be a git repository");
    let remote = remote(&temp);
    let f = Fixture::new();
    f.enroll(&remote);
    f.note("Initial");
    good(&f.publish());
    let shim = temp.path().join("shim");
    fs::create_dir(&shim).unwrap();
    // Resolve before adding the shim so its delegation cannot recurse.
    let git_path = std::env::split_paths(&std::env::var_os("PATH").unwrap())
        .map(|dir| dir.join("git"))
        .find(|path| path.is_file())
        .unwrap()
        .canonicalize()
        .unwrap();
    let wrapper = shim.join("git");
    fs::write(&wrapper, format!("#!/bin/sh\nfor arg do\n if [ \"$arg\" = fetch ]; then echo 'fixture fetch authentication denied' >&2; exit 1; fi\ndone\nexec '{}' \"$@\"\n", git_path.display())).unwrap();
    fs::set_permissions(&wrapper, fs::Permissions::from_mode(0o700)).unwrap();
    let path = format!("{}:{}", shim.display(), std::env::var("PATH").unwrap());
    let out = f
        .cmd(&["intent", "pull"])
        .env("PATH", &path)
        .output()
        .unwrap();
    bad(&out, "Intake Git operation refused (fetch)");
    bad(&out, "fixture fetch authentication denied");
    fs::remove_file(wrapper).unwrap();
    let ssh = shim.join("ssh");
    fs::write(
        &ssh,
        "#!/bin/sh\necho 'Permission denied (publickey).' >&2\nexit 255\n",
    )
    .unwrap();
    fs::set_permissions(&ssh, fs::Permissions::from_mode(0o700)).unwrap();
    let ssh_site = Fixture::new();
    good(&ssh_site.run(&[
        "intent",
        "enroll",
        "--remote",
        "ssh://git@example.invalid/intake.git",
        "--reviewed",
    ]));
    let out = ssh_site
        .cmd(&["intent", "pull"])
        .env("PATH", &path)
        .output()
        .unwrap();
    bad(&out, "Intake Git operation refused (ls-remote)");
    bad(&out, "Permission denied (publickey)");
    // The first SSH connection advertises the branch. The fetch connection fails.
    // trace:BUG-2881 | ai:codex
    let lock = ssh_site.root.join(".git/aida-intake/aida-transport.lock");
    let diagnostic = format!("fatal: Unable to create '{}': File exists.", lock.display());
    fs::write(&ssh, format!(
        "#!/bin/sh\nif test -e \"$0.called\"; then\n  printf '%s\\n' \"{diagnostic}\" >&2\n  exit 1\nfi\ntouch \"$0.called\"\nexec git upload-pack \"{}\"\n",
        remote.display()
    )).unwrap();
    let out = ssh_site
        .cmd(&["intent", "pull"])
        .env("PATH", &path)
        .output()
        .unwrap();
    bad(&out, "Intake Git operation refused (fetch)");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(!stderr.contains("rm --"), "{stderr}");
    bad(&out, &diagnostic);
    let hook = remote.join("hooks/pre-receive");
    fs::write(&hook, "#!/bin/sh\necho 'ahead policy denied' >&2\nexit 1\n").unwrap();
    fs::set_permissions(&hook, fs::Permissions::from_mode(0o700)).unwrap();
    let checksum = f.note("Retained ahead commit");
    fs::copy(
        f.root.join("envelope.json"),
        f.intake().join(format!("observations/{checksum}.json")),
    )
    .unwrap();
    git(&f.intake(), &["add", "."]);
    git(
        &f.intake(),
        &["commit", "-qm", "Record reviewed intake data"],
    );
    let tip = git(&f.intake(), &["rev-parse", "HEAD"]);
    let out = f.run(&["intent", "publish"]);
    bad(&out, "ahead policy denied");
    assert!(!String::from_utf8_lossy(&out.stderr).contains("Retry;"));
    assert_eq!(tip, git(&f.intake(), &["rev-parse", "HEAD"]));
    fs::remove_file(hook).unwrap();
    let out = f.run(&["intent", "publish", "--json"]);
    good(&out);
    let result: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(result["published"], true);
    assert_eq!(result["sent"], 1);
}

// trace:STORY-2652 | ai:codex
const PRODUCER: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const PROCESSOR: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";

// trace:STORY-b6b1278890774ef993d2ebc327862470-926 | ai:codex
#[test]
fn tracked_inbox_mark_cannot_admit_a_store_write() {
    let temp = tempfile::tempdir().unwrap();
    let hub = remote(&temp);
    let sender = Fixture::new();
    let home = Fixture::new();
    good(&enroll_writer(&sender, &hub, false));
    let enrollment = enroll_writer(&home, &hub, true);
    good(&enrollment);
    bad(
        &enroll_with_inbox(&home, &hub, true, true),
        "already enrolled",
    );
    let mut profile: Value = serde_json::from_slice(&enrollment.stdout).unwrap();
    profile["profile"]["inbox"] = true.into();
    let tracked = home.root.join("aida-intake");
    fs::create_dir(&tracked).unwrap();
    fs::write(tracked.join("profile.json"), profile["profile"].to_string()).unwrap();
    home.git(&["add", "aida-intake/profile.json"]);
    home.git(&["commit", "-qm", "Synthetic tracked profile"]);
    let checksum = sender.note("Synthetic request");
    good(&sender.publish());
    let before = home.snapshot();
    let refs = git(&hub, &["for-each-ref"]);
    let mut args = vec!["intent", "process", &checksum, "--action", "create"];
    bad(&home.run(&args), "requires a marked inbox");
    args[4] = "comment";
    args.extend(["--target", "TASK-1"]);
    bad(&home.run(&args), "requires a marked inbox");
    assert_eq!(before, home.snapshot());
    assert_eq!(refs, git(&hub, &["for-each-ref"]));
    let journal = format!(".git/aida-intake/operation-{checksum}.json");
    assert!(!home.root.join(journal).exists());
    good(&home.run(&["intent", "pull"]));
    good(&home.run(&["intent", "process", &checksum, "--action", "pending"]));
    good(&home.run(&["intent", "process", &checksum, "--action", "dismiss"]));
}

#[test]
fn inbox_writer_uses_the_checked_store_with_a_trailing_space() {
    let home = Fixture::new();
    let sender = Fixture::new();
    let hub = remote(&home._temp);
    init_fixture_store(&home);
    home.git(&["worktree", "move", ".aida-store", ".aida-store "]);
    home.git(&["clone", "-ox", "-b", "aida-store", ".", ".aida-store"]);
    let checked = home.root.join(".aida-store ");
    let decoy = home.root.join(".aida-store");
    aida_core::work_binding::bootstrap(&decoy).unwrap();
    let config = home.root.join(".aida/config.toml");
    let body = fs::read_to_string(&config).unwrap();
    let key = r#"store_path = ".aida-store""#;
    fs::write(config, body.replace(key, r#"store_path = ".aida-store ""#)).unwrap();
    good(&enroll_with_inbox(&home, &hub, true, true));
    good(&enroll_writer(&sender, &hub, false));
    let checksum = sender.note("Synthetic path check");
    good(&sender.publish());
    good(
        &home
            .cmd(&["add", "--title", "Synthetic baseline", "--status", "draft"])
            .env("AIDA_STORE", &decoy)
            .output()
            .unwrap(),
    );
    let tip = git(&checked, &["rev-parse", "HEAD"]);
    let decoy_tip = git(&decoy, &["rev-parse", "HEAD"]);
    let decoy_status = git(&decoy, &["status", "--short"]);
    good(&home.run(&["intent", "process", &checksum, "--action", "create"]));
    assert_ne!(git(&checked, &["rev-parse", "HEAD"]), tip);
    assert_eq!(git(&decoy, &["rev-parse", "HEAD"]), decoy_tip);
    assert_eq!(git(&decoy, &["status", "--short"]), decoy_status);
    let after = home.snapshot();
    let refused = home
        .cmd(&["add", "--title", "Synthetic refusal", "--status", "draft"])
        .env("AIDA_INTENT_WRITER_STORE", checked.join("missing"))
        .output()
        .unwrap();
    bad(&refused, "cannot use the exact checked store path");
    assert_eq!(home.snapshot(), after);
}

#[test]
fn inbox_checks_normal_git_push_routes_before_the_writer() {
    let temp = tempfile::tempdir().unwrap();
    let hub = remote(&temp);
    let wrong = temp.path().join("wrong.git");
    let wrong_url = wrong.to_str().unwrap();
    git(temp.path(), &["init", "--bare", wrong_url]);
    git(&wrong, &["remote", "add", "origin", wrong_url]);
    let sender = Fixture::new();
    let home = Fixture::new();
    good(&enroll_writer(&sender, &hub, false));
    init_fixture_store(&home);
    let store = aida_core::store_locate::detect_distributed_store_from(&home.root).unwrap();
    let tip = git(&store, &["rev-parse", "HEAD"]);
    let enrolled = hub.to_str().unwrap();
    home.git(&["remote", "add", "origin", enrolled]);
    home.git(&["config", "extensions.worktreeConfig", "true"]);
    home.git(&["config", "--add", "remote.origin.pushurl", enrolled]);
    home.git(&["config", "--add", "remote.origin.pushurl", wrong_url]);
    bad(&enroll_with_inbox(&home, &hub, true, true), "Inbox refused");
    assert!(git(&wrong, &["for-each-ref"]).is_empty());
    home.git(&["config", "--unset-all", "remote.origin.pushurl"]);
    good(&enroll_with_inbox(&home, &hub, true, true));
    let checksum = sender.note("Synthetic request");
    good(&sender.publish());
    let args = ["intent", "process", &checksum, "--action", "create"];
    let journal = format!(".git/aida-intake/operation-{checksum}.json");
    let refused = |out: Output| {
        bad(&out, "Inbox refused");
        assert_eq!(git(&store, &["rev-parse", "HEAD"]), tip);
        assert!(git(&wrong, &["for-each-ref"]).is_empty());
        assert!(!home.root.join(&journal).exists());
    };
    home.git(&["config", "--add", "remote.origin.pushurl", enrolled]);
    home.git(&["config", "--add", "remote.origin.pushurl", wrong_url]);
    refused(home.run(&args));
    home.git(&["config", "--unset-all", "remote.origin.pushurl"]);
    let local = format!("url.{wrong_url}.pushInsteadOf");
    git(&store, &["config", "--worktree", &local, enrolled]);
    refused(home.run(&args));
    git(&store, &["config", "--worktree", "--unset", &local]);
    let global = home.home.join(".gitconfig");
    let rewrite = format!("[url \"{wrong_url}\"]\n insteadOf = {enrolled}\n");
    fs::write(&global, rewrite).unwrap();
    let mut command = home.cmd(&args);
    command.env("GIT_CONFIG_GLOBAL", global);
    refused(command.output().unwrap());
    let config = home.root.join(".aida/config.toml");
    let manual = fs::read_to_string(&config).unwrap();
    let with_mirror = manual.replace("auto_push =", "mirror_remotes = 'missing'\nauto_push =");
    fs::write(&config, with_mirror).unwrap();
    refused(home.run(&args));
    let foreign = Fixture::new();
    init_fixture_store(&foreign);
    let foreign_store = foreign.root.join(".aida-store");
    assert!(foreign.git(&["remote"]).is_empty());
    let redirected = manual.replace(
        "store_path = \".aida-store\"",
        &format!("store_path = {:?}", foreign_store),
    );
    assert_ne!(redirected, manual);
    fs::write(&config, redirected).unwrap();
    bad(
        &home.run(&args),
        "store must belong to the inbox repository",
    );
    assert!(!home.root.join(&journal).exists());
    let per_write = manual.replace("auto_push = \"manual\"", "auto_push = \"per-write\"");
    fs::write(&config, &per_write).unwrap();
    let linked = temp.path().join("linked");
    home.git(&["worktree", "add", "--detach", linked.to_str().unwrap()]);
    fs::create_dir_all(linked.join(".aida")).unwrap();
    fs::copy(config, linked.join(".aida/config.toml")).unwrap();
    assert!(!linked.join(".aida-store").exists());
    use std::os::unix::fs::PermissionsExt;
    let writer = temp.path().join("writer");
    fs::write(
        &writer,
        "#!/bin/sh\nunset AIDA_BIN\ntest \"$(git remote get-url --push origin)\" != \"$WRONG_URL\" || exit 1\n\"$REAL_AIDA\" \"$@\" && git config remote.origin.pushurl \"$WRONG_URL\"\n",
    )
    .unwrap();
    fs::set_permissions(&writer, fs::Permissions::from_mode(0o700)).unwrap();
    let first = home
        .cmd(&args)
        .env("AIDA_BIN", writer)
        .env("REAL_AIDA", env!("CARGO_BIN_EXE_aida"))
        .env("WRONG_URL", wrong_url)
        .env("GIT_DIR", &wrong)
        .current_dir(&linked)
        .output()
        .unwrap();
    bad(&first, "Inbox refused");
    let written = git(&store, &["rev-parse", "HEAD"]);
    assert_ne!(written, tip);
    assert!(git(&wrong, &["for-each-ref"]).is_empty());
    let receipt_path = home.intake().join(format!("receipts/{checksum}.json"));
    assert!(!receipt_path.exists());
    let receipts = "refs/heads/aida-feedback-receipts-*";
    assert!(git(&hub, &["for-each-ref", receipts]).is_empty());
    home.git(&["config", "--unset", "remote.origin.pushurl"]);
    good(&home.run(&args));
    assert_eq!(git(&store, &["rev-parse", "HEAD"]), written);
    assert_eq!(written, git(&hub, &["rev-parse", "refs/heads/aida-store"]));
    let receipt: Value = serde_json::from_slice(&fs::read(receipt_path).unwrap()).unwrap();
    let target = receipt["destination"].as_str().unwrap();
    let comment = sender.note("Synthetic comment");
    good(&sender.publish());
    good(&home.run(&[
        "intent", "process", &comment, "--action", "comment", "--target", target,
    ]));
    assert_ne!(written, git(&hub, &["rev-parse", "refs/heads/aida-store"]));
}

fn init_fixture_store(home: &Fixture) {
    home.git(&["branch", "-D", "aida-store"]);
    let init = "init --no-skills --no-hooks --no-agent-config --no-roles";
    good(&home.run(&init.split_whitespace().collect::<Vec<_>>()));
}

fn enroll_writer(f: &Fixture, remote: &Path, processor: bool) -> Output {
    enroll_with_inbox(f, remote, processor, false)
}

fn enroll_with_inbox(f: &Fixture, remote: &Path, processor: bool, inbox: bool) -> Output {
    let mut args = vec![
        "intent",
        "enroll",
        "--remote",
        remote.to_str().unwrap(),
        "--reviewed",
        "--role",
        if processor { "processor" } else { "producer" },
        "--writer-id",
        if processor { PROCESSOR } else { PRODUCER },
        "--producer-id",
        PRODUCER,
        "--json",
    ];
    if !processor {
        args.extend(["--receipt-writer", PROCESSOR]);
    }
    if inbox {
        args.push("--inbox");
    }
    f.run(&args)
}

#[test]
fn per_writer_round_trip_separates_orphans_and_preserves_product_store_refs() {
    let temp = tempfile::tempdir().unwrap();
    let remote = remote(&temp);
    let work = Fixture::new();
    let home = Fixture::new();
    work.git(&["push", remote.to_str().unwrap(), "main", "aida-store"]);
    let remote_product = git(&remote, &["rev-parse", "refs/heads/main"]);
    let remote_store = git(&remote, &["rev-parse", "refs/heads/aida-store"]);
    let work_before = work.snapshot();
    let home_before = home.snapshot();
    let enrollment = enroll_writer(&work, &remote, false);
    good(&enrollment);
    let profile: Value = serde_json::from_slice(&enrollment.stdout).unwrap();
    assert_eq!(profile["profile"]["version"], 2);
    assert_eq!(profile["protection"], "unverified");
    good(&enroll_writer(&work, &remote, false));
    good(&enroll_writer(&home, &remote, true));
    let checksum = work.note("Separated round trip");
    good(&work.publish());
    let producer_ref = format!("refs/heads/aida-feedback-{PRODUCER}");
    let receipt_ref = format!("refs/heads/aida-feedback-receipts-{PROCESSOR}");
    let observation = format!("observations/{checksum}.json");
    assert_eq!(
        git(&remote, &["ls-tree", "-r", "--name-only", &producer_ref]),
        observation
    );
    good(&home.run(&["intent", "pull"]));
    good(&home.run(&["intent", "process", &checksum, "--action", "dismiss"]));
    good(&home.run(&["intent", "process", &checksum, "--action", "dismiss"]));
    assert_eq!(git(&remote, &["rev-list", "--count", &receipt_ref]), "1");
    assert_eq!(
        git(&remote, &["ls-tree", "-r", "--name-only", &receipt_ref]),
        format!("receipts/{checksum}.json")
    );
    for branch in [&producer_ref, &receipt_ref] {
        assert_eq!(
            git(&remote, &["rev-list", "--parents", branch])
                .split_whitespace()
                .count(),
            1
        );
    }
    good(&work.run(&["intent", "pull"]));
    let list = work.run(&["intent", "list", "--all", "--json"]);
    good(&list);
    let rows = &serde_json::from_slice::<Value>(&list.stdout).unwrap()["messages"];
    assert_eq!(rows[0]["checksum"], checksum);
    assert_eq!(rows[0]["state"], "processed");
    assert_eq!(rows[0]["receipt"]["action"], "dismiss");
    bad(
        &work.run(&["intent", "process", &checksum, "--action", "create"]),
        "Only an enrolled processor",
    );
    bad(&home.publish(), "Only an enrolled producer");
    assert_eq!(
        git(&remote, &["rev-parse", "refs/heads/main"]),
        remote_product
    );
    assert_eq!(
        git(&remote, &["rev-parse", "refs/heads/aida-store"]),
        remote_store
    );
    assert_eq!(work.snapshot(), work_before);
    assert_eq!(home.snapshot(), home_before);
    assert_eq!(
        git(&remote, &["for-each-ref", "--format=%(refname)"])
            .lines()
            .count(),
        4
    );
}

#[test]
fn per_writer_enrollment_pins_identity_and_defaults_without_store() {
    let temp = tempfile::tempdir().unwrap();
    let remote = remote(&temp);
    let f = Fixture::new();
    let before = f.snapshot();
    let args = [
        "intent",
        "enroll",
        "--remote",
        remote.to_str().unwrap(),
        "--reviewed",
        "--role",
        "producer",
        "--json",
    ];
    let first = f.run(&args);
    good(&first);
    let second = f.run(&args);
    good(&second);
    assert_eq!(first.stdout, second.stdout);
    let profile: Value = serde_json::from_slice(&first.stdout).unwrap();
    assert_eq!(profile["profile"]["writer_id"].as_str().unwrap().len(), 32);
    bad(&enroll_writer(&f, &remote, false), "already enrolled");
    assert_eq!(f.snapshot(), before);
    let g = Fixture::new();
    bad(
        &g.run(&[
            "intent",
            "enroll",
            "--remote",
            remote.to_str().unwrap(),
            "--reviewed",
            "--role",
            "producer",
            "--writer-id",
            "../main",
        ]),
        "Invalid writer identity",
    );
    assert!(!g.root.join(".git/aida-intake/profile.json").exists());
    // WORK identity is read without allocating a store node or changing binding.
    use std::os::unix::fs::PermissionsExt;
    let binding = g.root.join(".git/aida-work-node.toml");
    let bytes = format!("version = 1\nnode_id = \"{PRODUCER}\"\n");
    fs::write(&binding, &bytes).unwrap();
    fs::set_permissions(&binding, fs::Permissions::from_mode(0o600)).unwrap();
    let inherited = g.run(&args);
    good(&inherited);
    assert_eq!(
        serde_json::from_slice::<Value>(&inherited.stdout).unwrap()["profile"]["writer_id"],
        PRODUCER
    );
    assert_eq!(fs::read_to_string(&binding).unwrap(), bytes);
}

#[test]
fn per_writer_receipt_retry_after_store_write_does_not_duplicate() {
    per_writer_receipt_retry(false);
}

#[test]
fn receipt_recovery_with_store_lock_held() {
    per_writer_receipt_retry(true);
}

fn per_writer_receipt_retry(hold_store_lock: bool) {
    use std::os::unix::fs::PermissionsExt;
    let temp = tempfile::tempdir().unwrap();
    let remote = remote(&temp);
    let work = Fixture::new();
    let home = Fixture::new();
    good(&enroll_writer(&work, &remote, false));
    home.git(&["branch", "-D", "aida-store"]);
    good(&home.run(&[
        "init",
        "--no-skills",
        "--no-hooks",
        "--no-agent-config",
        "--no-roles",
    ]));
    good(&enroll_with_inbox(&home, &remote, true, true));
    let checksum = work.note("Separated receipt retry");
    good(&work.publish());
    let hook = remote.join("hooks/pre-receive");
    fs::write(
        &hook,
        "#!/bin/sh\necho receipt-publication-denied >&2\nexit 1\n",
    )
    .unwrap();
    fs::set_permissions(&hook, fs::Permissions::from_mode(0o755)).unwrap();
    let failed = home.run(&["intent", "process", &checksum, "--action", "create"]);
    bad(
        &failed,
        "Spec write confirmed but its receipt is not published",
    );
    let journal = home
        .root
        .join(format!(".git/aida-intake/operation-{checksum}.json"));
    assert!(journal.exists());
    let store_path = aida_core::store_locate::detect_distributed_store_from(&home.root).unwrap();
    let count = || {
        let backend = aida_core::GitBackend::new(&store_path).unwrap();
        aida_core::DatabaseBackend::load(&backend)
            .unwrap()
            .requirements
            .iter()
            .filter(|r| r.title == "Separated receipt retry")
            .count()
    };
    assert_eq!(count(), 1);
    fs::remove_file(hook).unwrap();
    let hold = hold_store_lock.then(|| aida_core::db::hold_store_write(&store_path).unwrap());
    good(&home.run(&["intent", "process", &checksum, "--action", "create"]));
    drop(hold);
    assert_eq!(count(), 1);
    assert!(!journal.exists());
    good(&work.run(&["intent", "pull"]));
    let rows = work.run(&["intent", "list", "--all", "--json"]);
    good(&rows);
    assert_eq!(
        serde_json::from_slice::<Value>(&rows.stdout).unwrap()["messages"][0]["state"],
        "processed"
    );
}

#[test]
fn per_writer_foreign_paths_refuse_and_standalone_receipts_are_readable() {
    let temp = tempfile::tempdir().unwrap();
    let remote = remote(&temp);
    let work = Fixture::new();
    let home = Fixture::new();
    good(&enroll_writer(&work, &remote, false));
    good(&enroll_writer(&home, &remote, true));
    let checksum = work.note("Standalone receipt");
    good(&work.publish());
    let producer_ref = format!("refs/heads/aida-feedback-{PRODUCER}");
    let receipt_ref = format!("refs/heads/aida-feedback-receipts-{PROCESSOR}");
    // A valid observation history is invalid on a receipt branch, even with the
    // validator checkpoint from the same commit on the observation branch.
    let producer_tip = git(&remote, &["rev-parse", &producer_ref]);
    git(&remote, &["update-ref", &receipt_ref, &producer_tip]);
    bad(
        &work.run(&["intent", "pull"]),
        "forbidden for this intake branch role",
    );
    assert!(!work.intake().join(format!(".git/{receipt_ref}")).exists());
    git(&remote, &["update-ref", "-d", &receipt_ref]);
    good(&home.run(&["intent", "process", &checksum, "--action", "dismiss"]));
    git(&remote, &["update-ref", "-d", &producer_ref]);
    // A fresh reader can validate receipt-only history without its observation.
    let reader = Fixture::new();
    good(&enroll_writer(&reader, &remote, false));
    let pulled = reader.run(&["intent", "pull", "--json"]);
    good(&pulled);
    assert_eq!(
        serde_json::from_slice::<Value>(&pulled.stdout).unwrap()
            ["receipts_for_unknown_observations"],
        json!([checksum])
    );
    assert_eq!(
        git(&reader.intake(), &["rev-parse", &receipt_ref]),
        git(&remote, &["rev-parse", &receipt_ref])
    );
}

// trace:STORY-2493 | ai:codex
fn review_return(f: &Fixture, kind: &str, payload: Value) -> String {
    fs::write(
        f.root.join("review-input.json"),
        serde_json::to_vec(&json!({
            "version": 1, "kind": kind, "payload": payload, "checksum": ""
        }))
        .unwrap(),
    )
    .unwrap();
    let out = f.run(&["intent", "review-return", "--file", "review-input.json"]);
    good(&out);
    fs::write(f.root.join("envelope.json"), &out.stdout).unwrap();
    serde_json::from_slice::<Value>(&out.stdout).unwrap()["checksum"]
        .as_str()
        .unwrap()
        .into()
}
fn review_finding() -> Value {
    json!({"severity":"major", "blocking":true, "title":"Untrusted review finding", "body":"Text is data: $(touch NEVER)", "file":"src/lib.rs", "line":12})
}

#[test]
fn untrusted_review_finding_round_trip_and_duplicate_receipt() {
    let temp = tempfile::tempdir().unwrap();
    let hub = remote(&temp);
    let work = Fixture::new();
    let home = Fixture::new();
    good(&enroll_writer(&work, &hub, false));
    let work_refs = work.snapshot();
    home.git(&["branch", "-D", "aida-store"]);
    good(&home.run(&[
        "init",
        "--no-skills",
        "--no-hooks",
        "--no-agent-config",
        "--no-roles",
    ]));
    good(&enroll_with_inbox(&home, &hub, true, true));
    let checksum = review_return(&work, "finding", review_finding());
    bad(
        &work.run(&["intent", "publish", "--file", "envelope.json"]),
        "--reviewed",
    );
    good(&work.publish());
    good(&home.run(&["intent", "pull"]));
    bad(
        &home.run(&["intent", "process", &checksum, "--action", "dismiss"]),
        "only create or pending",
    );
    good(&home.run(&["intent", "process", &checksum, "--action", "create"]));
    good(&home.run(&["intent", "process", &checksum, "--action", "create"]));
    let store_path = aida_core::store_locate::detect_distributed_store_from(&home.root).unwrap();
    let backend = aida_core::GitBackend::new(&store_path).unwrap();
    let store = aida_core::DatabaseBackend::load(&backend).unwrap();
    let matches: Vec<_> = store
        .requirements
        .iter()
        .filter(|r| r.title == "Untrusted review finding")
        .collect();
    assert_eq!(matches.len(), 1);
    assert!(matches[0].tags.iter().any(|t| t == "from-review:INTENT"));
    assert!(matches[0].tags.iter().any(|t| t == "severity:major"));
    assert!(matches[0].description.contains("src/lib.rs:12"));
    good(&work.run(&["intent", "pull"]));
    assert!(work
        .intake()
        .join(format!("receipts/{checksum}.json"))
        .is_file());
    assert_eq!(work.snapshot(), work_refs);
    assert!(!home.root.join("NEVER").exists());
}

#[test]
fn untrusted_review_schema_tamper_and_sensitive_path_refuse() {
    let temp = tempfile::tempdir().unwrap();
    let hub = remote(&temp);
    let work = Fixture::new();
    good(&work.run(&[
        "intent",
        "enroll",
        "--remote",
        hub.to_str().unwrap(),
        "--reviewed",
        "--deny-pattern",
        "private",
    ]));
    review_return(&work, "finding", review_finding());
    let valid = fs::read(work.root.join("envelope.json")).unwrap();
    let mut value: Value = serde_json::from_slice(&valid).unwrap();
    value["payload"]["body"] = json!("tampered");
    fs::write(
        work.root.join("envelope.json"),
        serde_json::to_vec(&value).unwrap(),
    )
    .unwrap();
    bad(&work.publish(), "checksum");
    value = serde_json::from_slice(&valid).unwrap();
    value["payload"]["extra"] = json!(true);
    fs::write(
        work.root.join("envelope.json"),
        serde_json::to_vec(&value).unwrap(),
    )
    .unwrap();
    bad(&work.publish(), "schema");
    let mut payload = review_finding();
    payload["file"] = json!("private/lib.rs");
    review_return(&work, "finding", payload);
    bad(&work.publish(), "Sensitive content");
    assert!(git(&hub, &["for-each-ref", "--format=%(refname)"]).is_empty());
}

#[test]
fn untrusted_review_verdict_is_pending_data_and_node_bound() {
    let temp = tempfile::tempdir().unwrap();
    let hub = remote(&temp);
    let work = Fixture::new();
    let home = Fixture::new();
    good(&enroll_writer(&work, &hub, false));
    init_fixture_store(&home);
    good(&enroll_with_inbox(&home, &hub, true, true));
    // Match the explicitly enrolled producer, not an identity inferred from prose.
    let profile: Value =
        serde_json::from_slice(&fs::read(work.root.join(".git/aida-intake/profile.json")).unwrap())
            .unwrap();
    let payload = json!({"pr":7, "head_sha":"a".repeat(40), "decision":"approved", "blocking_findings":[], "reviewer_node": profile["writer_id"]});
    let checksum = review_return(&work, "review-verdict", payload.clone());
    good(&work.run(&["intent", "publish", "--file", "envelope.json"]));
    good(&home.run(&["intent", "pull"]));
    let out = home.run(&["intent", "list", "--json"]);
    good(&out);
    let rows = &serde_json::from_slice::<Value>(&out.stdout).unwrap()["messages"];
    assert_eq!(rows[0]["state"], "pending");
    assert_eq!(rows[0]["kind"], "review-verdicts");
    bad(
        &home.run(&["intent", "process", &checksum, "--action", "create"]),
        "pending data",
    );
    assert!(!home.root.join(".aida/review-verdicts/PR-7.json").exists());
    let mut payload = payload;
    payload["reviewer_node"] = json!("f".repeat(32));
    review_return(&work, "review-verdict", payload);
    bad(&work.publish(), "enrolled producer identity");
}

#[test]
fn untrusted_review_quarantine_revalidates_sensitive_paths() {
    let temp = tempfile::tempdir().unwrap();
    let hub = remote(&temp);
    let work = Fixture::new();
    let home = Fixture::new();
    work.enroll(&hub);
    good(&home.run(&[
        "intent",
        "enroll",
        "--remote",
        hub.to_str().unwrap(),
        "--reviewed",
        "--deny-pattern",
        "private",
    ]));
    review_return(&work, "finding", review_finding());
    good(&work.publish());
    good(&home.run(&["intent", "pull"]));
    let accepted = git(&home.intake(), &["rev-parse", "HEAD"]);
    let mut finding = review_finding();
    finding["file"] = json!("private/lib.rs");
    review_return(&work, "finding", finding);
    good(&work.publish());
    bad(&home.run(&["intent", "pull"]), "Sensitive content");
    assert_eq!(accepted, git(&home.intake(), &["rev-parse", "HEAD"]));
}

#[test]
fn untrusted_review_receipt_retry_recovers_same_finding() {
    use std::os::unix::fs::PermissionsExt;
    let temp = tempfile::tempdir().unwrap();
    let hub = remote(&temp);
    let work = Fixture::new();
    let home = Fixture::new();
    good(&enroll_writer(&work, &hub, false));
    home.git(&["branch", "-D", "aida-store"]);
    good(&home.run(&[
        "init",
        "--no-skills",
        "--no-hooks",
        "--no-agent-config",
        "--no-roles",
    ]));
    good(&enroll_with_inbox(&home, &hub, true, true));
    let checksum = review_return(&work, "finding", review_finding());
    good(&work.publish());
    good(&home.run(&["intent", "pull"]));
    // Reject the receipt push after the canonical write, independently of uid.
    let hook = hub.join("hooks/pre-receive");
    fs::write(&hook, "#!/bin/sh\necho receipt-denied >&2\nexit 1\n").unwrap();
    fs::set_permissions(&hook, fs::Permissions::from_mode(0o755)).unwrap();
    bad(
        &home.run(&["intent", "process", &checksum, "--action", "create"]),
        "rerun the same process command",
    );
    assert!(home
        .root
        .join(format!(".git/aida-intake/operation-{checksum}.json"))
        .is_file());
    fs::remove_file(&hook).unwrap();
    good(&home.run(&["intent", "process", &checksum, "--action", "create"]));
    let store_path = aida_core::store_locate::detect_distributed_store_from(&home.root).unwrap();
    let backend = aida_core::GitBackend::new(&store_path).unwrap();
    let store = aida_core::DatabaseBackend::load(&backend).unwrap();
    assert_eq!(
        store
            .requirements
            .iter()
            .filter(|r| r.title == "Untrusted review finding")
            .count(),
        1
    );
    assert!(!home
        .root
        .join(format!(".git/aida-intake/operation-{checksum}.json"))
        .exists());
}

// Pulls once; asserts the commits checked (one `ls-tree -rtz` each), in order.
// trace:BUG-2877 | ai:claude
// `LOG.in` keeps the ids asked for, `LOG.fault` a fault for that call (`LOG.check.*`: sizes).
const COUNT: &str = r#"#!/bin/sh
echo "git $*" >> 'LOG'
PATH=${PATH#*:}
case "$*" in *" cat-file --batch --buffer") F='LOG';; *" cat-file --batch-check") F='LOG.check';;
  *) F=;; esac
[ -z "$F" ] || { IN="$F.in"; cat > "$IN"; [ ! -f "$F.fault" ] || . "$F.fault"; exec git "$@" < "$IN"; }
exec git "$@"
"#;
#[track_caller]
fn counted_pull(f: &Fixture, expected: &[&String]) -> Output {
    use aida_core::exec_context::Environment;
    use std::os::unix::fs::PermissionsExt;
    let (dir, env) = (f._temp.path().join("count"), Environment::capture());
    let log = dir.join("log");
    if !dir.join("git").exists() {
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("git"), COUNT.replace("LOG", log.to_str().unwrap())).unwrap();
        fs::set_permissions(dir.join("git"), fs::Permissions::from_mode(0o755)).unwrap();
    }
    fs::write(&log, "").unwrap();
    let path = format!(
        "{}:{}",
        dir.display(),
        env.get("PATH").unwrap().to_str().unwrap()
    );
    let out = f
        .cmd(&["intent", "pull"])
        .env("PATH", path)
        .output()
        .unwrap();
    let log = fs::read_to_string(&log).unwrap();
    let checked: Vec<&str> = log
        .lines()
        .filter(|l| l.contains(" ls-tree -rtz --full-tree "))
        .filter_map(|l| l.split_whitespace().last())
        .collect();
    let expected: Vec<&str> = expected.iter().map(|s| s.as_str()).collect();
    let err = String::from_utf8_lossy(&out.stderr);
    assert_eq!(checked, expected, "{err}");
    out
}
fn producer_ref() -> String {
    format!("refs/heads/aida-feedback-{PRODUCER}")
}
// Producer commits c0 c1 c2 and receipt commits r0 r1, all pulled by `home`.
// trace:BUG-2877 | ai:claude
fn enrolled_pair() -> (Fixture, Fixture, PathBuf, Vec<String>, Vec<String>) {
    let (work, home) = (Fixture::new(), Fixture::new());
    let remote = remote(&work._temp);
    good(&enroll_writer(&work, &remote, false));
    good(&enroll_writer(&home, &remote, true));
    let mut sums = vec![];
    for title in ["one", "two", "three"] {
        sums.push(work.note(title));
        good(&work.publish());
    }
    good(&home.run(&["intent", "pull"]));
    for sum in &sums[..2] {
        good(&home.run(&["intent", "process", sum, "--action", "dismiss"]));
    }
    good(&home.run(&["intent", "pull"]));
    let commits = |r: &str| -> Vec<String> {
        let list = git(&remote, &["rev-list", "--reverse", r]);
        list.lines().map(String::from).collect()
    };
    let c = commits(&producer_ref());
    let r = commits(&format!("refs/heads/aida-feedback-receipts-{PROCESSOR}"));
    (work, home, remote, c, r)
}
// trace:BUG-2877 | ai:claude
#[test]
fn bug_2877_enrolled_pull_checks_only_new_commits() {
    let (work, home, remote, c, r) = enrolled_pair();
    good(&counted_pull(&home, &[&c[2], &r[1], &c[2], &r[1]]));
    work.note("four");
    good(&work.publish());
    let n = git(&remote, &["rev-parse", &producer_ref()]);
    good(&counted_pull(&home, &[&c[2], &n, &r[1], &n, &r[1]]));
    git(&remote, &["update-ref", &producer_ref(), &c[0]]);
    let third = Fixture::new();
    good(&enroll_writer(&third, &remote, false));
    third.note("rewritten");
    good(&third.publish());
    let x = git(&remote, &["rev-parse", &producer_ref()]);
    let file = format!(".git/aida-intake/validated-tip-aida-feedback-{PRODUCER}");
    let state = || {
        let accepted = git(&home.intake(), &["rev-parse", &producer_ref()]);
        (fs::read(home.root.join(&file)).unwrap(), accepted)
    };
    let before = state();
    bad(&counted_pull(&home, &[&c[0], &x]), "Intake diverged");
    assert_eq!(state(), before);
}
// trace:BUG-2877 | ai:claude
#[test]
fn bug_2877_changed_checkpoint_means_a_full_check() {
    let (_work, home, _remote, c, r) = enrolled_pair();
    let dir = home.root.join(".git/aida-intake");
    let file = dir.join(format!("validated-tip-aida-feedback-{PRODUCER}"));
    let accepted = fs::read(&file).unwrap();
    let good_json: Value = serde_json::from_slice(&accepted).unwrap();
    let edit = |key: &str, value: Value| {
        let mut changed = good_json.clone();
        changed[key] = value;
        serde_json::to_vec(&changed).unwrap()
    };
    let mut missing = good_json.clone();
    missing.as_object_mut().unwrap().remove("enrollment");
    let cases = [
        b"{".to_vec(),
        serde_json::to_vec(&missing).unwrap(),
        edit("enrollment", json!("0".repeat(64))),
        edit("validator", json!("v1:0:")),
        edit("verified_ci", json!("1")),
        edit("tip", json!("f".repeat(40))),
        edit("unknown", json!(1)),
    ];
    for case in cases {
        fs::write(&file, &case).unwrap();
        good(&counted_pull(
            &home,
            &[&c[0], &c[1], &c[2], &r[1], &c[2], &r[1]],
        ));
        assert_eq!(fs::read(&file).unwrap(), accepted);
    }
    let receipts = dir.join(format!("validated-tip-aida-feedback-receipts-{PROCESSOR}"));
    fs::write(&receipts, edit("tip", json!(r[1]))).unwrap();
    good(&counted_pull(&home, &[&c[2], &r[0], &r[1], &c[2], &r[1]]));
    let profile = dir.join("profile.json");
    let mut value: Value = serde_json::from_slice(&fs::read(&profile).unwrap()).unwrap();
    value["deny_patterns"] = json!(["matches-no-message-bug-2877"]);
    fs::write(&profile, serde_json::to_vec(&value).unwrap()).unwrap();
    let all = [&c[0], &c[1], &c[2], &r[0], &r[1], &c[2], &r[1]];
    good(&counted_pull(&home, &all));
    fs::remove_dir_all(dir.join("worktree")).unwrap();
    good(&counted_pull(&home, &all));
}
// A checkpoint that cannot be read or written is a cache miss, never a refusal.
// trace:BUG-2877 | ai:claude
#[test]
fn bug_2877_unusable_checkpoint_never_stops_an_enrolled_reader() {
    use std::os::unix::fs::PermissionsExt;
    let (_work, home, _remote, c, r) = enrolled_pair();
    let dir = home.root.join(".git/aida-intake");
    let file = dir.join(format!("validated-tip-aida-feedback-{PRODUCER}"));
    let accepted = fs::read(&file).unwrap();
    let mode = |m: u32| fs::Permissions::from_mode(m);
    let full = [&c[0], &c[1], &c[2], &r[1], &c[0], &c[1], &c[2], &r[1]];
    let list = || home.run(&["intent", "list", "--all", "--json"]);
    let big = vec![b' '; 70_000];
    fs::write(&file, &big).unwrap();
    good(&counted_pull(&home, &full));
    good(&list());
    assert_eq!(fs::read(&file).unwrap(), big);
    fs::write(&file, &accepted).unwrap();
    fs::set_permissions(&file, mode(0o644)).unwrap();
    good(&counted_pull(&home, &full));
    assert_eq!(fs::read(&file).unwrap(), accepted);
    assert_eq!(fs::metadata(&file).unwrap().mode() & 0o777, 0o644);
    fs::set_permissions(&file, mode(0o600)).unwrap();
    good(&counted_pull(&home, &[&c[2], &r[1], &c[2], &r[1]]));
    let before = list();
    // As root a 0500 folder stays writable, so this part proves nothing there.
    fs::set_permissions(&dir, mode(0o500)).unwrap();
    let after = list();
    fs::set_permissions(&dir, mode(0o700)).unwrap();
    good(&before);
    good(&after);
    assert_eq!(after.stdout, before.stdout);
}
// A history adds then removes a foreign file; the checkpoint names its last
// commit. trace:BUG-2877 | ai:claude
fn forged_checkpoint(enrolled: bool, branch: &str, file: &str, reason: &str) {
    let (work, home) = (Fixture::new(), Fixture::new());
    let remote = remote(&work._temp);
    if enrolled {
        good(&enroll_writer(&work, &remote, false));
        good(&enroll_writer(&home, &remote, true));
    } else {
        work.enroll(&remote);
        home.enroll(&remote);
    }
    work.note("one");
    good(&work.publish());
    good(&home.run(&["intent", "pull"]));
    let accepted = git(&home.intake(), &["rev-parse", branch]);
    let wt = work.intake();
    git(&wt, &["symbolic-ref", "HEAD", branch]);
    fs::write(wt.join("leak.txt"), "private").unwrap();
    git(&wt, &["add", "leak.txt"]);
    git(&wt, &["commit", "-qm", "Record reviewed intake data"]);
    git(&wt, &["rm", "-q", "leak.txt"]);
    git(&wt, &["commit", "-qm", "Record reviewed intake data"]);
    let refspec = format!("HEAD:{branch}");
    git(&wt, &["push", "-q", remote.to_str().unwrap(), &refspec]);
    let path = home.root.join(".git/aida-intake").join(file);
    let mut value: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    value["tip"] = json!(git(&wt, &["rev-parse", "HEAD"]));
    fs::write(&path, serde_json::to_vec(&value).unwrap()).unwrap();
    bad(&home.run(&["intent", "pull"]), reason);
    assert_eq!(accepted, git(&home.intake(), &["rev-parse", branch]));
}
// trace:BUG-2877 | ai:claude
#[test]
fn bug_2877_forged_checkpoint_cannot_skip_incoming_commits() {
    let legacy = "refs/heads/aida-intent";
    forged_checkpoint(false, legacy, "validated-tip", "Unexpected intake path");
    let file = format!("validated-tip-aida-feedback-{PRODUCER}");
    let reason = "Path is forbidden for this intake branch role";
    forged_checkpoint(true, &producer_ref(), &file, reason);
}
// What the last counted pull asked of `cat-file`, and its `ls-tree -rz` calls.
// trace:BUG-2877 | ai:claude
fn reads(f: &Fixture) -> (Vec<String>, usize) {
    let log = fs::read_to_string(f._temp.path().join("count/log")).unwrap();
    let cat = log.lines().filter_map(|l| l.split_once(" cat-file "));
    let trees = log.lines().filter(|l| l.contains(" ls-tree -rz ")).count();
    (cat.map(|(_, args)| args.into()).collect(), trees)
}
fn three_messages() -> (Fixture, PathBuf, Vec<String>) {
    let work = Fixture::new();
    let remote = remote(&work._temp);
    good(&enroll_writer(&work, &remote, false));
    for title in ["one", "two", "three"] {
        work.note(title);
        good(&work.publish());
    }
    let c = git(&remote, &["rev-list", "--reverse", &producer_ref()]);
    let c = c.lines().map(String::from).collect();
    (work, remote, c)
}
fn processor(remote: &Path) -> Fixture {
    let home = Fixture::new();
    good(&enroll_writer(&home, remote, true));
    home
}
// trace:BUG-2877 | ai:claude
#[test]
fn bug_2877_pull_reads_the_history_in_two_processes() {
    let (work, remote, c) = three_messages();
    let two = vec!["--batch-check".to_string(), "--batch --buffer".into()];
    let home = processor(&remote);
    good(&counted_pull(&home, &[&c[0], &c[1], &c[2], &c[2]]));
    assert_eq!(reads(&home), (two.clone(), 2));
    for title in ["four", "five"] {
        work.note(title);
        good(&work.publish());
    }
    let list = git(&remote, &["rev-list", "--reverse", &producer_ref()]);
    let n: Vec<String> = list.lines().skip(3).map(String::from).collect();
    good(&counted_pull(&home, &[&c[2], &n[0], &n[1], &n[1]]));
    assert_eq!(reads(&home), (two, 2));
    // A failed ancestry probe (too much output) means a full check.
    let script = home._temp.path().join("count/git");
    let noisy = "case \"$*\" in *--is-ancestor*) seq 999; exit;; esac\nexec git \"$@\"\n";
    let text = fs::read_to_string(&script).unwrap();
    fs::write(
        &script,
        text.replace("}\nexec git \"$@\"\n", &format!("}}\n{noisy}")),
    )
    .unwrap();
    let all = [&c[0], &c[1], &c[2], &n[0], &n[1]];
    good(&counted_pull(&home, &[all, all].concat()));
}
// trace:BUG-2877 | ai:claude
#[test]
fn bug_2877_large_file_is_refused_before_it_is_read() {
    let (work, remote, c) = three_messages();
    let home = processor(&remote);
    good(&counted_pull(&home, &[&c[0], &c[1], &c[2], &c[2]]));
    let file = format!(".git/aida-intake/validated-tip-aida-feedback-{PRODUCER}");
    let (intake, file) = (home.intake(), home.root.join(file));
    let (wt, branch) = (work.intake(), producer_ref());
    let accepted = || {
        (
            git(&intake, &["rev-parse", &branch]),
            fs::read(&file).unwrap(),
        )
    };
    let before = accepted();
    git(&wt, &["symbolic-ref", "HEAD", &branch]);
    let file = format!("observations/{}.json", "e".repeat(64));
    fs::write(wt.join(&file), vec![b' '; 131_073]).unwrap();
    git(&wt, &["add", &file]);
    git(&wt, &["commit", "-qm", "Record reviewed intake data"]);
    let refspec = format!("HEAD:{branch}");
    git(&wt, &["push", "-q", remote.to_str().unwrap(), &refspec]);
    let big = git(&wt, &["rev-parse", &format!("HEAD:{file}")]);
    let tip = git(&wt, &["rev-parse", "HEAD"]);
    let out = counted_pull(&home, &[&c[2], &tip]);
    bad(&out, "Intake object exceeds size limit");
    assert_eq!(accepted(), before);
    let asked = fs::read_to_string(home._temp.path().join("count/log.in")).unwrap();
    assert!(asked.contains(&tip) && !asked.contains(&big), "{asked}");
    assert!(!reads(&home).0.contains(&format!("blob {big}")));
}
// Nothing of a broken answer is used, and it is not asked for again.
// trace:BUG-2877 | ai:claude
#[test]
fn bug_2877_broken_batch_changes_nothing() {
    let (_work, remote, c) = three_messages();
    let (all, check) = ("log.fault", "log.check.fault");
    let faults = [
        (all, "exit 1"),
        (all, "git \"$@\" < \"$IN\" | head -c 300; exit 0"),
        (all, "sed '2{h;d};3{G}' \"$IN\" | git \"$@\"; exit 0"),
        (all, "sleep 60"),
        (all, "git \"$@\" < \"$IN\"; printf x; exit 0"),
        (check, "git \"$@\" < \"$IN\" | head -n 1; exit 0"),
        (
            check,
            "git \"$@\" < \"$IN\"; head -n 1 \"$IN\" | git \"$@\"; exit 0",
        ),
        (
            check,
            "git \"$@\" < \"$IN\" | sed '2s/[0-9]*$/bogus/'; exit 0",
        ),
    ];
    for (name, fault) in faults {
        let home = processor(&remote);
        let dir = home._temp.path().join("count");
        fs::create_dir(&dir).unwrap();
        fs::write(dir.join(name), fault).unwrap();
        let start = std::time::Instant::now();
        good(&counted_pull(&home, &[&c[0], &c[1], &c[2], &c[2]]));
        assert!(start.elapsed().as_secs() < 25, "10 s at most: {fault}");
        let calls = reads(&home).0;
        let count = |what: &str| calls.iter().filter(|l| *l == what).count();
        assert_eq!(count("--batch-check"), 1, "{fault}");
        let batches = (name == all) as usize;
        assert_eq!(count("--batch --buffer"), batches, "{fault}");
        for id in &c {
            assert_eq!(
                count(&format!("commit {id}")),
                1 + (id == &c[2]) as usize,
                "{fault}"
            );
        }
        let list = home.run(&["intent", "list", "--all", "--json"]);
        let list: Value = serde_json::from_slice(&list.stdout).unwrap();
        assert_eq!(list["messages"].as_array().unwrap().len(), 3, "{fault}");
    }
}
