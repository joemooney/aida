#![cfg(target_os = "linux")]
//! Linux process fixtures: actual kernel PID/start identity, no simulated age waits.
// trace:BUG-1683 | ai:codex
#[path = "support/test_git.rs"]
mod test_git;

use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};

// STORY-1473 / ADR-66: env roles confer no authority; the fixture rides a
// validated advisor seat grant (delegating the launch seats) instead.
mod support;

/// Hang guard for each fixture `aida` invocation. It exists only to stop a
/// launch route that slipped past the drain-lock gate (a real drive or a
/// `--watch` loop) from hanging the suite. It is not a speed budget.
///
/// BUG-1966: the old 30 s guard made this test flaky under load. The commands
/// that build a fresh SQLite cache are the fixture `add` and the sibling
/// clone's first `queue work`. Each makes ~35 fsyncs, about 4 s on an idle
/// host. With two `cargo test --workspace` lanes saturating the disk they ran
/// past 30 s, and `timeout` killed them with exit 124. The `add` was killed
/// mid-write (the line-84 failure). The sibling's `queue work` had already
/// hit the gate and printed the "proceeding" warning. It was killed while its
/// cache connection closed (checkpoint fsyncs) and before the refusal reached
/// stderr: the "missed holder gate" failure. The gate itself was never
/// skipped. Injecting fsync delay with `strace` reproduces both failures
/// exactly.
// trace:BUG-1966 | ai:claude
const HANG_GUARD_SECS: &str = "600";

struct Holder(Child);
impl Drop for Holder {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}
fn git(repo: &Path, args: &[&str]) {
    let out = test_git::git_command()
        .current_dir(repo)
        .args(args)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}
fn script(path: &Path, body: &str) {
    std::fs::write(path, body).unwrap();
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
}
struct Fixture {
    _tmp: tempfile::TempDir,
    repo: PathBuf,
    sibling: PathBuf,
    home: PathBuf,
    bin: PathBuf,
    sentinel: PathBuf,
    spec: String,
}
impl Fixture {
    fn run(&self, cwd: &Path, args: &[&str]) -> Output {
        let mut cmd = Command::new("timeout");
        cmd.args([
            "--kill-after=10",
            HANG_GUARD_SECS,
            env!("CARGO_BIN_EXE_aida"),
        ])
        .args(args)
        .current_dir(cwd)
        .env_clear()
        .env("PATH", format!("{}:/usr/bin:/bin", self.bin.display()))
        .env("HOME", &self.home)
        .env("TMPDIR", self._tmp.path())
        .env("AIDA_USER", "fixture")
        .env("AIDA_SESSION_ROLE", "advisor");
        // ADR-66: the role env is only a hint; the advisor-gated steps ride a
        // validated seat grant delegating the launchable seats (set after
        // env_clear so it survives). trace:STORY-1473 | ai:claude
        if let Some(grant) = support::ensure_seat_for(
            &self.home,
            &self.repo,
            "fixture",
            "advisor",
            &["implementer", "reviewer"],
        ) {
            cmd.env("AIDA_SESSION_GRANT", grant);
        }
        let out = cmd
            .env("AIDA_HEADLESS", "1")
            .env("AIDA_NO_HUMAN_ACKNOWLEDGED", "1")
            .env("AIDA_TELEMETRY", "0")
            .env("AIDA_DRAIN_LOCK_STALE_SECS", "0")
            .env("AIDA_OUTPUT_FORMAT", "human")
            .env("SENTINEL", &self.sentinel)
            .output()
            .unwrap();
        // A guard kill truncates the output, so a later assertion would
        // misreport it as a missed gate. Name the kill instead.
        // trace:BUG-1966 | ai:claude
        assert!(
            !matches!(out.status.code(), Some(124) | Some(137)),
            "{cwd:?} {args:?}: killed by the {HANG_GUARD_SECS}s hang guard ({}): {}{}",
            out.status,
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        out
    }
    fn ok(&self, args: &[&str]) -> String {
        let out = self.run(&self.repo, args);
        let text = format!(
            "{}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(out.status.success(), "{args:?} ({}): {text}", out.status);
        text
    }
    fn new() -> Self {
        // Keep synthetic repositories outside the enclosing private seat clone,
        // whose production Git refusal also covers descendant paths.
        // trace:STORY-2642 | ai:codex
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        let mut f = Self {
            _tmp: tmp,
            repo: root.join("repo"),
            sibling: root.join("sibling"),
            home: root.join("home"),
            bin: root.join("bin"),
            sentinel: root.join("launched"),
            spec: String::new(),
        };
        for p in [&f.repo, &f.home, &f.bin] {
            std::fs::create_dir_all(p).unwrap();
        }
        support::contained_lane_host(&f.home, &f.bin);
        git(&f.repo, &["init", "-q", "-b", "main"]);
        // trace:BUG-2017 | ai:codex — this fixture owns a synthetic TempDir.
        // Confine authority to that guard, never the real clone.
        let common = aida_core::allocation_authority::common_dir(&f.repo).unwrap();
        assert!(common.starts_with(&root));
        use std::io::Write;
        std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(common.join(aida_core::allocation_authority::CONFIG_FILE))
            .unwrap()
            .write_all(b"version=1\nauthoritative=true\n")
            .unwrap();
        git(&f.repo, &["config", "user.email", "fixture@example.com"]);
        git(&f.repo, &["config", "user.name", "Lock fixture"]);
        git(&f.repo, &["commit", "-q", "--allow-empty", "-m", "fixture"]);
        f.ok(&[
            "init",
            // The fixture relies on committed scaffolding. trace:TASK-3952 | ai:claude
            "--commit",
            "--no-skills",
            "--no-hooks",
            "--no-agent-config",
            "--no-roles",
        ]);
        support::contained_lane_project(&f.repo);
        let added = f.ok(&[
            "add",
            "--type",
            "task",
            "--status",
            "Approved",
            "--title",
            "bounded fixture",
            "--tags",
            "batch:fixture,batch:second",
            "--description",
            "Implement a bounded fixture.\n\n## Acceptance\n- Targeted test passes.",
        ]);
        f.spec = added
            .split(|c: char| !c.is_ascii_alphanumeric() && c != '-')
            .find(|s| s.starts_with("TASK-") && s[5..].chars().all(|c| c.is_ascii_digit()))
            .expect("spec id")
            .into();
        f.ok(&["queue", "add", &f.spec, "--for", "implementer"]);
        git(
            &f.repo,
            &[
                "worktree",
                "add",
                "-q",
                "-b",
                "sibling",
                f.sibling.to_str().unwrap(),
            ],
        );
        // Burndown's queue union scans <cwd-root>/.aida-store directly. Attach
        // the shared spec store so its sibling preflight sees the queued task.
        // Runtime .aida directories/locks remain separate, exposing the old
        // queue-integrate root bypass rather than masking it with a lock link.
        std::os::unix::fs::symlink(f.repo.join(".aida-store"), f.sibling.join(".aida-store"))
            .unwrap();
        // Arm launch sentinels after init's capability/MCP setup probes. All
        // commands under test run with these stubs; no real agents are on PATH.
        for worker in ["claude", "codex", "agy", "gh", "glab"] {
            script(
                &f.bin.join(worker),
                "#!/bin/sh\nif [ \"$#\" -eq 1 ] && [ \"$1\" = --version ]; then echo fixture-1.0.0; exit 0; fi\necho worker:$0:$* >> \"$SENTINEL\"\nexit 93\n",
            );
        }
        script(&f.bin.join("git"), "#!/bin/sh\ncase \" $* \" in *' merge '*|*' rebase '*|*' push '*) echo merge:$* >> \"$SENTINEL\"; exit 94;; esac\nexec /usr/bin/git \"$@\"\n");
        // No origin: shared acquisition must report unavailable, never mask the local gate.
        assert!(!test_git::git_command()
            .current_dir(f.repo.join(".aida-store"))
            .args(["remote", "get-url", "origin"])
            .output()
            .unwrap()
            .status
            .success());
        f
    }
}

#[test]
fn two_hour_live_lock_blocks_all_launch_entry_points() {
    let f = Fixture::new();
    let mut holder = Holder(
        // Outlive any slow run: Drop kills it. trace:BUG-1966 | ai:claude
        Command::new("sleep")
            .arg("infinity")
            .stdin(Stdio::null())
            .spawn()
            .unwrap(),
    );
    let pid = holder.0.id();
    let identity = aida_core::liveness::process_start_identity(pid)
        .expect("Linux kernel start identity required");
    assert!(aida_core::liveness::process_identity_is_alive(
        pid,
        Some(&identity)
    ));
    let date = Command::new("date")
        .args(["-u", "-d", "2 hours ago", "+%Y-%m-%dT%H:%M:%SZ"])
        .output()
        .unwrap();
    assert!(date.status.success());
    let bytes = serde_json::to_vec(&serde_json::json!({"pid":pid,"pid_start_time":identity,"started_at_utc":String::from_utf8(date.stdout).unwrap().trim(),"command":"BUG-1683 independent fixture holder","host":"fixture"})).unwrap();
    let lock = f.repo.join(".aida/drain.lock");
    std::fs::write(&lock, &bytes).unwrap();
    let routes: Vec<Vec<&str>> = vec![
        vec!["queue", "work", &f.spec, "--auto-complete"],
        vec!["queue", "work", "--batch", "fixture", "--auto-complete"],
        vec![
            "queue",
            "work",
            "--batches",
            "fixture,second",
            "--auto-complete",
        ],
        vec!["queue", "work", "next2", "--auto-complete"],
        vec!["queue", "work", "--drain"],
        vec!["queue", "work", "PR-123", "--from-pr", "--auto-complete"],
        vec!["queue", "work", "--resume-drain", "--auto-complete"],
        vec!["burndown", "run", "--concurrency", "1", "--max", "1"],
        vec!["drain", "start", &f.spec],
        vec!["queue", "integrate"],
        vec!["queue", "integrate", "--watch"],
        vec!["integrate", "--run"],
        vec!["integrate", "--watch"],
    ];
    for cwd in [&f.repo, &f.sibling] {
        for args in &routes {
            let out = f.run(cwd, args);
            let text = format!(
                "{}{}",
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&out.stderr)
            );
            assert!(
                !out.status.success(),
                "{cwd:?} {args:?}: unexpected success: {text}"
            );
            assert!(
                text.contains(&format!("a drain is already running (pid {pid},"))
                    && text.contains("BUG-1683 independent fixture holder"),
                "{cwd:?} {args:?}: missed holder gate: {text}"
            );
            // The holder refusal must come before any host-resource probe, so
            // it never depends on the runner's free disk.
            // trace:BUG-b6b1278890774ef993d2ebc327862470-043 | ai:claude
            assert!(
                !text.contains("machine readiness"),
                "{cwd:?} {args:?}: resource probe ran before the holder gate: {text}"
            );
            if args[0] != "drain" {
                assert!(
                    text.contains("cross-clone coordination unavailable"),
                    "must exercise local-only gate: {text}"
                );
            }
            assert_eq!(std::fs::read(&lock).unwrap(), bytes, "{args:?}");
            assert!(
                !f.sentinel.exists(),
                "worker/merge sentinel for {args:?}: {}",
                std::fs::read_to_string(&f.sentinel).unwrap_or_default()
            );
            assert!(!f.sibling.join(".aida/drain.lock").exists());
            assert!(holder.0.try_wait().unwrap().is_none());
        }
    }
    let out = f.run(&f.repo, &["autoprogress"]);
    assert!(out.status.success());
    assert!(String::from_utf8_lossy(&out.stdout).contains("a drain is already running — skipping"));
    assert_eq!(std::fs::read(lock).unwrap(), bytes);
    assert!(!f.sentinel.exists());
}

/// The process test above passes on a host with ample disk whatever the
/// order, so pin it in the source: `burndown run` takes the drain lock (the
/// holder gate) before the machine-readiness probe.
// trace:BUG-b6b1278890774ef993d2ebc327862470-043 | ai:claude
#[test]
fn burndown_run_gates_on_the_drain_lock_before_machine_readiness() {
    let source = include_str!("../../aida-cli-lib/src/burndown_run.rs");
    let run = source
        .split_once("pub(crate) fn handle_burndown_run(")
        .expect("handle_burndown_run")
        .1;
    let lock = run
        .find("drain_lock::acquire_drain_lock_with_specs(")
        .expect("burndown run takes the drain lock");
    let probe = run
        .find("machine_readiness::probe(")
        .expect("burndown run probes machine readiness");
    assert!(
        lock < probe,
        "burndown run must refuse a held drain lock before probing host resources"
    );
}

/// Binding alias evidence: inspect actual dispatch bodies, paired with the
/// process fixtures at their independent queue-work/integrate boundaries.
// trace:BUG-1683 | ai:codex
// trace:TASK-3428 | ai:codex
#[test]
fn launch_aliases_delegate_to_the_tested_lock_boundaries() {
    fn body<'a>(source: &'a str, start: &str, end: &str) -> &'a str {
        source
            .split_once(start)
            .unwrap()
            .1
            .split_once(end)
            .unwrap()
            .0
    }
    fn ordered(source: &str, needles: &[&str]) {
        let mut remaining = source;
        for &needle in needles {
            remaining = remaining
                .split_once(needle)
                .unwrap_or_else(|| panic!("missing or out-of-order route: {needle}"))
                .1;
        }
    }
    let integrate = include_str!("../../aida-cli-lib/src/ps_integrate.rs");
    let drive = include_str!("../../aida-cli-lib/src/zen_drive_root.rs");
    let queue = include_str!("../../aida-cli-lib/src/queue_cmd/work.rs");
    let drain = include_str!("../../aida-cli-lib/src/drain_cmd.rs");
    let auto = include_str!("../../aida-cli-lib/src/autoprogress.rs");
    let shift = include_str!("../../aida-cli-lib/src/shift.rs");
    let zen = include_str!("../../aida-cli-lib/src/zen_drive.rs");
    ordered(
        body(
            integrate,
            "fn handle_integrate(opts:",
            "use std::collections::HashSet;",
        ),
        &[
            "if opts.run || opts.watch || opts.dry_run",
            "queue_cmd::handle_queue_integrate(",
            "opts.dry_run",
            "opts.watch",
        ],
    );
    ordered(
        body(drain, "fn handle_shelved_resume(", "fn handle_drain_start("),
        &[
            "Command::new(exe)",
            "\"queue\"",
            "\"work\"",
            "\"--auto-complete\"",
            "\"--from-pr\"",
            // BUG-1735 routed this spawn through the ETXTBSY retry, and
            // rustfmt's chain_width then split the receiver onto its own line.
            // Both needles are kept so the guard still binds the terminal call
            // to *this* command rather than to any `.status*()` in the body.
            // trace:BUG-1735 | ai:claude
            "let status = cmd",
            ".status_retrying_etxtbsy()",
        ],
    );
    ordered(
        body(drive, "fn run_do_drive(", "fn run_zen_drive("),
        &[
            "match effective",
            "ExecutionMode::Drain =>",
            "self_invoke(&[\"zen\", &display]",
            "ExecutionMode::Drive =>",
            "\"--auto-complete=through-ci\"",
        ],
    );
    ordered(
        body(drive, "fn run_zen_drive(", "fn zen_file_thought_as_draft("),
        &[
            "zen_drive::drive_args(",
            "crate::launch::control_child()?",
            "cmd.args(&args)",
            // trace:BUG-1735 | ai:claude — see the note above.
            "let status = cmd",
            ".status_retrying_etxtbsy()",
        ],
    );
    ordered(
        body(zen, "pub(crate) fn drive_args(", "///"),
        &["\"queue\"", "\"work\"", "\"--auto-complete\""],
    );
    ordered(
        body(
            auto,
            "pub(crate) fn handle_autoprogress(",
            "pub(crate) fn resolve_project(",
        ),
        &[
            "drain_lock::probe_lock(&root)",
            "return Ok(())",
            "match run_aida(",
            "\"queue\"",
            "\"work\"",
            "\"--auto-complete\"",
        ],
    );
    ordered(
        body(
            shift,
            "pub(crate) fn build_wave_argv(",
            "pub(crate) fn wave_max_tokens(",
        ),
        &[
            "\"queue\"",
            "\"work\"",
            "\"--batch\"",
            "\"--auto-complete\"",
        ],
    );
    ordered(
        shift,
        &[
            "report.argv = build_wave_argv(",
            "if live && all_pass",
            "exec.spawn_wave(&report.argv",
        ],
    );
    assert!(shift.contains("wave_command(&exe, argv, &project_root, log)?"));
    ordered(
        body(
            queue,
            "let _drain_guard = if *resume_dry_run",
            "// TASK-1003 / SPIKE-70",
        ),
        &[
            "find_main_worktree_root()?",
            "drain_lock::acquire_drain_lock(",
            "if *resume_drain",
            "handle_drain_resume(",
        ],
    );
}

/// What a PERSON reads when the hub refuses a claim and the claim can not be
/// taken back: the cause, the file and what to do, from the real commands.
// trace:BUG-3085 | ai:claude
#[test]
fn bug_3085_r4_refused_claim_commands_name_cause_file_and_next_step() {
    let mut f = Fixture::new();
    // Pushes reach the hub here; every agent stays a stub that only reports.
    script(
        &f.bin.join("git"),
        "#!/bin/sh\nexec /usr/bin/git -c maintenance.auto=false -c gc.auto=0 \"$@\"\n",
    );
    let store = f.repo.join(".aida-store");
    let hub = f.home.with_file_name("hub.git");
    git(&f.repo, &["init", "-q", "--bare", hub.to_str().unwrap()]);
    git(&store, &["remote", "add", "origin", hub.to_str().unwrap()]);
    git(&store, &["add", "-A"]);
    git(&store, &["commit", "-q", "--allow-empty", "-m", "fixture"]);
    git(&store, &["push", "-q", "-u", "origin", "HEAD:aida-store"]);
    git(&f.repo, &["push", "-q", "origin", "main"]);
    let spec = std::mem::take(&mut f.spec);
    let session = ["session", "start", "--owns", &spec, "--base", "main"];
    let commands: [(&str, &[&str]); 3] = [
        ("lease", &session),
        ("drain", &["queue", "integrate"]),
        ("solo", &["solo", "run"]),
    ];
    let claims = store.join("coordination");
    let file_of = |kind: &str| match kind {
        // The store's own name: the scope in small letters and its FNV-1a hash.
        "lease" => {
            let hash = spec.bytes().fold(0xcbf2_9ce4_8422_2325_u64, |h, b| {
                (h ^ u64::from(b)).wrapping_mul(0x0100_0000_01b3)
            });
            format!(
                "coordination/leases/{}-{hash:016x}.toml",
                spec.to_ascii_lowercase()
            )
        }
        lock => format!("coordination/{lock}.lock.toml"),
    };
    let hook = hub.join("hooks/pre-receive");
    let run = |args: &[&str]| {
        let out = f.run(&f.repo, args);
        let shown = String::from_utf8(out.stderr).unwrap();
        assert!(!out.status.success(), "{args:?} must fail: {shown}");
        shown
    };
    for (kind, args) in commands {
        let rel = file_of(kind);
        let file = store.join(&rel);
        for (ours, edit) in [
            (true, "echo '# pending' >>"),
            (false, "sed -i 's/^host = .*/host = \"peer\"/'"),
        ] {
            // Only the push of this claim is refused, after somebody changed it.
            script(
                &hook,
                &format!(
                    "#!/bin/sh\nread old new ref\nif git diff --name-only $old $new | grep -qx '{rel}'; then {edit} '{}'; exit 1; fi\n",
                    file.display()
                ),
            );
            let shown = run(args);
            assert!(shown.contains(&rel), "{kind} ours={ours}, file: {shown}");
            let cause = match (kind, ours) {
                ("lease", true) => "the store has other uncommitted changes",
                ("lease", false) => "claim rollback identity changed",
                _ => "claim push was rejected and its rollback failed",
            };
            assert!(shown.contains(cause), "{kind} ours={ours}, cause: {shown}");
            assert_eq!(shown.contains(" as held"), ours, "{kind}: {shown}");
            assert_eq!(
                shown.contains(" revert --no-edit "),
                ours,
                "{kind}: {shown}"
            );
            assert!(file.exists(), "{kind}: the changed claim stays");
            std::fs::remove_file(&hook).unwrap();
            git(&store, &["reset", "-q", "--hard", "origin/aida-store"]);
            assert!(!file.exists(), "{kind}: the hub never took the claim");
        }
        // Somebody else holds it: the words of the refusal are main's.
        std::fs::create_dir_all(claims.join("leases")).unwrap();
        let now = Command::new("date")
            .args(["-u", "+%Y-%m-%dT%H:%M:%SZ"])
            .output()
            .unwrap();
        let now = String::from_utf8(now.stdout).unwrap();
        let now = now.trim();
        std::fs::write(
            &file,
            format!(
                "scope = \"{spec}\"\nnode_id = \"99\"\nclone_path = \"/elsewhere\"\nhost = \"peer\"\npid = 1\nagent = \"other\"\nstarted_at = \"{now}\"\nheartbeat_at = \"{now}\"\nttl_secs = 3600\n"
            ),
        )
        .unwrap();
        git(&store, &["add", &rel]);
        git(&store, &["commit", "-q", "-m", "peer claim"]);
        git(&store, &["push", "-q", "origin", "HEAD:aida-store"]);
        let shown = run(args);
        let words = match kind {
            "lease" => format!("implementer admission refused for `{spec}`: holder state"),
            "drain" => "a drain is already running (".to_string(),
            _ => "a solo loop is already running (".to_string(),
        };
        assert!(shown.contains(&words), "{kind}: {shown}");
        for new in [" as held", "rollback", " revert "] {
            assert!(!shown.contains(new), "{kind} {new}: {shown}");
        }
    }
    assert!(
        !f.sentinel.exists(),
        "a worker started: {}",
        std::fs::read_to_string(&f.sentinel).unwrap_or_default()
    );
}
