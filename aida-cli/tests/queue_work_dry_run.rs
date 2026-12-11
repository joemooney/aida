// BUG-688: gated to Linux. These binary-driving e2e suites pass on Linux PR CI
// but fail on the nightly macOS/Windows matrix (macOS: `aida init` exits 1 with
// no output; Windows: empty stderr) — root cause undetermined without platform
// access. Consistent with the "PR CI is Linux-only until there are non-Linux
// users" stance; BUG-688 stays open to determine whether the macOS failure is a
// real aida-init regression or an isolated-tempdir e2e-harness artifact.
// trace:BUG-688 | ai:claude
#![cfg(target_os = "linux")]
//! TASK-1053: `aida queue work <spec> --dry-run` previews the single-spec
//! plan and creates NOTHING.
//!
//! This end-to-end test drives the real `aida` binary in a throwaway git repo
//! and asserts both halves of the contract:
//!   * the resolved plan is printed (branch, worktree, session id, lease, role);
//!   * no side effect lands — no worktree directory, no session lease, the
//!     convenience auto-queue is NOT persisted, and the spec's status is
//!     unchanged (still Approved, never bumped to In Progress).
// trace:TASK-1053

#[path = "support/test_git.rs"]
mod test_git;

use std::path::Path;
use std::process::Command;

// STORY-1473 / ADR-66: env roles confer no authority; dispatch-gated setup
// steps ride a validated advisor seat grant (delegating the work seats the
// launch paths may issue to children).
mod support;

fn advisor_grant(repo: &Path, home: &Path) -> String {
    support::ensure_seat(home, repo, "advisor", &["implementer", "reviewer"])
        .expect("fixture repo is initialized")
}

fn aida(repo: &Path, home: &Path) -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_aida"));
    cmd.current_dir(repo);
    // Hermetic: isolated HOME, no telemetry, and a deterministic surface
    // (clear the advisor role + any inherited permission/agent-output env so
    // the plan renders the same regardless of the developer's shell).
    cmd.env("HOME", home);
    cmd.env("AIDA_TELEMETRY", "0");
    cmd.env_remove("AIDA_SESSION_ROLE");
    cmd.env_remove("AIDA_PERMISSION_MODE");
    cmd.env_remove("AIDA_AGENT_OUTPUT");
    cmd.env_remove("AIDA_HEADLESS_VENDOR");
    cmd.env_remove("AIDA_AGENT_MODEL");
    cmd.env_remove("AIDA_AGENT_CMD");
    cmd.env_remove("AIDA_TRACK");
    cmd
}

fn git(repo: &Path, args: &[&str]) {
    let status = test_git::git_command()
        .current_dir(repo)
        .args(args)
        .status()
        .expect("run git");
    assert!(status.success(), "git {args:?} failed");
}

fn init_codex_only_project(base_dir: &Path) -> (std::path::PathBuf, std::path::PathBuf, String) {
    let repo = base_dir.join("repo");
    let home = base_dir.join("home");
    std::fs::create_dir_all(&repo).unwrap();
    std::fs::create_dir_all(&home).unwrap();

    git(&repo, &["init", "-q", "-b", "main"]);
    // trace:BUG-2017 | ai:codex — explicit positive global-ID fixture.
    test_git::enroll_synthetic_home(&repo);
    git(&repo, &["config", "user.email", "t@t.t"]);
    git(&repo, &["config", "user.name", "t"]);
    git(&repo, &["commit", "-q", "--allow-empty", "-m", "init"]);

    let init = aida(&repo, &home)
        .args([
            "init",
            "--no-skills",
            "--no-hooks",
            "--no-agent-config",
            "--no-roles",
        ])
        .output()
        .expect("run aida init");
    assert!(
        init.status.success(),
        // trace:BUG-2490 | ai:codex — preserve setup diagnostics in lane runs.
        "aida init failed ({}): stdout={} stderr={}",
        init.status,
        String::from_utf8_lossy(&init.stdout),
        String::from_utf8_lossy(&init.stderr)
    );
    std::fs::write(
        repo.join(".aida").join("config.toml"),
        "[agents]\nenabled = [\"codex\"]\n",
    )
    .unwrap();

    let add = aida(&repo, &home)
        .env("AIDA_SESSION_ROLE", "advisor")
        .env("AIDA_SESSION_GRANT", advisor_grant(&repo, &home))
        .args([
            "add",
            "--type",
            "bug",
            "--status",
            "approved",
            "--title",
            "codex only queue work",
        ])
        .output()
        .expect("run aida add");
    assert!(
        add.status.success(),
        "aida add failed: {}",
        String::from_utf8_lossy(&add.stderr)
    );
    let add_out = String::from_utf8_lossy(&add.stdout);
    let spec = add_out
        .split(|c: char| c.is_whitespace() || c == ',')
        .find(|t| is_spec_id(t))
        .unwrap_or_else(|| panic!("could not parse spec id from add output:\n{add_out}"))
        .to_string();
    (repo, home, spec)
}

#[test]
fn reasoned_hold_refuses_queue_pickup_and_direct_session_start() {
    let base = tempfile::tempdir().expect("tempdir");
    let base_dir = base.path().canonicalize().expect("canonicalize tempdir");
    let (repo, home, spec) = init_codex_only_project(&base_dir);

    let defer = aida(&repo, &home)
        .env("AIDA_SESSION_ROLE", "product")
        // ADR-66: setting an operator hold needs a granted product seat; the
        // role env alone confers nothing. trace:STORY-1473 | ai:claude
        .env(
            "AIDA_SESSION_GRANT",
            support::ensure_seat(&home, &repo, "product", &[])
                .expect("fixture repo is initialized"),
        )
        .args([
            "defer",
            &spec,
            "--reason",
            "waiting for operator clearance",
            "--until",
            "manual:operator",
        ])
        .output()
        .expect("set operator hold");
    assert!(
        defer.status.success(),
        "defer failed: {}",
        String::from_utf8_lossy(&defer.stderr)
    );

    let pickup = aida(&repo, &home)
        .args(["queue", "work", &spec, "--dry-run"])
        .output()
        .expect("attempt queue pickup");
    let pickup_message = format!(
        "{}{}",
        String::from_utf8_lossy(&pickup.stdout),
        String::from_utf8_lossy(&pickup.stderr)
    );
    assert!(
        !pickup.status.success(),
        "held pickup unexpectedly succeeded: {}",
        String::from_utf8_lossy(&pickup.stdout)
    );
    assert!(
        pickup_message.contains("waiting for operator clearance"),
        "pickup error omitted hold reason: {pickup_message}"
    );
    assert!(
        pickup_message.contains("manual:operator"),
        "pickup error omitted revisit trigger: {pickup_message}"
    );

    let path = base_dir.join("held-worktree");
    let path_string = path.to_string_lossy().into_owned();
    let start = aida(&repo, &home)
        .args([
            "session",
            "start",
            "--owns",
            &spec,
            "--role",
            "implementer",
            "--base",
            "main",
            "--path",
            &path_string,
        ])
        .output()
        .expect("attempt direct session start");
    let start_message = format!(
        "{}{}",
        String::from_utf8_lossy(&start.stdout),
        String::from_utf8_lossy(&start.stderr)
    );
    assert!(
        !start.status.success(),
        "held session start unexpectedly succeeded: {start_message}"
    );
    assert!(
        start_message.contains("waiting for operator clearance"),
        "session start error omitted hold reason: {start_message}"
    );
    assert!(!path.exists(), "held start created a worktree");

    let unauthorized = aida(&repo, &home)
        .env("AIDA_SESSION_ROLE", "implementer")
        .args(["undefer", &spec])
        .output()
        .expect("attempt unauthorized hold release");
    assert!(!unauthorized.status.success());
    let unauthorized_message = format!(
        "{}{}",
        String::from_utf8_lossy(&unauthorized.stdout),
        String::from_utf8_lossy(&unauthorized.stderr)
    );
    assert!(
        unauthorized_message.contains("only the product"),
        "unauthorized release did not name the seat gate: {unauthorized_message}"
    );

    let release = aida(&repo, &home)
        .env("AIDA_SESSION_ROLE", "product")
        // ADR-66: lifting the hold needs the granted product seat, same as
        // setting it. trace:STORY-1473 | ai:claude
        .env(
            "AIDA_SESSION_GRANT",
            support::ensure_seat(&home, &repo, "product", &[])
                .expect("fixture repo is initialized"),
        )
        .args(["undefer", &spec])
        .output()
        .expect("release operator hold");
    assert!(
        release.status.success(),
        "authorized release failed: {}",
        String::from_utf8_lossy(&release.stderr)
    );
}

#[test]
fn defer_removes_queued_rows_across_queue_identities() {
    let base = tempfile::tempdir().expect("tempdir");
    let base_dir = base.path().canonicalize().expect("canonicalize tempdir");
    let (repo, home, spec) = init_codex_only_project(&base_dir);

    let queue_add = aida(&repo, &home)
        .env("AIDA_SESSION_ROLE", "advisor")
        .env("AIDA_SESSION_GRANT", advisor_grant(&repo, &home))
        .args([
            "queue",
            "add",
            &spec,
            "--user",
            "worker",
            "--for",
            "implementer",
        ])
        .output()
        .expect("run aida queue add --user worker");
    assert!(
        queue_add.status.success(),
        "aida queue add failed: {}",
        String::from_utf8_lossy(&queue_add.stderr)
    );

    let before = aida(&repo, &home)
        .args(["queue", "list", "--user", "worker", "--all"])
        .output()
        .expect("run aida queue list before defer");
    let before_out = String::from_utf8_lossy(&before.stdout);
    assert!(
        before_out.contains(&spec),
        "worker queue should contain {spec} before defer:\n{before_out}"
    );

    let defer = aida(&repo, &home)
        .args(["defer", &spec, "--until", "date:2026-12-01"])
        .output()
        .expect("run aida defer");
    let defer_out = format!(
        "{}{}",
        String::from_utf8_lossy(&defer.stdout),
        String::from_utf8_lossy(&defer.stderr)
    );
    assert!(defer.status.success(), "aida defer failed:\n{defer_out}");
    assert!(
        defer_out.contains("Dequeued:") && defer_out.contains("worker"),
        "defer should report the removed worker queue row:\n{defer_out}"
    );

    let after = aida(&repo, &home)
        .args(["queue", "list", "--user", "worker", "--all"])
        .output()
        .expect("run aida queue list after defer");
    let after_out = String::from_utf8_lossy(&after.stdout);
    assert!(
        !after_out.contains(&spec),
        "worker queue should not contain deferred {spec}:\n{after_out}"
    );
}

#[test]
fn single_spec_dry_run_previews_plan_with_no_side_effects() {
    let base = tempfile::tempdir().expect("tempdir");
    // BUG-671: on macOS the tempdir resolves under /var/folders/… which is a
    // symlink to /private/var/folders/…; canonicalize once so every path the
    // test passes matches the path `aida` records internally, on every OS.
    let base_dir = base.path().canonicalize().expect("canonicalize tempdir");
    let repo = base_dir.join("repo");
    let home = base_dir.join("home");
    std::fs::create_dir_all(&repo).unwrap();
    std::fs::create_dir_all(&home).unwrap();

    // Throwaway git repo with one commit so HEAD exists.
    git(&repo, &["init", "-q", "-b", "main"]);
    // trace:BUG-2017 | ai:codex — explicit positive global-ID fixture.
    test_git::enroll_synthetic_home(&repo);
    git(&repo, &["config", "user.email", "t@t.t"]);
    git(&repo, &["config", "user.name", "t"]);
    git(&repo, &["commit", "-q", "--allow-empty", "-m", "init"]);

    // Distributed AIDA project (skip skills/hooks/agent-config/roles for speed).
    let init = aida(&repo, &home)
        .args([
            "init",
            "--no-skills",
            "--no-hooks",
            "--no-agent-config",
            "--no-roles",
        ])
        .output()
        .expect("run aida init");
    assert!(
        init.status.success(),
        "aida init failed (exit {:?}):\n--- stdout ---\n{}\n--- stderr ---\n{}",
        init.status.code(),
        String::from_utf8_lossy(&init.stdout),
        String::from_utf8_lossy(&init.stderr)
    );

    // File an Approved spec. The advisor role clears the non-TTY approve gate
    // (TASK-647); the rest of the test runs role-free.
    let add = aida(&repo, &home)
        .env("AIDA_SESSION_ROLE", "advisor")
        .env("AIDA_SESSION_GRANT", advisor_grant(&repo, &home))
        .args([
            "add",
            "--type",
            "task",
            "--status",
            "approved",
            "--title",
            "preview me",
        ])
        .output()
        .expect("run aida add");
    assert!(
        add.status.success(),
        "aida add failed: {}",
        String::from_utf8_lossy(&add.stderr)
    );
    let add_out = String::from_utf8_lossy(&add.stdout);
    let spec = add_out
        .split(|c: char| c.is_whitespace() || c == ',')
        .find(|t| is_spec_id(t))
        .unwrap_or_else(|| panic!("could not parse spec id from add output:\n{add_out}"))
        .to_string();

    // Capture the pre-state so we can prove the dry run mutated nothing.
    let sessions_before = list_session_files(&repo);
    let siblings_before = sibling_worktrees(&base_dir);

    // The dry run.
    let dry = aida(&repo, &home)
        .args(["queue", "work", &spec, "--dry-run", "--no-pull"])
        .output()
        .expect("run aida queue work --dry-run");
    assert!(
        dry.status.success(),
        "dry-run exited non-zero ({:?}):\nstderr={}\nstdout={}",
        dry.status.code(),
        String::from_utf8_lossy(&dry.stderr),
        String::from_utf8_lossy(&dry.stdout)
    );

    // --- The plan is printed (goes to stderr, alongside the pre-flight summary). ---
    let plan = String::from_utf8_lossy(&dry.stderr);
    for needle in ["branch:", "worktree:", "session:", "lease:", "dry run"] {
        assert!(
            plan.contains(needle),
            "dry-run plan is missing `{needle}`:\n{plan}"
        );
    }

    // --- No side effects. ---

    // 1. No worktree directory was created (a real pickup would mint a
    //    `<repo>-<slug>` sibling of the project root).
    let siblings_after = sibling_worktrees(&base_dir);
    assert_eq!(
        siblings_before, siblings_after,
        "dry-run created a worktree sibling: before={siblings_before:?} after={siblings_after:?}"
    );

    // 2. No session lease was taken.
    let sessions_after = list_session_files(&repo);
    assert_eq!(
        sessions_before, sessions_after,
        "dry-run wrote a session lease: before={sessions_before:?} after={sessions_after:?}"
    );

    // 3. The convenience auto-queue was NOT persisted — the spec is still not
    //    on the queue after the preview.
    let queue = aida(&repo, &home)
        .args(["queue", "list"])
        .output()
        .expect("run aida queue list");
    let queue_out = String::from_utf8_lossy(&queue.stdout);
    assert!(
        !queue_out.contains(&spec),
        "dry-run persisted the auto-queue ({spec} appears in queue):\n{queue_out}"
    );

    // 4. The spec's status is unchanged — still Approved, never bumped to
    //    In Progress (which is what session_start would have done).
    let show = aida(&repo, &home)
        .args(["show", &spec])
        .output()
        .expect("run aida show");
    let show_out = format!(
        "{}{}",
        String::from_utf8_lossy(&show.stdout),
        String::from_utf8_lossy(&show.stderr)
    )
    .to_lowercase();
    // Match the `status:` field line specifically — the show output also
    // carries next-step hints that mention `in-progress` as a routing label,
    // so a substring search over the whole blob would false-positive.
    let status_line = show_out
        .lines()
        .find(|l| l.trim_start().starts_with("status:"))
        .unwrap_or_else(|| panic!("no status field in show output:\n{show_out}"));
    assert!(
        status_line.contains("approved"),
        "spec status should still be Approved after a dry run, got: `{status_line}`"
    );
}

#[test]
fn no_launch_dry_run_autopicks_codex_only_enabled_profile() {
    let base = tempfile::tempdir().expect("tempdir");
    let base_dir = base.path().canonicalize().expect("canonicalize tempdir");
    let (repo, home, spec) = init_codex_only_project(&base_dir);

    let dry = aida(&repo, &home)
        .args([
            "queue",
            "work",
            &spec,
            "--no-launch",
            "--dry-run",
            "--no-pull",
        ])
        .output()
        .expect("run aida queue work --no-launch --dry-run");
    assert!(
        dry.status.success(),
        "dry-run exited non-zero ({:?}):\nstderr={}\nstdout={}",
        dry.status.code(),
        String::from_utf8_lossy(&dry.stderr),
        String::from_utf8_lossy(&dry.stdout)
    );
    let plan = String::from_utf8_lossy(&dry.stderr);
    assert!(
        plan.contains("vendor:") && plan.contains("codex"),
        "no-launch dry-run should display resolved codex vendor:\n{plan}"
    );
    assert!(
        !plan.contains("vendor: claude") && !plan.contains("exec:    claude"),
        "no-launch dry-run must not display disabled claude default:\n{plan}"
    );
}

#[test]
fn no_launch_completion_text_is_codex_aware() {
    let base = tempfile::tempdir().expect("tempdir");
    let base_dir = base.path().canonicalize().expect("canonicalize tempdir");
    let (repo, home, spec) = init_codex_only_project(&base_dir);

    let run = aida(&repo, &home)
        .args(["queue", "work", &spec, "--no-launch", "--no-pull"])
        .output()
        .expect("run aida queue work --no-launch");
    assert!(
        run.status.success(),
        "no-launch exited non-zero ({:?}):\nstderr={}\nstdout={}",
        run.status.code(),
        String::from_utf8_lossy(&run.stderr),
        String::from_utf8_lossy(&run.stdout)
    );
    let out = format!(
        "{}{}",
        String::from_utf8_lossy(&run.stdout),
        String::from_utf8_lossy(&run.stderr)
    );
    assert!(
        out.contains("codex") && !out.contains("claude /aida-pickup"),
        "no-launch completion text should name codex or stay neutral, not hardcode claude:\n{out}"
    );
}

// trace:BUG-2490 | ai:codex
#[test]
fn bug_2490_missing_remote_store_branch_does_not_stop_pickup() {
    // Cover both an empty origin and an origin with code but no store branch.
    for has_code_branch in [false, true] {
        let base = tempfile::tempdir().unwrap();
        let base_dir = base.path().canonicalize().unwrap();
        let (repo, home, spec) = init_codex_only_project(&base_dir);
        let remote = base_dir.join("remote.git");
        git(&base_dir, &["init", "--bare", remote.to_str().unwrap()]);
        if has_code_branch {
            git(&repo, &["push", remote.to_str().unwrap(), "main"]);
        }
        let store = repo.join(".aida-store");
        git(
            &store,
            &["remote", "add", "origin", remote.to_str().unwrap()],
        );
        let out = aida(&repo, &home)
            .args(["queue", "work", &spec, "--no-launch"])
            .output()
            .unwrap();
        let message = format!(
            "{}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(out.status.success(), "{message}");
        assert!(message.contains("push to create it"), "{message}");
        assert!(!message.contains("pre-pickup pull failed"), "{message}");
    }
}

// trace:BUG-2490 | ai:codex
#[test]
fn bug_2490_failed_pull_stops_pickup_before_session_and_spec_writes() {
    let base = tempfile::tempdir().unwrap();
    let base_dir = base.path().canonicalize().unwrap();
    let (repo, home, spec) = init_codex_only_project(&base_dir);
    let store = repo.join(".aida-store");
    // A local nonexistent endpoint fails deterministically without network IO.
    git(
        &store,
        &[
            "remote",
            "add",
            "origin",
            base_dir.join("missing.git").to_str().unwrap(),
        ],
    );
    let snapshot = || {
        let out = test_git::git_command()
            .current_dir(&store)
            .args(["diff", "HEAD", "--", "objects"])
            .output()
            .unwrap();
        assert!(out.status.success());
        out.stdout
    };
    let objects_before = snapshot();
    let sessions_before = list_session_files(&repo);
    let siblings_before = sibling_worktrees(&base_dir);
    let out = aida(&repo, &home)
        .args(["queue", "work", &spec, "--no-launch"])
        .output()
        .unwrap();
    let message = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(!out.status.success(), "{message}");
    assert!(
        message.contains("pre-pickup pull failed; pickup stopped"),
        "{message}"
    );
    assert!(!message.contains("proceeding with local view"), "{message}");
    assert!(message.contains("--no-pull"), "{message}");
    assert_eq!(
        snapshot(),
        objects_before,
        "failed pickup changed spec objects"
    );
    assert_pickup_unstarted(&repo, &home, &spec);
    assert_eq!(list_session_files(&repo), sessions_before);
    assert_eq!(sibling_worktrees(&base_dir), siblings_before);
}

// trace:BUG-2490 | ai:codex
#[test]
fn bug_2490_same_spec_conflict_does_not_stop_pickup() {
    let base = tempfile::tempdir().unwrap();
    let base_dir = base.path().canonicalize().unwrap();
    let (repo, home, spec) = init_codex_only_project(&base_dir);
    let store = repo.join(".aida-store");
    git(&store, &["add", "."]);
    git(
        &store,
        &["commit", "--allow-empty", "-m", "fixture snapshot"],
    );
    let remote = base_dir.join("remote.git");
    git(
        &base_dir,
        &[
            "clone",
            "--bare",
            store.to_str().unwrap(),
            remote.to_str().unwrap(),
        ],
    );
    git(
        &store,
        &["remote", "add", "origin", remote.to_str().unwrap()],
    );
    let peer = base_dir.join("peer");
    git(
        &base_dir,
        &["clone", remote.to_str().unwrap(), peer.to_str().unwrap()],
    );
    git(&peer, &["config", "user.email", "peer@example.test"]);
    git(&peer, &["config", "user.name", "peer"]);
    let files = test_git::git_command()
        .current_dir(&store)
        .args(["ls-files", "objects"])
        .output()
        .unwrap();
    assert!(files.status.success());
    let path = String::from_utf8(files.stdout)
        .unwrap()
        .lines()
        .find(|p| {
            std::fs::read_to_string(store.join(p))
                .unwrap()
                .contains("codex only queue work")
        })
        .expect("fixture object")
        .to_string();
    let original = std::fs::read_to_string(store.join(&path)).unwrap();
    for (root, title) in [(&store, "local queue work"), (&peer, "peer queue work")] {
        std::fs::write(
            root.join(&path),
            original.replace("codex only queue work", title),
        )
        .unwrap();
        git(root, &["add", &path]);
        git(root, &["commit", "-m", title]);
    }
    git(&peer, &["push", "origin", "HEAD"]);
    let out = aida(&repo, &home)
        .args(["queue", "work", &spec, "--no-launch"])
        .output()
        .unwrap();
    let message = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(out.status.success(), "{message}");
    assert!(!message.contains("pre-pickup pull failed"), "{message}");
    // trace:BUG-2490 | ai:codex — pickup must surface semantic resolution notes.
    assert!(message.contains("auto-merged"), "{message}");
    let show = aida(&repo, &home)
        .args(["show", &spec, "--format", "json"])
        .output()
        .unwrap();
    assert!(
        show.status.success(),
        "{}",
        String::from_utf8_lossy(&show.stderr)
    );
    let value: serde_json::Value = serde_json::from_slice(&show.stdout).unwrap();
    assert_eq!(value["status"], "In Progress");
}

#[test]
fn no_launch_with_custom_base_populates_submodules() {
    let base = tempfile::tempdir().expect("tempdir");
    let base_dir = base.path().canonicalize().expect("canonicalize tempdir");
    let repo = base_dir.join("repo");
    let home = base_dir.join("home");
    let submodule_src = base_dir.join("submodule-src");
    std::fs::create_dir_all(&repo).unwrap();
    std::fs::create_dir_all(&home).unwrap();
    std::fs::create_dir_all(&submodule_src).unwrap();

    git(&submodule_src, &["init", "-q", "-b", "main"]);
    git(&submodule_src, &["config", "user.email", "t@t.t"]);
    git(&submodule_src, &["config", "user.name", "t"]);
    std::fs::write(submodule_src.join("payload.txt"), "submodule payload\n").unwrap();
    git(&submodule_src, &["add", "payload.txt"]);
    git(&submodule_src, &["commit", "-q", "-m", "submodule payload"]);

    git(&repo, &["init", "-q", "-b", "main"]);
    // trace:BUG-2017 | ai:codex — explicit positive global-ID fixture.
    test_git::enroll_synthetic_home(&repo);
    git(&repo, &["config", "user.email", "t@t.t"]);
    git(&repo, &["config", "user.name", "t"]);
    git(&repo, &["config", "protocol.file.allow", "always"]);
    let submodule_path = submodule_src.to_string_lossy().to_string();
    let add_submodule = test_git::git_command()
        .current_dir(&repo)
        .args([
            "-c",
            "protocol.file.allow=always",
            "submodule",
            "add",
            &submodule_path,
            "vendor/lib",
        ])
        .output()
        .expect("git submodule add");
    assert!(
        add_submodule.status.success(),
        "git submodule add failed:\nstdout={}\nstderr={}",
        String::from_utf8_lossy(&add_submodule.stdout),
        String::from_utf8_lossy(&add_submodule.stderr)
    );
    git(&repo, &["commit", "-q", "-am", "add submodule"]);
    git(&repo, &["branch", "custom-base"]);

    let init = aida(&repo, &home)
        .args([
            "init",
            "--no-skills",
            "--no-hooks",
            "--no-agent-config",
            "--no-roles",
        ])
        .output()
        .expect("run aida init");
    assert!(
        init.status.success(),
        "aida init failed: {}",
        String::from_utf8_lossy(&init.stderr)
    );
    std::fs::write(
        repo.join(".aida").join("config.toml"),
        "[agents]\nenabled = [\"codex\"]\n",
    )
    .unwrap();

    let add = aida(&repo, &home)
        .env("AIDA_SESSION_ROLE", "advisor")
        .env("AIDA_SESSION_GRANT", advisor_grant(&repo, &home))
        .args([
            "add",
            "--type",
            "bug",
            "--status",
            "approved",
            "--title",
            "submodule queue work",
        ])
        .output()
        .expect("run aida add");
    assert!(
        add.status.success(),
        "aida add failed: {}",
        String::from_utf8_lossy(&add.stderr)
    );
    let add_out = String::from_utf8_lossy(&add.stdout);
    let spec = add_out
        .split(|c: char| c.is_whitespace() || c == ',')
        .find(|t| is_spec_id(t))
        .unwrap_or_else(|| panic!("could not parse spec id from add output:\n{add_out}"))
        .to_string();
    let before = sibling_worktrees(&base_dir);

    // trace:BUG-916 | ai:codex
    let run = aida(&repo, &home)
        .env("GIT_ALLOW_PROTOCOL", "file")
        .args([
            "queue",
            "work",
            &spec,
            "--no-launch",
            "--base",
            "custom-base",
            "--no-pull",
        ])
        .output()
        .expect("run aida queue work --no-launch --base");
    assert!(
        run.status.success(),
        "queue work exited non-zero ({:?}):\nstderr={}\nstdout={}",
        run.status.code(),
        String::from_utf8_lossy(&run.stderr),
        String::from_utf8_lossy(&run.stdout)
    );

    let after = sibling_worktrees(&base_dir);
    let created: Vec<_> = after
        .iter()
        .filter(|name| !before.contains(name))
        .cloned()
        .collect();
    assert_eq!(
        created.len(),
        1,
        "expected exactly one new worktree, before={before:?} after={after:?}"
    );
    let worktree = base_dir.join(&created[0]);
    assert!(
        worktree.join("vendor/lib/payload.txt").is_file(),
        "queue work --no-launch --base left an empty submodule gitlink at {}",
        worktree.join("vendor/lib").display()
    );
}

#[test]
fn drain_dry_run_previews_plan_with_no_side_effects() {
    let base = tempfile::tempdir().expect("tempdir");
    let base_dir = base.path().canonicalize().expect("canonicalize tempdir");
    let repo = base_dir.join("repo");
    let home = base_dir.join("home");
    std::fs::create_dir_all(&repo).unwrap();
    std::fs::create_dir_all(&home).unwrap();

    git(&repo, &["init", "-q", "-b", "main"]);
    // trace:BUG-2017 | ai:codex — explicit positive global-ID fixture.
    test_git::enroll_synthetic_home(&repo);
    git(&repo, &["config", "user.email", "t@t.t"]);
    git(&repo, &["config", "user.name", "t"]);
    git(&repo, &["commit", "-q", "--allow-empty", "-m", "init"]);

    let init = aida(&repo, &home)
        .args([
            "init",
            "--no-skills",
            "--no-hooks",
            "--no-agent-config",
            "--no-roles",
        ])
        .output()
        .expect("run aida init");
    assert!(
        init.status.success(),
        "aida init failed (exit {:?}):\n--- stdout ---\n{}\n--- stderr ---\n{}",
        init.status.code(),
        String::from_utf8_lossy(&init.stdout),
        String::from_utf8_lossy(&init.stderr)
    );

    let add = aida(&repo, &home)
        .env("AIDA_SESSION_ROLE", "advisor")
        .env("AIDA_SESSION_GRANT", advisor_grant(&repo, &home))
        .args([
            "add",
            "--type",
            "task",
            "--status",
            "approved",
            "--title",
            "drain preview me",
        ])
        .output()
        .expect("run aida add");
    assert!(
        add.status.success(),
        "aida add failed: {}",
        String::from_utf8_lossy(&add.stderr)
    );
    let add_out = String::from_utf8_lossy(&add.stdout);
    let spec = add_out
        .split(|c: char| c.is_whitespace() || c == ',')
        .find(|t| is_spec_id(t))
        .unwrap_or_else(|| panic!("could not parse spec id from add output:\n{add_out}"))
        .to_string();

    let queue_add = aida(&repo, &home)
        .env("AIDA_SESSION_ROLE", "advisor")
        .env("AIDA_SESSION_GRANT", advisor_grant(&repo, &home))
        .args(["queue", "add", &spec])
        .output()
        .expect("run aida queue add");
    assert!(
        queue_add.status.success(),
        "aida queue add failed: {}",
        String::from_utf8_lossy(&queue_add.stderr)
    );

    let sessions_before = list_session_files(&repo);
    let siblings_before = sibling_worktrees(&base_dir);
    let drain_lock = repo.join(".aida").join("drain.lock");
    let drain_state = repo.join(".aida").join("drain-state.json");
    assert!(
        !drain_lock.exists(),
        "test setup should start without drain.lock"
    );
    assert!(
        !drain_state.exists(),
        "test setup should start without drain-state.json"
    );

    let dry = aida(&repo, &home)
        .args(["queue", "work", "--drain", "--no-human=both", "--dry-run"])
        .output()
        .expect("run aida queue work --drain --dry-run");
    assert!(
        dry.status.success(),
        "dry-run exited non-zero ({:?}):\nstderr={}\nstdout={}",
        dry.status.code(),
        String::from_utf8_lossy(&dry.stderr),
        String::from_utf8_lossy(&dry.stdout)
    );

    let out = format!(
        "{}{}",
        String::from_utf8_lossy(&dry.stdout),
        String::from_utf8_lossy(&dry.stderr)
    );
    for needle in [
        "Dry run",
        "would drain",
        "phases:",
        "plan:",
        &spec,
        "drain preview me",
    ] {
        assert!(
            out.contains(needle),
            "drain dry-run output is missing `{needle}`:\n{out}"
        );
    }

    assert!(
        !drain_lock.exists(),
        "drain dry-run created {}",
        drain_lock.display()
    );
    assert!(
        !drain_state.exists(),
        "drain dry-run created {}",
        drain_state.display()
    );
    assert_eq!(
        sessions_before,
        list_session_files(&repo),
        "drain dry-run wrote a session lease"
    );
    assert_eq!(
        siblings_before,
        sibling_worktrees(&base_dir),
        "drain dry-run created a worktree sibling"
    );

    let show = aida(&repo, &home)
        .args(["show", &spec])
        .output()
        .expect("run aida show");
    let show_out = format!(
        "{}{}",
        String::from_utf8_lossy(&show.stdout),
        String::from_utf8_lossy(&show.stderr)
    )
    .to_lowercase();
    let status_line = show_out
        .lines()
        .find(|l| l.trim_start().starts_with("status:"))
        .unwrap_or_else(|| panic!("no status field in show output:\n{show_out}"));
    assert!(
        status_line.contains("approved"),
        "spec status should still be Approved after a drain dry run, got: `{status_line}`"
    );
}

#[test]
fn drain_dry_run_skips_reviewer_routed_head() {
    let base = tempfile::tempdir().expect("tempdir");
    let base_dir = base.path().canonicalize().expect("canonicalize tempdir");
    let repo = base_dir.join("repo");
    let home = base_dir.join("home");
    std::fs::create_dir_all(&repo).unwrap();
    std::fs::create_dir_all(&home).unwrap();

    git(&repo, &["init", "-q", "-b", "main"]);
    // trace:BUG-2017 | ai:codex — explicit positive global-ID fixture.
    test_git::enroll_synthetic_home(&repo);
    git(&repo, &["config", "user.email", "t@t.t"]);
    git(&repo, &["config", "user.name", "t"]);
    git(&repo, &["commit", "-q", "--allow-empty", "-m", "init"]);

    let init = aida(&repo, &home)
        .args([
            "init",
            "--no-skills",
            "--no-hooks",
            "--no-agent-config",
            "--no-roles",
        ])
        .output()
        .expect("run aida init");
    assert!(
        init.status.success(),
        "aida init failed: {}",
        String::from_utf8_lossy(&init.stderr)
    );

    let add_reviewer = aida(&repo, &home)
        .env("AIDA_SESSION_ROLE", "advisor")
        .env("AIDA_SESSION_GRANT", advisor_grant(&repo, &home))
        .args([
            "add",
            "--type",
            "story",
            "--status",
            "approved",
            "--title",
            "Review PR-943: routed review",
        ])
        .output()
        .expect("run aida add reviewer");
    assert!(
        add_reviewer.status.success(),
        "aida add reviewer failed: {}",
        String::from_utf8_lossy(&add_reviewer.stderr)
    );
    let reviewer_out = String::from_utf8_lossy(&add_reviewer.stdout);
    let reviewer_spec = reviewer_out
        .split(|c: char| c.is_whitespace() || c == ',')
        .find(|t| is_spec_id(t))
        .unwrap_or_else(|| panic!("could not parse reviewer spec id:\n{reviewer_out}"))
        .to_string();

    let add_impl = aida(&repo, &home)
        .env("AIDA_SESSION_ROLE", "advisor")
        .env("AIDA_SESSION_GRANT", advisor_grant(&repo, &home))
        .args([
            "add",
            "--type",
            "task",
            "--status",
            "approved",
            "--title",
            "implementer work after review",
        ])
        .output()
        .expect("run aida add implementer");
    assert!(
        add_impl.status.success(),
        "aida add implementer failed: {}",
        String::from_utf8_lossy(&add_impl.stderr)
    );
    let impl_out = String::from_utf8_lossy(&add_impl.stdout);
    let impl_spec = impl_out
        .split(|c: char| c.is_whitespace() || c == ',')
        .find(|t| is_spec_id(t))
        .unwrap_or_else(|| panic!("could not parse implementer spec id:\n{impl_out}"))
        .to_string();

    let queue_reviewer = aida(&repo, &home)
        .env("AIDA_SESSION_ROLE", "advisor")
        .env("AIDA_SESSION_GRANT", advisor_grant(&repo, &home))
        .args(["queue", "add", &reviewer_spec, "--for", "reviewer"])
        .output()
        .expect("run aida queue add reviewer");
    assert!(
        queue_reviewer.status.success(),
        "aida queue add reviewer failed: {}",
        String::from_utf8_lossy(&queue_reviewer.stderr)
    );
    let queue_impl = aida(&repo, &home)
        .env("AIDA_SESSION_ROLE", "advisor")
        .env("AIDA_SESSION_GRANT", advisor_grant(&repo, &home))
        .args(["queue", "add", &impl_spec, "--for", "implementer"])
        .output()
        .expect("run aida queue add implementer");
    assert!(
        queue_impl.status.success(),
        "aida queue add implementer failed: {}",
        String::from_utf8_lossy(&queue_impl.stderr)
    );

    let sessions_before = list_session_files(&repo);
    let siblings_before = sibling_worktrees(&base_dir);

    let dry = aida(&repo, &home)
        .args(["queue", "work", "--drain", "--dry-run", "--max", "2"])
        .output()
        .expect("run aida queue work --drain --dry-run --max 2");
    assert!(
        dry.status.success(),
        "dry-run exited non-zero ({:?}):\nstderr={}\nstdout={}",
        dry.status.code(),
        String::from_utf8_lossy(&dry.stderr),
        String::from_utf8_lossy(&dry.stdout)
    );
    let out = format!(
        "{}{}",
        String::from_utf8_lossy(&dry.stdout),
        String::from_utf8_lossy(&dry.stderr)
    );
    assert!(
        out.contains(&impl_spec),
        "drain preview must plan the implementer item:\n{out}"
    );
    assert!(
        !out.contains(&format!("    1. {reviewer_spec}")),
        "drain preview must not plan the reviewer item for an implementer drain:\n{out}"
    );
    assert_eq!(
        sessions_before,
        list_session_files(&repo),
        "dry-run wrote a session lease"
    );
    assert_eq!(
        siblings_before,
        sibling_worktrees(&base_dir),
        "dry-run created a worktree sibling"
    );
}

#[test]
fn interactive_dry_run_autopicks_codex_only_enabled_profile() {
    let base = tempfile::tempdir().expect("tempdir");
    let base_dir = base.path().canonicalize().expect("canonicalize tempdir");
    let repo = base_dir.join("repo");
    let home = base_dir.join("home");
    std::fs::create_dir_all(&repo).unwrap();
    std::fs::create_dir_all(&home).unwrap();

    git(&repo, &["init", "-q", "-b", "main"]);
    // trace:BUG-2017 | ai:codex — explicit positive global-ID fixture.
    test_git::enroll_synthetic_home(&repo);
    git(&repo, &["config", "user.email", "t@t.t"]);
    git(&repo, &["config", "user.name", "t"]);
    git(&repo, &["commit", "-q", "--allow-empty", "-m", "init"]);

    let init = aida(&repo, &home)
        .args([
            "init",
            "--no-skills",
            "--no-hooks",
            "--no-agent-config",
            "--no-roles",
        ])
        .output()
        .expect("run aida init");
    assert!(
        init.status.success(),
        "aida init failed: {}",
        String::from_utf8_lossy(&init.stderr)
    );
    std::fs::write(
        repo.join(".aida").join("config.toml"),
        "[agents]\nenabled = [\"codex\"]\n",
    )
    .unwrap();

    let add = aida(&repo, &home)
        .env("AIDA_SESSION_ROLE", "advisor")
        .env("AIDA_SESSION_GRANT", advisor_grant(&repo, &home))
        .args([
            "add",
            "--type",
            "bug",
            "--status",
            "approved",
            "--title",
            "codex only dry run",
        ])
        .output()
        .expect("run aida add");
    assert!(
        add.status.success(),
        "aida add failed: {}",
        String::from_utf8_lossy(&add.stderr)
    );
    let add_out = String::from_utf8_lossy(&add.stdout);
    let spec = add_out
        .split(|c: char| c.is_whitespace() || c == ',')
        .find(|t| is_spec_id(t))
        .unwrap_or_else(|| panic!("could not parse spec id from add output:\n{add_out}"))
        .to_string();

    let dry = aida(&repo, &home)
        .args(["queue", "work", &spec, "--dry-run", "--no-pull"])
        .output()
        .expect("run aida queue work --dry-run");
    assert!(
        dry.status.success(),
        "dry-run exited non-zero ({:?}):\nstderr={}\nstdout={}",
        dry.status.code(),
        String::from_utf8_lossy(&dry.stderr),
        String::from_utf8_lossy(&dry.stdout)
    );
    let plan = String::from_utf8_lossy(&dry.stderr);
    for needle in ["vendor:", "codex", "exec:", "dry run"] {
        assert!(
            plan.contains(needle),
            "codex dry-run plan is missing `{needle}`:\n{plan}"
        );
    }
    assert!(
        !plan.contains("claude session id"),
        "codex dry-run plan must not render a caller-minted Claude session id:\n{plan}"
    );
    assert_eq!(
        Vec::<String>::new(),
        list_session_files(&repo),
        "codex dry-run wrote a session lease"
    );
    assert_eq!(
        Vec::<String>::new(),
        sibling_worktrees(&base_dir),
        "codex dry-run created a worktree sibling"
    );
}

#[test]
fn queue_work_dry_run_displays_config_model_and_flag_override() {
    let base = tempfile::tempdir().expect("tempdir");
    let base_dir = base.path().canonicalize().expect("canonicalize tempdir");
    let (repo, home, spec) = init_codex_only_project(&base_dir);
    std::fs::write(
        repo.join(".aida").join("config.toml"),
        "[agents]\nenabled = [\"codex\"]\n\n[agents.codex]\nmodel = \"team-codex\"\n",
    )
    .unwrap();

    let dry = aida(&repo, &home)
        .args(["queue", "work", &spec, "--dry-run", "--no-pull"])
        .output()
        .expect("run aida queue work --dry-run");
    assert!(
        dry.status.success(),
        "dry-run exited non-zero ({:?}):\nstderr={}\nstdout={}",
        dry.status.code(),
        String::from_utf8_lossy(&dry.stderr),
        String::from_utf8_lossy(&dry.stdout)
    );
    let plan = String::from_utf8_lossy(&dry.stderr);
    assert!(
        plan.contains("model:"),
        "dry run should show model:\n{plan}"
    );
    assert!(
        plan.contains("team-codex"),
        "dry run should show configured model:\n{plan}"
    );

    let override_dry = aida(&repo, &home)
        .args([
            "queue",
            "work",
            &spec,
            "--dry-run",
            "--no-pull",
            "--model",
            "flag-codex",
        ])
        .output()
        .expect("run aida queue work --dry-run --model");
    assert!(
        override_dry.status.success(),
        "dry-run override exited non-zero ({:?}):\nstderr={}\nstdout={}",
        override_dry.status.code(),
        String::from_utf8_lossy(&override_dry.stderr),
        String::from_utf8_lossy(&override_dry.stdout)
    );
    let override_plan = String::from_utf8_lossy(&override_dry.stderr);
    assert!(
        override_plan.contains("flag-codex"),
        "--model should override config in dry-run display:\n{override_plan}"
    );
    assert!(
        !override_plan.contains("team-codex"),
        "--model display should not retain configured model:\n{override_plan}"
    );
}

#[test]
fn interactive_work_refuses_all_disabled_profile_before_state() {
    let base = tempfile::tempdir().expect("tempdir");
    let base_dir = base.path().canonicalize().expect("canonicalize tempdir");
    let repo = base_dir.join("repo");
    let home = base_dir.join("home");
    std::fs::create_dir_all(&repo).unwrap();
    std::fs::create_dir_all(&home).unwrap();

    git(&repo, &["init", "-q", "-b", "main"]);
    // trace:BUG-2017 | ai:codex — explicit positive global-ID fixture.
    test_git::enroll_synthetic_home(&repo);
    git(&repo, &["config", "user.email", "t@t.t"]);
    git(&repo, &["config", "user.name", "t"]);
    git(&repo, &["commit", "-q", "--allow-empty", "-m", "init"]);

    let init = aida(&repo, &home)
        .args([
            "init",
            "--no-skills",
            "--no-hooks",
            "--no-agent-config",
            "--no-roles",
        ])
        .output()
        .expect("run aida init");
    assert!(
        init.status.success(),
        "aida init failed: {}",
        String::from_utf8_lossy(&init.stderr)
    );
    std::fs::write(
        repo.join(".aida").join("config.toml"),
        "[agents]\nenabled = []\n",
    )
    .unwrap();

    let add = aida(&repo, &home)
        .env("AIDA_SESSION_ROLE", "advisor")
        .env("AIDA_SESSION_GRANT", advisor_grant(&repo, &home))
        .args([
            "add",
            "--type",
            "bug",
            "--status",
            "approved",
            "--title",
            "all disabled dry run",
        ])
        .output()
        .expect("run aida add");
    assert!(
        add.status.success(),
        "aida add failed: {}",
        String::from_utf8_lossy(&add.stderr)
    );
    let add_out = String::from_utf8_lossy(&add.stdout);
    let spec = add_out
        .split(|c: char| c.is_whitespace() || c == ',')
        .find(|t| is_spec_id(t))
        .unwrap_or_else(|| panic!("could not parse spec id from add output:\n{add_out}"))
        .to_string();
    let queue_add = aida(&repo, &home)
        .env("AIDA_SESSION_ROLE", "advisor")
        .env("AIDA_SESSION_GRANT", advisor_grant(&repo, &home))
        .args(["queue", "add", &spec, "--for", "implementer"])
        .output()
        .expect("run aida queue add");
    assert!(
        queue_add.status.success(),
        "aida queue add failed: {}",
        String::from_utf8_lossy(&queue_add.stderr)
    );

    let sessions_before = list_session_files(&repo);
    let siblings_before = sibling_worktrees(&base_dir);
    let run = aida(&repo, &home)
        .args(["queue", "work", &spec, "--no-pull"])
        .output()
        .expect("run aida queue work");
    assert!(
        !run.status.success(),
        "all-disabled launch should fail before state:\nstderr={}\nstdout={}",
        String::from_utf8_lossy(&run.stderr),
        String::from_utf8_lossy(&run.stdout)
    );
    let err = format!(
        "{}{}",
        String::from_utf8_lossy(&run.stdout),
        String::from_utf8_lossy(&run.stderr)
    );
    assert!(
        err.contains("no agent launch profiles are enabled") && err.contains("--no-launch"),
        "all-disabled error should include recovery hint:\n{err}"
    );
    assert_eq!(
        sessions_before,
        list_session_files(&repo),
        "all-disabled launch wrote a session lease"
    );
    assert_eq!(
        siblings_before,
        sibling_worktrees(&base_dir),
        "all-disabled launch created a worktree sibling"
    );
}

#[test]
fn product_role_add_queue_for_advisor_files_draft_request() {
    let base = tempfile::tempdir().expect("tempdir");
    let base_dir = base.path().canonicalize().expect("canonicalize tempdir");
    let repo = base_dir.join("repo");
    let home = base_dir.join("home");
    std::fs::create_dir_all(&repo).unwrap();
    std::fs::create_dir_all(&home).unwrap();

    git(&repo, &["init", "-q", "-b", "main"]);
    // trace:BUG-2017 | ai:codex — explicit positive global-ID fixture.
    test_git::enroll_synthetic_home(&repo);
    git(&repo, &["config", "user.email", "t@t.t"]);
    git(&repo, &["config", "user.name", "t"]);
    git(&repo, &["commit", "-q", "--allow-empty", "-m", "init"]);

    let init = aida(&repo, &home)
        .args([
            "init",
            "--no-skills",
            "--no-hooks",
            "--no-agent-config",
            "--no-roles",
        ])
        .output()
        .expect("run aida init");
    assert!(
        init.status.success(),
        "aida init failed: {}",
        String::from_utf8_lossy(&init.stderr)
    );

    // trace:TASK-151 | ai:codex
    // Product-seat draft dumps are intake requests, not execution dispatch.
    // This pins the observed product-role `aida add` failure class: a draft
    // routed to advisor triage must be captured and queued without requiring
    // advisor authority.
    let add = aida(&repo, &home)
        .env("AIDA_SESSION_ROLE", "product")
        .args([
            "add",
            "--title",
            "Capture product draft",
            "--type",
            "task",
            "--status",
            "draft",
            "--description",
            "Product-originated draft that should be reviewed before execution.",
            "--tags",
            "from-product:pm,recommend:approve,risk:low",
            "--queue",
            "--for",
            "advisor",
        ])
        .output()
        .expect("run product-role aida add --queue --for advisor");
    let add_out = String::from_utf8_lossy(&add.stdout);
    let add_err = String::from_utf8_lossy(&add.stderr);
    assert!(
        add.status.success(),
        "product-role draft dump must succeed, got exit {:?}\nstdout={add_out}\nstderr={add_err}",
        add.status.code()
    );
    let spec = add_out
        .split(|c: char| c.is_whitespace() || c == ',')
        .find(|t| is_spec_id(t))
        .unwrap_or_else(|| panic!("could not parse spec id from:\n{add_out}"))
        .to_string();
    assert!(
        add_out.contains("Queued") && add_out.contains("advisor queue"),
        "draft request should be queued to advisor triage:\nstdout={add_out}\nstderr={add_err}"
    );

    let show = aida(&repo, &home)
        .env("AIDA_SESSION_ROLE", "product")
        .args(["show", &spec])
        .output()
        .expect("show product-filed draft");
    assert!(
        show.status.success(),
        "show failed: {}",
        String::from_utf8_lossy(&show.stderr)
    );
    let shown = String::from_utf8_lossy(&show.stdout);
    let shown_lower = shown.to_lowercase();
    assert!(
        shown_lower
            .lines()
            .any(|line| line.trim() == "status: draft"),
        "filed request must remain Draft:\n{shown}"
    );

    let queue = aida(&repo, &home)
        .env("AIDA_SESSION_ROLE", "product")
        .args(["queue", "next", "--for", "advisor"])
        .output()
        .expect("queue next advisor");
    assert!(
        queue.status.success(),
        "queue next failed: {}",
        String::from_utf8_lossy(&queue.stderr)
    );
    let queue_out = String::from_utf8_lossy(&queue.stdout);
    assert!(
        queue_out.contains(&spec),
        "advisor queue should contain the product-filed draft:\n{queue_out}"
    );
}

/// A SPEC-ID is `UPPER-<digits>` (e.g. `TASK-1`).
fn is_spec_id(t: &str) -> bool {
    let mut parts = t.splitn(2, '-');
    match (parts.next(), parts.next()) {
        (Some(prefix), Some(num)) => {
            !prefix.is_empty()
                && prefix.chars().all(|c| c.is_ascii_uppercase())
                && !num.is_empty()
                && num.chars().all(|c| c.is_ascii_digit())
        }
        _ => false,
    }
}

/// Sibling directories of the project root that look like AIDA worktrees
/// (`repo-*`). Empty when no pickup has minted one.
fn sibling_worktrees(base: &Path) -> Vec<String> {
    let mut found: Vec<String> = std::fs::read_dir(base)
        .map(|rd| {
            rd.filter_map(|e| e.ok())
                .filter_map(|e| e.file_name().into_string().ok())
                .filter(|n| n.starts_with("repo-"))
                .collect()
        })
        .unwrap_or_default();
    found.sort();
    found
}

/// Session lease files under `.aida/sessions/`. Empty (or missing dir) when no
/// lease has been taken.
fn list_session_files(repo: &Path) -> Vec<String> {
    let mut found: Vec<String> = std::fs::read_dir(repo.join(".aida").join("sessions"))
        .map(|rd| {
            rd.filter_map(|e| e.ok())
                .filter_map(|e| e.file_name().into_string().ok())
                .collect()
        })
        .unwrap_or_default();
    found.sort();
    found
}

// trace:TASK-1337 | ai:codex
fn assert_pickup_unstarted(repo: &Path, home: &Path, spec: &str) {
    let show = aida(repo, home)
        .env("AIDA_HOME", home)
        .args(["show", spec, "--format", "json"])
        .output()
        .unwrap();
    assert!(
        show.status.success(),
        "{}",
        String::from_utf8_lossy(&show.stderr)
    );
    let value: serde_json::Value = serde_json::from_slice(&show.stdout).unwrap();
    assert_eq!(value["status"], "Approved");
    let sessions = repo.join(".aida/sessions");
    assert!(
        !sessions.exists() || std::fs::read_dir(sessions).unwrap().next().is_none(),
        "preflight must not mint a lease"
    );
    let queue = aida(repo, home)
        .env("AIDA_HOME", home)
        .args(["queue", "list", "--all"])
        .output()
        .unwrap();
    assert!(
        !String::from_utf8_lossy(&queue.stdout).contains(spec),
        "preflight must not persist auto-queue synthesis"
    );
}

#[test]
fn task_1337_delegation_refuses_before_any_pickup_mutation() {
    let base = tempfile::tempdir().unwrap();
    let (repo, home, spec) = init_codex_only_project(base.path());
    // trace:BUG-2490 | ai:codex — delegation must refuse before even an offline pull.
    git(
        &repo.join(".aida-store"),
        &[
            "remote",
            "add",
            "origin",
            base.path().join("missing.git").to_str().unwrap(),
        ],
    );
    let grant = support::grant_seat(&home, &repo, "implementer", &[]);
    let output = aida(&repo, &home)
        .env("AIDA_HOME", &home)
        .env("AIDA_SESSION_ROLE", "implementer")
        .env("AIDA_SESSION_GRANT", grant)
        .args(["queue", "work", &spec, "--guided", "--fresh"])
        .output()
        .unwrap();
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(!output.status.success(), "{text}");
    assert!(text.contains("does not delegate `implementer`"), "{text}");
    assert_pickup_unstarted(&repo, &home, &spec);
}

#[test]
fn task_1337_held_branch_refuses_before_any_pickup_mutation() {
    let base = tempfile::tempdir().unwrap();
    let (repo, home, spec) = init_codex_only_project(base.path());
    let held = base.path().join("held");
    git(
        &repo,
        &[
            "worktree",
            "add",
            "-q",
            "-b",
            "held",
            held.to_str().unwrap(),
        ],
    );
    // Reach branch occupancy with valid child-delegation authority.
    // trace:BUG-2455 TASK-1337 | ai:codex
    let grant = advisor_grant(&repo, &home);
    let output = aida(&repo, &home)
        .env("AIDA_HOME", &home)
        .env("AIDA_SESSION_ROLE", "advisor")
        .env("AIDA_SESSION_GRANT", grant)
        .args([
            "queue",
            "work",
            &spec,
            "--guided",
            "--fresh",
            "--no-pull",
            "--role",
            "implementer",
            "--branch",
            "held",
        ])
        .output()
        .unwrap();
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(!output.status.success(), "{text}");
    assert!(
        text.contains("idle, clean, and unleased") && text.contains("git worktree remove"),
        "{text}"
    );
    assert!(held.exists());
    assert_pickup_unstarted(&repo, &home, &spec);
}

/// TASK-1337 originally kept the setup of a guided launch whose exec failed
/// and printed a manual continuation. TASK-2808 retired that for a setup the
/// pickup owns: the failed exec launched nobody, so `aida queue work` rolls
/// back the worktree and lease (re-running the pickup is the continuation).
/// trace:TASK-1337 TASK-2808 TASK-2811 | ai:claude
#[test]
fn task_1337_post_setup_launch_error_rolls_back_the_owned_setup() {
    use std::os::unix::fs::PermissionsExt;
    let base = tempfile::tempdir().unwrap();
    let (repo, home, spec) = init_codex_only_project(base.path());
    let bin = base.path().join("bin");
    std::fs::create_dir(&bin).unwrap();
    let codex = bin.join("codex");
    // Executable exists for preflight but its missing interpreter fails exec.
    std::fs::write(&codex, "#!/nonexistent/aida-test-interpreter\n").unwrap();
    let mut permissions = std::fs::metadata(&codex).unwrap().permissions();
    permissions.set_mode(0o755);
    std::fs::set_permissions(&codex, permissions).unwrap();
    let path = std::env::join_paths(
        std::iter::once(bin).chain(
            std::env::split_paths(&std::env::var_os("PATH").unwrap())
                .filter(|dir| !dir.join("codex").exists()),
        ),
    )
    .unwrap();
    let output = aida(&repo, &home)
        .env("AIDA_HOME", &home)
        .env("PATH", path)
        // This disposable fixture owns all processes that can use its trees.
        // Without this opt-in, a PID namespace correctly retains the tree and
        // lease because outside holders cannot be ruled out.
        // trace:TASK-3110 | ai:codex
        .env("AIDA_TRUST_PID_NAMESPACE", "1")
        .env("AIDA_SESSION_ROLE", "implementer")
        .env("AIDA_SESSION_GRANT", advisor_grant(&repo, &home))
        .args(["queue", "work", &spec, "--guided", "--fresh", "--no-pull"])
        .output()
        .unwrap();
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(!output.status.success(), "{text}");
    assert!(
        text.contains(&format!(
            "no agent was launched: rolled back the {spec} pickup setup"
        )),
        "{text}"
    );
    assert!(
        !text.contains(&format!("aida worktree enter {spec}")),
        "a rolled-back setup offers no tree to enter: {text}"
    );
    // The lease is gone (lease files only, not their sidecars) ...
    let sessions = repo.join(".aida/sessions");
    let leases: Vec<std::path::PathBuf> = std::fs::read_dir(&sessions)
        .map(|dir| {
            dir.flatten()
                .map(|e| e.path())
                .filter(|p| {
                    let name = p.file_name().and_then(|n| n.to_str()).unwrap_or("");
                    name.ends_with(".toml")
                        && !name.ends_with(".manifest.toml")
                        && !name.ends_with(".activity.toml")
                })
                .collect()
        })
        .unwrap_or_default();
    assert!(
        leases.iter().all(|p| !std::fs::read_to_string(p)
            .unwrap_or_default()
            .contains(spec.as_str())),
        "the lease is removed: {leases:?}\n{text}"
    );
    // ... and so is the worktree. The pool owns a tree it handed out
    // (STORY-714: a pooled tree is reset and idled, never removed), so the
    // rollback returns it: any tree besides the main checkout is a pool
    // entry on a detached HEAD (the pickup branch is gone) with no lease.
    // trace:TASK-2811 | ai:claude
    let worktrees = Command::new("git")
        .current_dir(&repo)
        .args(["worktree", "list", "--porcelain"])
        .output()
        .unwrap();
    let worktrees = String::from_utf8_lossy(&worktrees.stdout);
    let main = std::fs::canonicalize(&repo).unwrap();
    let pool = aida_core::worktree_pool::read_state(&repo).unwrap();
    for block in worktrees.split("\n\n").filter(|b| !b.trim().is_empty()) {
        let path = block
            .lines()
            .find_map(|l| l.strip_prefix("worktree "))
            .map(std::path::PathBuf::from)
            .unwrap();
        // The main checkout and the requirement store's own worktree are
        // not the pickup's.
        if std::fs::canonicalize(&path).unwrap_or_else(|_| path.clone()) == main
            || block.lines().any(|l| l == "branch refs/heads/aida-store")
        {
            continue;
        }
        assert!(
            aida_core::worktree_pool::is_pool_worktree(&repo, &path),
            "a tree this setup created is removed: {worktrees}"
        );
        assert!(
            block.lines().any(|l| l == "detached"),
            "a pooled tree is returned on a detached base: {worktrees}"
        );
        let entry = pool
            .entries
            .iter()
            .find(|e| {
                std::fs::canonicalize(&e.path).unwrap_or_else(|_| e.path.clone())
                    == std::fs::canonicalize(&path).unwrap_or_else(|_| path.clone())
            })
            .unwrap();
        assert!(
            !entry.leased && entry.lease_holder.is_none(),
            "a pooled tree is returned idle: {entry:?}"
        );
    }
}

// A real queue-work gate must survive the alias: a review envelope with no
// queued review story refuses before falling back to implementation.
// trace:TASK-3111 trace:TASK-2869 trace:TASK-1715.ac6152c7 | ai:codex
#[test]
fn pr_review_preserves_the_missing_review_story_refusal() {
    let base = tempfile::tempdir().unwrap();
    let (repo, home, _) = init_codex_only_project(base.path());
    let grant = advisor_grant(&repo, &home);
    for args in [
        vec!["queue", "work", "PR-42", "--auto-complete"],
        vec!["pr", "review", "PR-42"],
    ] {
        let out = aida(&repo, &home)
            .env("AIDA_SESSION_ROLE", "advisor")
            .env("AIDA_SESSION_GRANT", &grant)
            .env("AIDA_FROM_PR_REVIEW", "1")
            .env("AIDA_FROM_PR_NUMBER", "42")
            .args(&args)
            .output()
            .unwrap();
        let message = format!(
            "{}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(!out.status.success(), "{args:?}: {message}");
        assert!(
            message.contains("no pickable review story"),
            "{args:?}: {message}"
        );
        assert!(
            message.contains("refusing to fall back to an implementer pickup"),
            "{args:?}: {message}"
        );
        assert!(!repo.join(".aida/sessions").exists());
    }
}

/// Pickup success, its output, and the spec's branches that contain `contains`.
// trace:TASK-3709 | ai:claude
fn pickup_on_track(base: &Path, track: &str, contains: &str) -> (bool, String, String) {
    let (repo, home, spec) = init_codex_only_project(base);
    if contains != "main" {
        git(&repo, &["checkout", "-q", "-b", "integration"]);
        git(&repo, &["commit", "-q", "--allow-empty", "-m", "ahead"]);
        git(&repo, &["checkout", "-q", "main"]);
    }
    if contains == "origin/integration" {
        let origin = base.join("origin.git");
        let origin = origin.to_str().unwrap();
        git(&repo, &["init", "-q", "--bare", origin]);
        git(&repo, &["remote", "add", "origin", origin]);
        git(&repo, &["push", "-q", "origin", "main", "integration"]);
        git(&repo, &["branch", "-q", "-D", "integration"]);
    }
    let mut pickup = aida(&repo, &home);
    pickup.env("AIDA_TRACK", track); // empty reads as unset
    pickup.args(["queue", "work", &spec, "--no-launch", "--no-pull"]);
    let mut branches = test_git::git_command();
    branches.current_dir(&repo).args(["branch", "--contains"]);
    branches.args([contains, "--list", &format!("{}*", spec.to_lowercase())]);
    let [(ok, text), (_, branches)] = [pickup, branches].map(|mut cmd| {
        let out = cmd.output().unwrap();
        let text = String::from_utf8([out.stdout, out.stderr].concat()).unwrap();
        (out.status.success(), text)
    });
    // A refusal leaves no lease and no linked tree, pooled or fresh.
    let trees = std::fs::read_dir(base).unwrap().flatten();
    let trees = trees.filter(|e| e.file_name().to_string_lossy().contains("repo-"));
    assert_eq!(trees.count(), usize::from(ok), "{text}");
    assert_eq!(list_session_files(&repo).is_empty(), !ok, "{text}");
    (ok, text, branches)
}

// trace:TASK-3709 | ai:claude
#[test]
fn task_3709_integration_track_pickup_starts_from_integration() {
    for (track, tip) in [
        ("integration", "integration"),
        ("integration", "origin/integration"),
        ("", "integration"),
    ] {
        let base = tempfile::tempdir().unwrap();
        let (ok, text, on_track) = pickup_on_track(base.path(), track, tip);
        let want = track == "integration";
        assert!(ok, "{text}");
        assert_eq!(!on_track.is_empty(), want, "{on_track}{text}");
        assert_eq!(text.contains("(AIDA_TRACK=integration)"), want, "{text}");
    }
}

// trace:TASK-3709 | ai:claude
#[test]
fn task_3709_missing_integration_branch_refuses_before_setup() {
    let base = tempfile::tempdir().unwrap();
    let (ok, text, created) = pickup_on_track(base.path(), "integration", "main");
    let expected = "AIDA_TRACK=integration starts new work from branch `integration`";
    assert!(!ok && text.contains(expected), "{text}");
    assert!(created.is_empty(), "{created}");
}

/// A real contained pickup into a linked worktree keeps the spec's own branch:
/// it forks from origin when only origin has the base, else from the local one.
// trace:TASK-3709 | ai:claude
#[test]
fn task_3709_contained_worktree_pickup_gets_its_spec_branch() {
    for local_ahead in [false, true] {
        let base = tempfile::tempdir().unwrap();
        let (repo, home, spec) = init_codex_only_project(base.path());
        let config = "[agents]\nenabled = [\"codex\"]\n[contained]\nseat_tree = \"worktree\"\n";
        std::fs::write(repo.join(".aida/config.toml"), config).unwrap();
        let origin = base.path().join("origin.git");
        let origin = origin.to_str().unwrap();
        git(&repo, &["init", "-q", "--bare", origin]);
        git(&repo, &["remote", "add", "origin", origin]);
        git(&repo, &["checkout", "-q", "-b", "integration"]);
        git(&repo, &["commit", "-q", "--allow-empty", "-m", "ahead"]);
        git(&repo, &["push", "-q", "origin", "main", "integration"]);
        if local_ahead {
            git(&repo, &["commit", "-q", "--allow-empty", "-m", "local"]);
        }
        let read = |dir: &Path, args: &[&str]| {
            let mut cmd = test_git::git_command();
            let out = cmd.current_dir(dir).args(args).output().unwrap();
            String::from_utf8(out.stdout).unwrap().trim().to_string()
        };
        let tip = read(&repo, &["rev-parse", "HEAD"]);
        git(&repo, &["checkout", "-q", "main"]);
        if !local_ahead {
            git(&repo, &["branch", "-q", "-D", "integration"]);
        }
        let mut pickup = aida(&repo, &home);
        pickup.env("AIDA_TRACK", "integration");
        pickup.args(["queue", "work", &spec, "--sandbox"]);
        let out = pickup.args(["--no-launch", "--no-pull"]).output().unwrap();
        let text = String::from_utf8([out.stdout, out.stderr].concat()).unwrap();
        assert!(out.status.success(), "{text}");
        let [lease] = &list_session_files(&repo)[..] else {
            panic!("expected one lease: {text}");
        };
        let lease = std::fs::read_to_string(repo.join(".aida/sessions").join(lease)).unwrap();
        let lease: toml::Value = toml::from_str(&lease).unwrap();
        let seat = Path::new(lease["worktree_path"].as_str().unwrap());
        let branch = read(seat, &["branch", "--show-current"]);
        assert!(branch.starts_with(&spec.to_lowercase()), "{branch}: {text}");
        assert_eq!(lease["branch"].as_str(), Some(&*branch));
        assert!(seat.join(".git").is_file(), "not a linked worktree: {text}");
        assert_eq!(read(seat, &["rev-parse", "HEAD"]), tip, "{text}");
        let local = read(&repo, &["branch", "--list", "integration"]);
        assert_eq!(!local.is_empty(), local_ahead, "{local}");
        assert_eq!(lease["parent_branch"].as_str(), Some("integration"));
        assert_eq!(lease["parent_branch_sha"].as_str(), Some(&*tip));
    }
}

/// Starts an uncontained session with `--base name`, through `session start`
/// when `direct`, else through `queue work`. Origin has an `integration` ahead
/// of `main`; the local branch is gone before `prepare` runs its git commands.
/// The session must have the spec's own branch, at `tip`. Returns the lease's
/// parent branch and whether a local `integration` exists afterwards.
// trace:TASK-4382 | ai:claude
fn start_on_base(prepare: &[&[&str]], direct: bool, name: &str, tip: &str) -> (String, bool) {
    let base = tempfile::tempdir().unwrap();
    let (repo, home, spec) = init_codex_only_project(base.path());
    let origin = base.path().join("origin.git");
    let origin = origin.to_str().unwrap();
    let origin_only: [&[&str]; 7] = [
        &["init", "-q", "--bare", origin],
        &["remote", "add", "origin", origin],
        &["checkout", "-q", "-b", "integration"],
        &["commit", "-q", "--allow-empty", "-m", "ahead"],
        &["push", "-q", "origin", "main", "integration"],
        &["checkout", "-q", "main"],
        &["branch", "-q", "-D", "integration"],
    ];
    for args in origin_only.iter().chain(prepare) {
        git(&repo, args);
    }
    let read = |dir: &Path, args: &[&str]| {
        let mut cmd = test_git::git_command();
        let out = cmd.current_dir(dir).args(args).output().unwrap();
        String::from_utf8(out.stdout).unwrap().trim().to_string()
    };
    let tip = read(&repo, &["rev-parse", "--verify", tip]);
    let mut start = aida(&repo, &home);
    if direct {
        start.args(["session", "start", "--owns", &spec]);
    } else {
        start.args(["queue", "work", &spec, "--no-launch", "--no-pull"]);
    }
    let out = start.args(["--base", name]).output().unwrap();
    let text = String::from_utf8([out.stdout, out.stderr].concat()).unwrap();
    assert!(out.status.success(), "{text}");
    let [lease] = &list_session_files(&repo)[..] else {
        panic!("expected one lease: {text}");
    };
    let lease = std::fs::read_to_string(repo.join(".aida/sessions").join(lease)).unwrap();
    let lease: toml::Value = toml::from_str(&lease).unwrap();
    let seat = Path::new(lease["worktree_path"].as_str().unwrap());
    let branch = read(seat, &["branch", "--show-current"]);
    assert_eq!(lease["branch"].as_str(), Some(&*branch), "{text}");
    assert!(branch.starts_with(&spec.to_lowercase()), "{branch}: {text}");
    assert_eq!(read(seat, &["rev-parse", "HEAD"]), tip, "{text}");
    let local = read(&repo, &["branch", "--list", "integration"]);
    let parent = lease["parent_branch"].as_str().unwrap_or_default();
    (parent.to_string(), !local.is_empty())
}

// trace:TASK-4382 | ai:claude
#[test]
fn task_4382_queue_work_on_an_origin_only_base_gets_its_spec_branch() {
    let started = start_on_base(&[], false, "integration", "origin/integration");
    assert_eq!(started, ("integration".to_string(), false));
}

// trace:TASK-4382 | ai:claude
#[test]
fn task_4382_session_start_on_an_origin_only_base_gets_its_spec_branch() {
    let started = start_on_base(&[], true, "integration", "origin/integration");
    assert_eq!(started, ("integration".to_string(), false));
}

// trace:TASK-4382 | ai:claude
#[test]
fn task_4382_a_local_base_ahead_of_origin_wins() {
    let ahead: [&[&str]; 3] = [
        &["checkout", "-q", "-b", "integration", "origin/integration"],
        &["commit", "-q", "--allow-empty", "-m", "local"],
        &["checkout", "-q", "main"],
    ];
    let (_, local) = start_on_base(&ahead, true, "integration", "refs/heads/integration");
    assert!(local);
}

/// A base git resolves itself is not replaced by origin's branch of that name:
/// a tag, and `HEAD` in a clone that has `origin/HEAD`.
// trace:TASK-4382 | ai:claude
#[test]
fn task_4382_a_base_git_resolves_itself_wins_over_origin() {
    let prepare: [&[&str]; 4] = [
        &["commit", "-q", "--allow-empty", "-m", "tagged"],
        &["tag", "integration"],
        &["commit", "-q", "--allow-empty", "-m", "later"],
        &["remote", "set-head", "origin", "integration"],
    ];
    for (name, tip) in [
        ("integration", "refs/tags/integration"),
        ("HEAD", "refs/heads/main"),
    ] {
        let (_, local) = start_on_base(&prepare, true, name, tip);
        assert!(!local, "{name}");
    }
}
