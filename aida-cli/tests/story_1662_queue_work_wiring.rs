// Binary-driving e2e suite; Linux-only like its siblings (BUG-688).
#![cfg(target_os = "linux")]
//! STORY-1662 (TASK-2154): the standalone implementer launch exercised
//! through `aida queue work`, not by calling the launcher module directly —
//! the `is_standalone_implementer` dispatch, the concurrency slot taken
//! before any setup, the launch-authority record, the outcome line and exit
//! code, and no manual-continuation hint for an outcome.
// trace:STORY-1662 | ai:claude

#[path = "support/test_git.rs"]
mod test_git;

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::Command;

mod support;

fn aida(repo: &Path, home: &Path, bin_dir: &Path) -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_aida"));
    cmd.current_dir(repo);
    cmd.env("HOME", home);
    cmd.env("AIDA_HOME", home);
    cmd.env("AIDA_TELEMETRY", "0");
    cmd.env_remove("AIDA_OS_WRAP");
    cmd.env_remove("AIDA_CONTAINED");
    let path = std::env::join_paths(
        std::iter::once(bin_dir.to_path_buf())
            .chain(std::env::split_paths(&std::env::var_os("PATH").unwrap())),
    )
    .unwrap();
    cmd.env("PATH", path);
    for key in [
        "AIDA_SESSION_ROLE",
        "AIDA_SESSION_GRANT",
        "AIDA_PERMISSION_MODE",
        "AIDA_AGENT_OUTPUT",
        "AIDA_HEADLESS_VENDOR",
        "AIDA_AGENT_MODEL",
        "AIDA_AGENT_CMD",
        "AIDA_REVIEW_VERDICT_FILE",
        "AIDA_AGENT_NAME",
        "AIDA_AGENT_TYPE",
        "AIDA_SESSION_ID",
    ] {
        cmd.env_remove(key);
    }
    cmd
}

fn git(repo: &Path, args: &[&str]) -> String {
    let out = test_git::git_command()
        .current_dir(repo)
        .args(args)
        .output()
        .expect("run git");
    assert!(out.status.success(), "git {args:?} failed");
    String::from_utf8_lossy(&out.stdout).into_owned()
}

struct Fixture {
    _tmp: tempfile::TempDir,
    base: PathBuf,
    repo: PathBuf,
    home: PathBuf,
    bin: PathBuf,
    spec: String,
}

/// A Claude-enabled project with one approved spec. The fake `claude` on
/// PATH runs `claude_body`. `config_extra` is appended to the project config.
fn fixture(claude_body: &str, config_extra: &str) -> Fixture {
    typed_fixture(claude_body, config_extra, "story")
}

// trace:BUG-3105 | ai:codex
fn typed_fixture(claude_body: &str, config_extra: &str, kind: &str) -> Fixture {
    use std::os::unix::fs::PermissionsExt;
    let tmp = tempfile::tempdir().unwrap();
    let base = tmp.path().canonicalize().unwrap();
    let repo = base.join("repo");
    let home = base.join("home");
    let bin = base.join("bin");
    for dir in [&repo, &home, &bin] {
        std::fs::create_dir_all(dir).unwrap();
    }
    support::contained_lane_host(&home, &bin);
    let claude = bin.join("claude");
    std::fs::write(
        &claude,
        support::fake_claude_with_preflight(support::SUCCESSFUL_BASH_PREFLIGHT, claude_body),
    )
    .unwrap();
    std::fs::set_permissions(&claude, std::fs::Permissions::from_mode(0o755)).unwrap();
    // Hermetic forge: PR metadata lookups fail fast instead of reaching GitHub.
    let gh = bin.join("gh");
    std::fs::write(&gh, "#!/bin/sh\nexit 1\n").unwrap();
    std::fs::set_permissions(&gh, std::fs::Permissions::from_mode(0o755)).unwrap();

    git(&repo, &["init", "-q", "-b", "main"]);
    // trace:BUG-2017 | ai:codex — explicit positive global-ID fixture.
    test_git::enroll_synthetic_home(&repo);
    // The allocation reader refuses shared writes, independently of runner umask.
    // trace:STORY-2660 | ai:codex
    let common = aida_core::allocation_authority::common_dir(&repo).unwrap();
    std::fs::set_permissions(
        common.join(aida_core::allocation_authority::CONFIG_FILE),
        std::fs::Permissions::from_mode(0o600),
    )
    .unwrap();
    git(&repo, &["config", "user.email", "t@t.t"]);
    git(&repo, &["config", "user.name", "t"]);
    git(&repo, &["commit", "-q", "--allow-empty", "-m", "init"]);
    let init = aida(&repo, &home, &bin)
        .args([
            "init",
            "--no-skills",
            "--no-hooks",
            "--no-agent-config",
            "--no-roles",
        ])
        .output()
        .unwrap();
    assert!(init.status.success(), "{init:?}");
    // These stub launches need space for fixture files only.
    std::fs::write(
        repo.join(".aida/config.toml"),
        format!(
            "[agents]\nenabled = [\"claude\"]\n[doctor.disk_headroom]\nmin_free_gib = 1\n{config_extra}"
        ),
    )
    .unwrap();

    let advisor = support::ensure_seat(&home, &repo, "advisor", &["implementer", "reviewer"])
        .expect("initialized");
    let add = aida(&repo, &home, &bin)
        .env("AIDA_SESSION_ROLE", "advisor")
        .env("AIDA_SESSION_GRANT", &advisor)
        .args([
            "add",
            "--type",
            kind,
            "--status",
            "approved",
            "--title",
            "standalone implementer wiring",
        ])
        .output()
        .unwrap();
    assert!(add.status.success(), "{add:?}");
    let stdout = String::from_utf8_lossy(&add.stdout);
    let spec = stdout
        .split(|c: char| c.is_whitespace() || c == ',')
        .find(|t| t.starts_with(&format!("{}-", kind.to_ascii_uppercase())))
        .unwrap_or_else(|| panic!("no spec id in {stdout}"))
        .to_string();
    // Settle the per-command bookkeeping every invocation writes, so the
    // snapshots compare pickup state only.
    let settle = aida(&repo, &home, &bin)
        .args(["queue", "list", "--all"])
        .output()
        .unwrap();
    assert!(settle.status.success(), "{settle:?}");
    Fixture {
        _tmp: tmp,
        base,
        repo,
        home,
        bin,
        spec,
    }
}

/// Every file under the fixture (outside git's object database, whose
/// externally visible effects — refs and worktrees — are captured separately),
/// plus refs and the worktree list. Byte-identical before and after a refusal
/// means no status, queue, branch, worktree, lease, manifest or grant write.
fn snapshot(fx: &Fixture) -> BTreeMap<String, Vec<u8>> {
    fn walk(root: &Path, dir: &Path, out: &mut BTreeMap<String, Vec<u8>>) {
        for entry in std::fs::read_dir(dir).unwrap().flatten() {
            let path = entry.path();
            let ft = entry.file_type().unwrap();
            if ft.is_dir() {
                if entry.file_name() == ".git" {
                    continue;
                }
                walk(root, &path, out);
            } else if ft.is_file() {
                // SQLite's `-shm` is the volatile WAL index (reader marks,
                // rebuilt from the WAL), not state. The cache keeps it on disk
                // (SQLITE_FCNTL_PERSIST_WAL), so any reader rewrites it. The
                // `.db` and `-wal` files stay in the snapshot.
                // trace:BUG-1929 | ai:claude
                if path.extension().is_some_and(|e| e == "db-shm") {
                    continue;
                }
                let rel = path.strip_prefix(root).unwrap().display().to_string();
                out.insert(rel, std::fs::read(&path).unwrap());
            }
        }
    }
    let mut out = BTreeMap::new();
    walk(&fx.base, &fx.base, &mut out);
    out.insert(
        "<git refs>".into(),
        git(&fx.repo, &["for-each-ref"]).into_bytes(),
    );
    out.insert(
        "<git worktrees>".into(),
        git(&fx.repo, &["worktree", "list", "--porcelain"]).into_bytes(),
    );
    out
}

fn assert_unchanged(before: &BTreeMap<String, Vec<u8>>, after: &BTreeMap<String, Vec<u8>>) {
    let changed: Vec<&String> = before
        .keys()
        .chain(after.keys())
        .filter(|k| before.get(*k) != after.get(*k))
        .collect();
    assert!(changed.is_empty(), "refusal mutated state: {changed:?}");
}

/// A refused start may mail its one dispatcher notice: one new mailbox message
/// with that subject, the mailbox source id and one appended event line.
/// Everything else stays byte-identical. trace:STORY-2690 | ai:claude
fn assert_only_refusal_notice(old: &BTreeMap<String, Vec<u8>>, mut new: BTreeMap<String, Vec<u8>>) {
    let mut old = old.clone();
    let mail = new
        .keys()
        .filter(|k| k.starts_with("repo/.aida/mailbox/") && k.ends_with(".json"));
    let mail: Vec<_> = mail.filter(|k| !old.contains_key(*k)).cloned().collect();
    assert_eq!(mail.len(), 1, "one refusal notice: {mail:?}");
    let msg: serde_json::Value = serde_json::from_slice(&new.remove(&mail[0]).unwrap()).unwrap();
    assert_eq!(msg["subject"], "Lane refused before start", "{msg}");
    let [id, ev] = ["repo/.aida/mailbox/.source-id", "repo/.aida/events.jsonl"].map(String::from);
    let _ = (old.remove(&id), new.remove(&id));
    let (was, now) = (
        old.remove(&ev).unwrap_or_default(),
        new.remove(&ev).unwrap_or_default(),
    );
    let added = now
        .strip_prefix(was.as_slice())
        .expect("events.jsonl only appends");
    let lines = added.iter().filter(|b| **b == b'\n').count();
    assert_eq!(lines, 1, "one event line: {added:?}");
    assert_unchanged(&old, &new);
}

fn launch(fx: &Fixture, grant: &str) -> (Option<i32>, String, String) {
    let out = aida(&fx.repo, &fx.home, &fx.bin)
        .env("AIDA_SESSION_ROLE", "advisor")
        .env("AIDA_SESSION_PURPOSE", "advise")
        .env("AIDA_SESSION_GRANT", grant)
        .args([
            "queue",
            "work",
            &fx.spec,
            "--role",
            "implementer",
            "--no-human",
            "--no-pull",
        ])
        .output()
        .unwrap();
    (
        out.status.code(),
        String::from_utf8_lossy(&out.stdout).into_owned(),
        String::from_utf8_lossy(&out.stderr).into_owned(),
    )
}

/// A launch past the concurrency cap exits 34 before any setup: no lease,
/// worktree, queue row, status change or manifest.
// trace:STORY-1662.AC7 | ai:claude
// trace:STORY-1662.AC11 | ai:claude
#[test]
fn cap_refusal_exits_34_and_leaves_no_lease_worktree_or_queue_row() {
    let fx = fixture("exit 97", "[queue]\nstandalone_implementer_cap = 1\n");
    // One live launcher (this test process) already holds the only slot.
    let slots = fx.home.join(".aida/standalone-implementers");
    std::fs::create_dir_all(&slots).unwrap();
    std::fs::write(slots.join(".lock"), "").unwrap();
    std::fs::write(
        slots.join(format!("{}.json", std::process::id())),
        format!(
            "{{\"pid\":{},\"spec\":\"STORY-OTHER\"}}",
            std::process::id()
        ),
    )
    .unwrap();
    let grant = support::grant_seat(&fx.home, &fx.repo, "advisor", &["reviewer"]);
    let before = snapshot(&fx);
    let (code, stdout, stderr) = launch(&fx, &grant);
    assert_eq!(code, Some(34), "exit {code:?}: {stdout}{stderr}");
    // Piped stdout is agent mode, so the refusal may land on either channel.
    let text = format!("{stdout}{stderr}");
    assert!(text.contains("the cap is 1"), "{text}");
    assert!(
        !text.contains("manual continuation"),
        "a cap refusal set nothing up to continue: {text}"
    );
    let mut after = snapshot(&fx);
    // Admission receipts are the only permitted refusal write. Validate them
    // before excluding them from the setup-state comparison. trace:STORY-2690 | ai:codex
    let receipts: Vec<_> = after
        .keys()
        .filter(|path| {
            path.contains("/.aida/lane-results/") || path.starts_with(".aida/lane-results/")
        })
        .cloned()
        .collect();
    assert_eq!(receipts.len(), 1, "one admission receipt: {receipts:?}");
    for path in receipts {
        let receipt: serde_json::Value =
            serde_json::from_slice(&after.remove(&path).unwrap()).unwrap();
        assert_eq!(receipt["spec"], fx.spec);
        assert_eq!(receipt["result"], "refused-before-start");
        assert_eq!(receipt["started"], false);
    }
    assert_only_refusal_notice(&before, after);
}

/// The full wiring: dispatch to the standalone launcher, the outcome line
/// and its exit code, the launch-authority record naming why a granted
/// advisor's child runs at baseline, and no manual-continuation hint.
// trace:STORY-1662.AC5 | ai:claude
// trace:STORY-1662.AC11 | ai:claude
#[test]
fn punting_child_exits_32_through_queue_work_with_authority_recorded() {
    let fx = fixture(
        "printf '%s' '{\"spec\":\"X\",\"category\":\"design-fork\",\"detail\":\"pick a schema\"}' \
         > \"$AIDA_PUNT_SIGNAL_FILE\"\nexit 0",
        "",
    );
    let grant = support::grant_seat(&fx.home, &fx.repo, "advisor", &["reviewer"]);
    let (code, stdout, stderr) = launch(&fx, &grant);
    assert_eq!(code, Some(32), "{stdout}{stderr}");
    assert!(
        stdout.lines().any(|l| l.starts_with("implementer: punted")),
        "{stdout}"
    );
    assert!(
        !format!("{stdout}{stderr}").contains("manual continuation"),
        "an outcome is not a failed setup: {stdout}{stderr}"
    );
    let ledger = std::fs::read_to_string(fx.repo.join(".aida/review-authorship.jsonl")).unwrap();
    assert!(
        ledger.contains("\"grant\":\"baseline\"") && ledger.contains("launcher-did-not-delegate"),
        "{ledger}"
    );
    // The slot is released when the launcher returns.
    let held = std::fs::read_dir(fx.home.join(".aida/standalone-implementers"))
        .map(|d| {
            d.flatten()
                .filter(|e| e.path().extension().is_some_and(|x| x == "json"))
                .count()
        })
        .expect("host-wide slot directory must have been created");
    assert_eq!(held, 0, "the concurrency slot outlived the launch");
}

// trace:TASK-4399 | ai:codex
const RECORD_PICKUP_PROMPT: &str = r#"
set -e
# The headless pickup prompt is the trailing argument.
for prompt do :; done
printf '%s' "$prompt" > "${0%/*}/pickup-prompt"
printf '%s' '{"spec":"X","category":"design-fork","detail":"recorded pickup prompt"}' \
    > "$AIDA_PUNT_SIGNAL_FILE"
"#;

fn advisor_command(fx: &Fixture, grant: &str, args: &[&str]) {
    let out = aida(&fx.repo, &fx.home, &fx.bin)
        .env("AIDA_SESSION_ROLE", "advisor")
        .env("AIDA_SESSION_PURPOSE", "advise")
        .env("AIDA_SESSION_GRANT", grant)
        .args(args)
        .output()
        .unwrap();
    assert!(out.status.success(), "{args:?}: {out:?}");
}

fn received_pickup_prompt(fx: &Fixture, grant: &str) -> String {
    let (code, stdout, stderr) = launch(fx, grant);
    assert_eq!(code, Some(32), "{stdout}{stderr}");
    std::fs::read_to_string(fx.bin.join("pickup-prompt"))
        .unwrap_or_else(|err| panic!("read fake vendor prompt: {err}\n{stdout}{stderr}"))
}

// trace:TASK-4399.AC1 | ai:codex
#[test]
fn pickup_delivers_newest_rework_ruling_first() {
    let fx = fixture(RECORD_PICKUP_PROMPT, "");
    let grant = support::grant_seat(&fx.home, &fx.repo, "advisor", &["reviewer"]);
    let older = "older-rework-ruling-marker";
    let newest = "newest-rework-ruling-marker";
    for ruling in [older, newest] {
        advisor_command(
            &fx,
            &grant,
            &["queue", "rework", &fx.spec, "--ruling", ruling],
        );
    }

    let prompt = received_pickup_prompt(&fx, &grant);
    let newest_at = prompt
        .find(newest)
        .unwrap_or_else(|| panic!("missing newest ruling in received prompt:\n{prompt}"));
    if let Some(older_at) = prompt.find(older) {
        assert!(newest_at < older_at, "older ruling came first:\n{prompt}");
    }
}

// trace:TASK-4399.AC1 | ai:codex
#[test]
fn pickup_delivers_comment_only_ruling() {
    let fx = fixture(RECORD_PICKUP_PROMPT, "");
    let grant = support::grant_seat(&fx.home, &fx.repo, "advisor", &["reviewer"]);
    let ruling = "ADVISOR RULING: comment-only-ruling-marker";
    advisor_command(&fx, &grant, &["comment", "add", &fx.spec, ruling]);

    let prompt = received_pickup_prompt(&fx, &grant);
    assert!(
        prompt.contains(ruling),
        "missing spec comment in received prompt:\n{prompt}"
    );
}

// trace:STORY-2660 | ai:codex
#[test]
fn host_capacity_doctor_reads_real_host_and_project_config() {
    let fx = fixture("exit 97", "[queue]\nstandalone_implementer_cap = 4\n");
    let observe = || {
        let out = aida(&fx.repo, &fx.home, &fx.bin)
            .args(["doctor", "--lane-capacity", "--json"])
            .output()
            .unwrap();
        assert!(out.status.success(), "{out:?}");
        serde_json::from_slice::<serde_json::Value>(&out.stdout).unwrap()
    };
    let project = observe();
    assert_eq!(project["cap"], 4);
    assert_eq!(project["cap_source"], "project");
    std::fs::create_dir_all(fx.home.join(".aida")).unwrap();
    std::fs::write(
        fx.home.join(".aida/host.toml"),
        "[queue]\nstandalone_implementer_cap = 8\n[lane_host]\nallow_ungranted = true\n",
    )
    .unwrap();
    let host = observe();
    assert_eq!(host["schema_version"], 1);
    assert_eq!(host["cap"], 8);
    assert_eq!(host["cap_source"], "host");
    assert!(host["nproc"].as_u64().unwrap() > 0);
    assert!(host["warnings"][0]
        .as_str()
        .unwrap()
        .contains("Legacy ungranted"));
    assert_eq!(host["occupied"], 0);
    assert_eq!(host["free"], 8);
}

// trace:STORY-2660 | ai:codex
#[test]
fn live_legacy_slot_refuses_before_setup() {
    let fx = fixture("exit 97", "");
    let slots = fx.repo.join(".aida/standalone-implementers");
    std::fs::create_dir_all(&slots).unwrap();
    std::fs::write(
        slots.join("live.json"),
        format!(
            "{{\"pid\":{},\"spec\":\"STORY-OTHER\"}}",
            std::process::id()
        ),
    )
    .unwrap();
    let grant = support::grant_seat(&fx.home, &fx.repo, "advisor", &["reviewer"]);
    let before = snapshot(&fx);
    let (code, stdout, stderr) = launch(&fx, &grant);
    assert_ne!(code, Some(0));
    assert!(format!("{stdout}{stderr}").contains("legacy checkout-local launcher"));
    let mut after = snapshot(&fx);
    // Admission receipts are the only permitted refusal write. Validate them
    // before excluding them from the setup-state comparison. trace:STORY-2690 | ai:codex
    let receipts: Vec<_> = after
        .keys()
        .filter(|path| {
            path.contains("/.aida/lane-results/") || path.starts_with(".aida/lane-results/")
        })
        .cloned()
        .collect();
    assert_eq!(receipts.len(), 1, "one admission receipt: {receipts:?}");
    for path in receipts {
        let receipt: serde_json::Value =
            serde_json::from_slice(&after.remove(&path).unwrap()).unwrap();
        assert_eq!(receipt["spec"], fx.spec);
        assert_eq!(receipt["result"], "refused-before-start");
        assert_eq!(receipt["started"], false);
    }
    assert_only_refusal_notice(&before, after);
}

// trace:BUG-3105 | ai:codex
#[cfg(target_os = "linux")]
fn ran_in_private_namespace() -> bool {
    // Abstract sockets belong to a network namespace. Occupy the fixture pool
    // without competing with other tests or live launchers on this host.
    let namespace = std::fs::read_link("/proc/self/ns/net").unwrap();
    let env = aida_core::exec_context::Environment::capture();
    if let Some(parent_namespace) = env.get("AIDA_TEST_PARENT_NETNS") {
        assert_ne!(namespace.as_os_str(), parent_namespace);
    } else {
        let test_name = std::thread::current().name().unwrap().to_owned();
        let status = Command::new("unshare")
            .args(["--user", "--map-current-user", "--net", "--"])
            .arg(std::env::current_exe().unwrap())
            .args(["--exact", &test_name, "--nocapture"])
            .env("AIDA_TEST_PARENT_NETNS", namespace)
            .status()
            .unwrap();
        assert!(
            status.success(),
            "private network namespace fixture failed: {status}"
        );
        return true;
    }
    false
}

// trace:BUG-b6b1278890774ef993d2ebc327862470-501.AC1 | ai:codex
#[test]
#[cfg(target_os = "linux")]
fn bug_2740_sync_pulls_while_pickup_waits_before_its_own_pull_and_claim() {
    use std::os::linux::net::SocketAddrExt;
    use std::os::unix::net::{SocketAddr, UnixDatagram};
    use std::time::{Duration, Instant};

    if ran_in_private_namespace() {
        return;
    }

    let fx = fixture("exit 47", "");
    let grant =
        support::grant_seat_for(&fx.home, &fx.repo, "fixture-user", "advisor", &["reviewer"]);
    let fixture_cli = || {
        let mut command = Command::new(env!("CARGO_BIN_EXE_aida"));
        command
            .env_clear()
            .current_dir(&fx.repo)
            .env("HOME", &fx.home)
            .env("AIDA_HOME", &fx.home)
            .env("AIDA_USER", "fixture-user")
            .env(
                "PATH",
                std::env::join_paths([fx.bin.as_path(), Path::new("/usr/bin"), Path::new("/bin")])
                    .unwrap(),
            )
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_ALLOW_PROTOCOL", "file")
            .env("AIDA_STORE_LOCK_TIMEOUT_SECS", "2");
        command
    };
    let store = fx.repo.join(".aida-store");
    let remote = fx.base.join("origin.git");
    git(&fx.base, &["init", "--bare", remote.to_str().unwrap()]);
    git(
        &fx.repo,
        &["remote", "add", "origin", remote.to_str().unwrap()],
    );
    git(&store, &["add", "-A"]);
    git(&store, &["commit", "--allow-empty", "-m", "settle fixture"]);
    git(&store, &["push", "origin", "HEAD"]);
    let original = git(&store, &["rev-parse", "HEAD"]);
    let worktrees = git(&fx.repo, &["worktree", "list", "--porcelain"]);
    let store_status = git(&store, &["status", "--porcelain"]);
    let refs = git(&fx.repo, &["for-each-ref", "refs/heads"]);
    // Advance only the fixture remote. A premature pickup sync would acquire
    // this commit before the independent sync has even started.
    git(
        &fx.base,
        &[
            "clone",
            "-b",
            "aida-store",
            remote.to_str().unwrap(),
            "peer",
        ],
    );
    let peer = fx.base.join("peer");
    std::fs::write(peer.join("sync-marker"), "remote change").unwrap();
    git(&peer, &["add", "sync-marker"]);
    git(
        &peer,
        &[
            "-c",
            "user.name=test",
            "-c",
            "user.email=t@t.t",
            "commit",
            "-m",
            "remote change",
        ],
    );
    git(&peer, &["push", "origin", "HEAD"]);

    let settings: toml::Value = std::fs::read_to_string("/etc/aida/lanes.toml")
        .unwrap_or_default()
        .parse()
        .unwrap();
    let count = settings
        .get("lanes")
        .and_then(|lanes| lanes.get("max_concurrent_cold_starts"))
        .and_then(|count| count.as_integer())
        .unwrap_or(2);
    let holders: Vec<_> = (0..count)
        .map(|index| {
            let address =
                SocketAddr::from_abstract_name(format!("aida-lane-cold-start-v1.{index}")).unwrap();
            UnixDatagram::bind_addr(&address).unwrap()
        })
        .collect();
    struct Waiter(std::process::Child);
    impl Drop for Waiter {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }
    let log = fx.base.join("pickup.log");
    let mut pickup = Waiter(
        fixture_cli()
            .env("AIDA_SESSION_ROLE", "advisor")
            .env("AIDA_SESSION_GRANT", grant)
            .args([
                "queue",
                "work",
                &fx.spec,
                "--role",
                "implementer",
                "--no-human",
            ])
            .stderr(std::fs::File::create(&log).unwrap())
            .spawn()
            .unwrap(),
    );
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        let output = std::fs::read_to_string(&log).unwrap();
        if output.contains("lane launch queued:") {
            break;
        }
        if pickup.0.try_wait().unwrap().is_some() || Instant::now() >= deadline {
            panic!("pickup did not queue: {output}");
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    assert_eq!(git(&store, &["rev-parse", "HEAD"]), original);
    assert!(!store.join("sync-marker").exists());
    assert_eq!(git(&store, &["status", "--porcelain"]), store_status);
    assert_eq!(git(&fx.repo, &["for-each-ref", "refs/heads"]), refs);
    assert_eq!(
        git(&fx.repo, &["worktree", "list", "--porcelain"]),
        worktrees
    );
    let leases = aida_core::liveness::leases_dir(&fx.repo);
    if leases.try_exists().unwrap() {
        assert!(leases.read_dir().unwrap().next().is_none());
    }
    let sync = fixture_cli()
        .args(["db", "sync", "--pull"])
        .output()
        .unwrap();
    assert!(sync.status.success(), "{sync:?}");
    assert_eq!(
        std::fs::read_to_string(store.join("sync-marker")).unwrap(),
        "remote change"
    );
    assert!(pickup.0.try_wait().unwrap().is_none());
    drop(pickup);
    drop(holders);
}

// trace:BUG-3105 | ai:codex
#[test]
fn bug_3105_cli_keeps_work_and_status() {
    if ran_in_private_namespace() {
        return;
    }
    for kind in ["story", "spike", "live"] {
        let forge = if kind == "live" { "github" } else { "pure-git" };
        let fx = typed_fixture(
            r#"if test -f "${0%/*}/spec"; then
  git -c maintenance.auto=false -c gc.auto=0 commit --allow-empty -m "test: proof (Refs $(cat "${0%/*}/spec"))" || exit 1
  echo "$AIDA_STANDALONE_IMPLEMENTER" > "${0%/*}/id"
  echo "$PWD" > "${0%/*}/ready"
  timeout 60 sh -c 'until test -f "$1"; do sleep .1; done' sh "${0%/*}/release"
  exit $?
fi
for prompt do :; done
printf '%s' "$prompt" > "${0%/*}/orders"
echo proof > proof.txt
"#,
            &format!("\n[forge]\nprovider = \"{forge}\"\n[contained]\nseat_tree = \"worktree\"\n"),
            if kind == "live" { "story" } else { kind },
        );
        let repo = &fx.repo;
        let grant = support::grant_seat(&fx.home, repo, "advisor", &["implementer"]);
        if kind == "spike" {
            advisor_command(&fx, &grant, &["edit", &fx.spec, "--mode", "drain"]);
        }
        std::fs::write(repo.join("Cargo.toml"), "[profile.agent]\n").unwrap();
        std::fs::write(repo.join("Makefile"), "check-ci-fast:\n").unwrap();
        git(
            repo,
            &["add", "Cargo.toml", "Makefile", ".aida/config.toml"],
        );
        git(repo, &["commit", "-qm", "project"]);
        let remote = fx.base.join("remote.git");
        git(repo, &["init", "--bare", remote.to_str().unwrap()]);
        git(repo, &["remote", "add", "origin", remote.to_str().unwrap()]);
        git(repo, &["push", "-q", "origin", "main"]);
        let refs = git(&remote, &["show-ref"]);
        let command = || aida(repo, &fx.home, &fx.bin);
        let show = || {
            let out = command()
                .args(["show", &fx.spec, "--comments"])
                .output()
                .unwrap();
            assert!(out.status.success(), "{out:?}");
            String::from_utf8(out.stdout).unwrap()
        };
        assert!(show().contains("status: approved"));
        let mut pickup = command();
        pickup
            .env("AIDA_SESSION_ROLE", "advisor")
            .env("AIDA_SESSION_PURPOSE", "advise")
            .env("AIDA_SESSION_GRANT", grant)
            .args([
                "queue",
                "work",
                &fx.spec,
                "--role",
                "implementer",
                "--no-human",
                "--no-publish",
            ]);
        if kind == "live" {
            bug_3105_live_pr_ship(&fx, &remote, pickup, &refs);
            continue;
        }
        let result = pickup.output().unwrap();
        assert!(result.status.success(), "{result:?}");
        let stdout = String::from_utf8(result.stdout).unwrap();
        let seat = stdout
            .lines()
            .find_map(|l| {
                l.strip_prefix("implementer: kept reason=no-publish uncommitted=1 commits=0 seat=")
            })
            .unwrap_or_else(|| panic!("{stdout}"));
        assert!(Path::new(seat).join("proof.txt").is_file());
        assert_eq!(refs, git(&remote, &["show-ref"]));
        let after = show();
        assert!(after.contains("status: approved"), "{after}");
        let comment = after
            .lines()
            .find(|l| l.contains("Lane ended without publishing"))
            .unwrap();
        assert!(comment.contains(Path::new(seat).file_name().unwrap().to_str().unwrap()));
        assert!(comment.contains("uncommitted=1 commits=0") && !comment.contains('/'));
        let prompt = std::fs::read_to_string(fx.bin.join("orders")).unwrap();
        assert!(prompt.contains(&format!("aida show {} --full", fx.spec)));
        assert!(prompt.contains("aida lane job run"));
        for forbidden in [
            "/aida-pickup",
            "git push",
            "gh pr create",
            "aida ship",
            "open the PR",
            "In Progress",
            "final gate",
            "commit it",
        ] {
            assert!(!prompt.contains(forbidden), "{prompt}");
        }
    }
}

// trace:BUG-3105 | ai:codex
fn bug_3105_live_pr_ship(fx: &Fixture, remote: &Path, mut pickup: Command, before: &str) {
    use std::time::{Duration, Instant};
    git(&fx.repo, &["remote", "set-head", "origin", "main"]);
    std::fs::write(fx.bin.join("spec"), &fx.spec).unwrap();
    std::fs::write(
        fx.bin.join("gh"),
        r#"#!/bin/sh
echo "$@" >> "${0%/*}/calls"
case "$1 $2" in
  "pr create") echo https://github.com/test/project/pull/42 ;;
  *) exit 0 ;;
esac
"#,
    )
    .unwrap();
    let calls = || std::fs::read_to_string(fx.bin.join("calls")).unwrap();
    let lane = std::thread::spawn(move || pickup.output().unwrap());
    let ready = fx.bin.join("ready");
    let deadline = Instant::now() + Duration::from_secs(30);
    while !ready.exists() && !lane.is_finished() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(20));
    }
    let seat = std::fs::read_to_string(ready).map(|s| PathBuf::from(s.trim()));
    let run = |tree: &Path, args: &[&str]| aida(tree, &fx.home, &fx.bin).args(args).output();
    let refused = seat.as_ref().map(|s| run(s, &["pr", "ship"]));
    std::fs::File::create(fx.bin.join("release")).unwrap();
    let result = lane.join().unwrap();
    assert!(result.status.success(), "{result:?}");
    let refused = refused.unwrap().unwrap();
    assert!(!refused.status.success());
    let message = "This lane is running with --no-publish, so publication is refused.";
    assert!(
        String::from_utf8_lossy(&refused.stdout).contains(message),
        "{refused:?}"
    );
    assert_eq!(before, git(remote, &["show-ref"]));
    assert!(!calls().contains("pr create"));
    let tree = seat.as_ref().unwrap();
    let opened = run(tree, &["pr", "ship"]).unwrap();
    assert!(calls().contains("pr create"), "{opened:?}");
    let id = std::fs::read_to_string(fx.bin.join("id")).unwrap();
    let lock = format!(".aida/sessions/{}.no-publish.lock", id.trim());
    std::fs::File::create(fx.repo.join(lock)).unwrap();
    let shipped = run(tree, &["ship", "--no-merge"]).unwrap();
    assert!(shipped.status.success(), "{shipped:?}");
    assert_eq!(calls().matches("pr create").count(), 2);
    assert_ne!(before, git(remote, &["show-ref"]));
}
