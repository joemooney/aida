//! The linked-worktree git write set and its refusals (sketch §2, §4, §5.4).
// trace:TASK-HOME-2187 | ai:claude
use super::{linked_worktree_git_write_set, LaneGitSandbox, WorktreeGitRequest};
use std::path::{Path, PathBuf};
use std::process::Command;

fn git(dir: &Path, args: &str) {
    let out = Command::new("git")
        .current_dir(dir)
        .args("-c user.name=t -c user.email=t@t -c init.defaultBranch=main".split(' '))
        .args(args.split(' '))
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
}

/// A main checkout `<base>/<name>` with one commit and a linked worktree `wt1`.
fn fixture(base: &Path, name: &str) -> (PathBuf, PathBuf) {
    let main = base.join(name);
    std::fs::create_dir_all(&main).unwrap();
    git(&main, "init -q");
    git(&main, "commit -q --allow-empty -m c");
    let wt = base.join(format!("{name}-wt1"));
    git(&main, &format!("worktree add -q {} -b w1", wt.display()));
    let canon = |p: PathBuf| std::fs::canonicalize(p).unwrap();
    (canon(main), canon(wt))
}

fn request<'a>(main: &'a Path, wt: &'a Path, lane: &'a str) -> WorktreeGitRequest<'a> {
    WorktreeGitRequest {
        main,
        worktree: wt,
        lane,
        branch: "feature/x",
        agent: "Claude",
        sandbox: LaneGitSandbox::Outer {
            raw_git_writes: true,
        },
        publishes: true,
    }
}

fn tree(root: &Path) -> Vec<PathBuf> {
    let mut all = vec![root.to_path_buf()];
    let mut i = 0;
    while i < all.len() {
        let p = all[i].clone();
        if std::fs::symlink_metadata(&p).unwrap().is_dir() {
            all.extend(std::fs::read_dir(&p).unwrap().map(|e| e.unwrap().path()));
        }
        i += 1;
    }
    all.sort();
    all
}

/// Runs the function and asserts it created nothing under `root`.
fn run(root: &Path, req: &WorktreeGitRequest<'_>) -> Result<super::WorktreeGitWriteSet, String> {
    let before = tree(root);
    let got = linked_worktree_git_write_set(req);
    assert_eq!(
        before,
        tree(root),
        "the preflight must not create any state"
    );
    got
}

/// The exact §4 text; `lane` false names the admin dir permission.
fn refusal(agent: &str, wt: &Path, lane: bool, path: &Path, reason: &str) -> String {
    let permission = match lane {
        true => "the lane branch directory",
        false => "this worktree's git admin directory",
    };
    format!(
        "cannot start the {agent} implementer in {}: it needs write access to {permission} {}, \
         and {reason}.\nNothing was started. Give the seat a private clone (an `origin` remote \
         and `[contained] seat_tree = \"clone\"`), or start it from a normal terminal.",
        wt.display(),
        path.display()
    )
}

#[test]
fn task_home_2187_happy_path_grants_exactly_the_lane_write_set() {
    let tmp = tempfile::tempdir().unwrap();
    let (main, wt) = fixture(tmp.path(), "main");
    let set = run(tmp.path(), &request(&main, &wt, "l1")).unwrap();
    let c = main.join(".git");
    let a = c.join("worktrees/main-wt1");
    let lane_refs = c.join("refs/heads/aida-lane/l1");
    let lane_logs = c.join("logs/refs/heads/aida-lane/l1");
    assert_eq!(set.writable, vec![a.clone(), lane_refs, lane_logs]);
    let pins: Vec<_> = ["commondir", "gitdir", "locked", "config.worktree"]
        .map(|n| a.join(n))
        .into();
    assert_eq!(set.read_only, pins);
    let env: Vec<(String, String)> = [
        (
            "GIT_OBJECT_DIRECTORY",
            a.join("aida-objects").display().to_string(),
        ),
        (
            "GIT_ALTERNATE_OBJECT_DIRECTORIES",
            c.join("objects").display().to_string(),
        ),
        ("GIT_CONFIG_COUNT", "2".into()),
        ("GIT_CONFIG_KEY_0", "gc.auto".into()),
        ("GIT_CONFIG_VALUE_0", "0".into()),
        ("GIT_CONFIG_KEY_1", "maintenance.auto".into()),
        ("GIT_CONFIG_VALUE_1", "false".into()),
    ]
    .into_iter()
    .map(|(k, v)| (k.to_string(), v))
    .collect();
    assert_eq!(set.env, env);
    assert_eq!(set.local_branch.as_deref(), Some("aida-lane/l1/feature/x"));
    assert_eq!(set.remote_branch, "feature/x");
    // Nothing else under C: not C itself, its config, packed-refs, objects,
    // remotes, hooks, info, another worktree, or a branch outside the lane dir.
    git(
        &main,
        &format!("worktree add -q {}", tmp.path().join("wt2").display()),
    );
    let denied = ". config packed-refs objects refs refs/heads refs/heads/main refs/remotes hooks \
                  info worktrees worktrees/wt2 logs/refs/heads";
    for p in denied.split_whitespace().map(|d| c.join(d)) {
        for granted in &set.writable {
            assert!(
                !p.starts_with(granted),
                "{} is granted through {}",
                p.display(),
                granted.display()
            );
        }
    }
}

#[test]
fn task_home_2187_a_read_only_role_is_never_refused() {
    let tmp = tempfile::tempdir().unwrap();
    let (main, wt) = fixture(tmp.path(), "main");
    let mut req = request(&main, &wt, "l1");
    req.publishes = false;
    req.sandbox = LaneGitSandbox::Native;
    let set = run(tmp.path(), &req).unwrap();
    assert!(set.writable.is_empty() && set.env.is_empty() && set.local_branch.is_none());
    assert_eq!(
        set.read_only,
        vec![wt.join(".git"), main.join(".git/worktrees/main-wt1")]
    );
}

fn admin(main: &Path) -> PathBuf {
    main.join(".git/worktrees/main-wt1")
}

fn lane(main: &Path) -> PathBuf {
    main.join(".git/refs/heads/aida-lane/l1")
}

#[test]
fn task_home_2187_refuses_an_agent_without_raw_git_writes() {
    let tmp = tempfile::tempdir().unwrap();
    let (main, wt) = fixture(tmp.path(), "main");
    let mut req = request(&main, &wt, "l1");
    (req.agent, req.sandbox) = (
        "Antigravity",
        LaneGitSandbox::Outer {
            raw_git_writes: false,
        },
    );
    let reason = "this agent's sandbox never grants git metadata writes";
    let want = refusal("Antigravity", &wt, false, &admin(&main), reason);
    assert_eq!(run(tmp.path(), &req), Err(want));
}

#[test]
fn task_home_2187_refuses_the_native_posture() {
    let tmp = tempfile::tempdir().unwrap();
    let (main, wt) = fixture(tmp.path(), "main");
    let mut req = request(&main, &wt, "l1");
    (req.agent, req.sandbox) = ("Codex", LaneGitSandbox::Native);
    let reason = "Codex's own sandbox keeps every .git directory read-only";
    let want = refusal("Codex", &wt, false, &admin(&main), reason);
    assert_eq!(run(tmp.path(), &req), Err(want));
}

#[test]
fn task_home_2187_refuses_the_reftable_ref_backend() {
    let tmp = tempfile::tempdir().unwrap();
    let (main, wt) = fixture(tmp.path(), "main");
    let config = main.join(".git/config");
    let body =
        std::fs::read_to_string(&config).unwrap() + "[Extensions]\n\trefStorage = ReFtable # c\n";
    std::fs::write(&config, body).unwrap();
    let reason = "this repository stores branches in one reftable stack, so one lane's branch \
                  cannot be granted alone";
    let want = refusal("Claude", &wt, true, &lane(&main), reason);
    assert_eq!(run(tmp.path(), &request(&main, &wt, "l1")), Err(want));
}

#[test]
fn task_home_2187_refuses_an_unpinnable_path() {
    let reason = "its path cannot be granted exactly";
    // A character the sandbox rules cannot express (BUG-1982).
    let tmp = tempfile::tempdir().unwrap();
    let (main, wt) = fixture(&tmp.path().join("a[b"), "main");
    let want = refusal("Claude", &wt, false, &admin(&main), reason);
    assert_eq!(run(tmp.path(), &request(&main, &wt, "l1")), Err(want));
    // A hard-linked pin.
    let tmp = tempfile::tempdir().unwrap();
    let (main, wt) = fixture(tmp.path(), "main");
    std::fs::hard_link(admin(&main).join("gitdir"), tmp.path().join("alias")).unwrap();
    let want = refusal("Claude", &wt, false, &admin(&main), reason);
    assert_eq!(run(tmp.path(), &request(&main, &wt, "l1")), Err(want));
    // A symlink in the admin dir's path, through the worktree's pointer.
    let tmp = tempfile::tempdir().unwrap();
    let (main, wt) = fixture(tmp.path(), "main");
    std::os::unix::fs::symlink(main.join(".git"), tmp.path().join("link")).unwrap();
    let linked = tmp.path().join("link/worktrees/main-wt1");
    std::fs::write(wt.join(".git"), format!("gitdir: {}\n", linked.display())).unwrap();
    let want = refusal("Claude", &wt, false, &linked, reason);
    assert_eq!(run(tmp.path(), &request(&main, &wt, "l1")), Err(want));
    // A lane name that is not one plain ref component, then a symlinked lane dir.
    let (main, wt) = fixture(tmp.path(), "main2");
    let mut req = request(&main, &wt, "a/b");
    let nested = lane(&main).with_file_name("a/b");
    let want = refusal("Claude", &wt, true, &nested, reason);
    assert_eq!(run(tmp.path(), &req), Err(want));
    std::fs::create_dir_all(lane(&main).parent().unwrap()).unwrap();
    std::os::unix::fs::symlink(tmp.path(), lane(&main)).unwrap();
    req.lane = "l1";
    let want = refusal("Claude", &wt, true, &lane(&main), reason);
    assert_eq!(run(tmp.path(), &req), Err(want));
}

#[test]
fn task_home_2187_refuses_a_pointer_to_another_checkout() {
    let reason = "the worktree's .git pointer does not lead to a worktree of this checkout";
    let tmp = tempfile::tempdir().unwrap();
    let (main, _) = fixture(tmp.path(), "main");
    let (other, wt) = fixture(tmp.path(), "other");
    let want = refusal(
        "Claude",
        &wt,
        false,
        &other.join(".git/worktrees/other-wt1"),
        reason,
    );
    assert_eq!(run(tmp.path(), &request(&main, &wt, "l1")), Err(want));
    // A worktree with no pointer at all.
    std::fs::remove_file(wt.join(".git")).unwrap();
    let want = refusal("Claude", &wt, false, &wt.join(".git"), reason);
    assert_eq!(run(tmp.path(), &request(&main, &wt, "l1")), Err(want));
}
