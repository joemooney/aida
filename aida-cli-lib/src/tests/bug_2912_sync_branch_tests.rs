//! BUG-2912: only a lease's holder records its worktree's new branch.
// trace:BUG-2912 | ai:claude
use crate::gate::lease_holder::holder_observed_alive as alive;
use crate::session::sync_lease_branch_at as sync_at;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

const L: &str = "m/.aida/sessions/b2912aaaaaaa.toml";

fn git(dir: &Path, args: &[&str]) {
    let mut cmd = crate::test_git::git_command();
    assert!(cmd.current_dir(dir).args(args).status().unwrap().success());
}

/// Repo `m`, worktree `w` on X, lease on `w` held by us, start `skew` ticks late.
fn fixture(skew: u64) -> (tempfile::TempDir, PathBuf) {
    let tmp = tempfile::tempdir().unwrap();
    let b = tmp.path().canonicalize().unwrap();
    std::fs::create_dir_all(b.join("m/.aida/sessions")).unwrap();
    crate::test_git::commit_fixture(&b.join("m"));
    git(&b.join("m"), &["branch", "Y"]);
    git(&b.join("m"), &["worktree", "add", "-q", "-b", "X", "../w"]);
    let pid = std::process::id();
    let mut id = aida_core::proc_identity::ProcIdentity::capture(pid).unwrap();
    id.starttime += skew;
    let node = aida_core::proc_identity::local_node_id();
    let rec = serde_json::json!({"version": 1, "node_id": node, "identity": id, "generation": "g"});
    let (rec, w) = (toml::Value::String(rec.to_string()), b.join("w"));
    let (ns, st) = (id.pidns_inode, id.starttime);
    std::fs::write(b.join(L), format!("id = \"b2912aaaaaaa\"\nscope = \"BUG-2912\"\nslug = \"s\"\nowner = \"o\"\nbranch = \"X\"\nhostname = \"h\"\nrole = \"implementer\"\nfuture_key = 1\nstarted_at = \"2026-12-09T00:00:00Z\"\nworktree_path = {w:?}\nholder_record = {rec}\nactive_pid = {pid}\npid_namespace = {ns}\nactive_pid_start_time = \"linux-starttime:{st}\"\n")).unwrap();
    (tmp, b)
}

type Alive<'a> = &'a dyn Fn(&aida_core::proc_identity::HolderRecord) -> bool;

/// Sync from `b/cwd` as `caller`: (outcome, audit count, lease file).
fn run(b: &Path, cwd: &str, caller: u32, ms: u64, alive: Alive) -> (String, usize, String) {
    let deadline = Instant::now() + Duration::from_millis(ms);
    let out = sync_at(&b.join("m"), &b.join(cwd), caller, None, deadline, alive);
    let out = out.map_or_else(|e| format!("{e:#}"), |v| format!("{v:?}"));
    let audits = crate::leases::load_session_activity(&b.join("m"), "b2912aaaaaaa");
    let body = std::fs::read_to_string(b.join(L)).unwrap();
    (out, audits.entries.len(), body)
}

fn refused(t: (String, usize, String), want: &str) {
    let unchanged = t.1 == 0 && t.2.contains("branch = \"X\"");
    assert!(t.0.contains(want) && unchanged, "{want}: {t:?}");
}

#[test]
fn bug_2912_holder_syncs_only_its_own_worktree_branch() {
    let (_t, b) = fixture(0);
    let (me, w) = (std::process::id(), b.join("w"));
    let before = std::fs::read_to_string(b.join(L)).unwrap();
    git(&w, &["checkout", "-q", "--detach"]);
    refused(
        run(&b, "w", me, 5000, &alive),
        "detached or unknown HEAD; lease left on X",
    ); // T4
    std::fs::create_dir_all(b.join("w/n")).unwrap();
    crate::test_git::commit_fixture(&b.join("w/n"));
    refused(run(&b, "w/n", me, 5000, &alive), "is not the top of lease"); // T8
    git(&w, &["checkout", "-q", "Y"]);
    let (r, n, body) = run(&b, "w", me, 5000, &alive);
    assert_eq!((r.as_str(), n), (r#"Some(("X", "Y"))"#, 1), "T1 T6");
    let want = before.replace("branch = \"X\"", "branch = \"Y\"");
    assert_eq!(body, want, "T1: only the branch changes");
    let held = |br| crate::session_start::review_branch_conflicts(&b.join("m"), br).len();
    assert_eq!((held("X"), held("Y")), (0, 1), "T1");
    assert_eq!(run(&b, "w", me, 5000, &alive).0, "None", "T1 no-op");
}

#[test]
fn bug_2912_non_holder_and_reused_start_are_refused() {
    let (_t, b) = fixture(0);
    git(&b.join("w"), &["checkout", "-q", "Y"]);
    let parent = std::os::unix::process::parent_id();
    refused(run(&b, "w", parent, 5000, &alive), "not the holder"); // T2
    let (_t, b) = fixture(7);
    git(&b.join("w"), &["checkout", "-q", "Y"]);
    refused(
        run(&b, "w", std::process::id(), 5000, &|_| true),
        "not the holder",
    ); // T3
}

#[test]
fn bug_2912_held_lock_errors_by_the_deadline() {
    let (_t, b) = fixture(0);
    git(&b.join("w"), &["checkout", "-q", "Y"]);
    let lock = std::fs::File::create(b.join("m/.aida/sessions/.lease-write.lock")).unwrap();
    fs2::FileExt::lock_exclusive(&lock).unwrap();
    let ((tx, rx), b2) = (std::sync::mpsc::channel(), b.clone());
    std::thread::spawn(move || tx.send(run(&b2, "w", std::process::id(), 200, &alive)));
    let t = rx.recv_timeout(Duration::from_secs(5));
    refused(t.expect("T5: the call ignored its deadline"), "lock"); // T5
}
