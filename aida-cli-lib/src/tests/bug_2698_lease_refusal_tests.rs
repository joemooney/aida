//! BUG-2698: the canonical-branch pickup refusal names every blocking lease
//! (id, file, kind, holder, start) and the command that ends it.
// trace:BUG-2698 | ai:claude

use crate::leases::SessionLease;

fn lease_toml(id: &str, branch: &str, pid: Option<u32>) -> String {
    let mut raw = format!(
        "id = \"{id}\"\n\
         scope = \"BUG-2698\"\n\
         slug = \"bug-2698\"\n\
         owner = \"test@example.com\"\n\
         worktree_path = \"nonexistent-bug-2698\"\n\
         branch = \"{branch}\"\n\
         started_at = \"2026-11-18T19:49:00Z\"\n\
         hostname = \"dell1\"\n\
         role = \"implementer\"\n"
    );
    if let Some(pid) = pid {
        raw.push_str(&format!("creator_pid = {pid}\n"));
    }
    raw
}

/// One plain session lease and one MCP claim on the same branch, plus an
/// unrelated lease on another branch, written to a real sessions dir.
fn fixture() -> (tempfile::TempDir, std::path::PathBuf, std::path::PathBuf) {
    let tmp = tempfile::tempdir().unwrap();
    let dir = crate::leases::leases_dir(tmp.path());
    std::fs::create_dir_all(&dir).unwrap();
    let plain = dir.join("aaaaaaaaaaaa.toml");
    std::fs::write(&plain, lease_toml("aaaaaaaaaaaa", "bug-2698", Some(4242))).unwrap();
    let claim = crate::mcp_claim::mcp_claim_path(&dir, "BUG-2698");
    let claim_toml = lease_toml("bbbbbbbbbbbb", "bug-2698", None);
    std::fs::write(&claim, format!("{claim_toml}mcp_claim = true\n")).unwrap();
    std::fs::write(
        dir.join("cccccccccccc.toml"),
        lease_toml("cccccccccccc", "other-branch", Some(1)),
    )
    .unwrap();
    (tmp, plain, claim)
}

#[test]
fn bug_2698_strict_scan_keeps_each_lease_file_path_for_both_kinds() {
    let (tmp, plain, claim) = fixture();
    let leases = crate::leases::list_leases_strict_all_with_paths(tmp.path(), "bug-2698").unwrap();
    let path_of = |id: &str| {
        leases
            .iter()
            .find(|(_, lease, _)| lease.id == id)
            .map(|(path, _, _)| path.clone())
    };
    assert_eq!(path_of("aaaaaaaaaaaa"), Some(plain));
    assert_eq!(path_of("bbbbbbbbbbbb"), Some(claim));
    // The path-less listing is the same set of leases.
    let bare: Vec<SessionLease> = crate::leases::list_leases_strict_all(tmp.path()).unwrap();
    let with_paths: Vec<SessionLease> = leases.into_iter().map(|(_, lease, _)| lease).collect();
    assert_eq!(bare, with_paths);
}

#[test]
fn bug_2698_refusal_names_every_blocking_lease_with_path_holder_and_next_command() {
    let (tmp, plain, claim) = fixture();
    for (name, id, field) in [
        ("dddddddddddd.toml", "dddddddddddd", "mcp_claim = true\n"),
        ("mcp-claim.x.toml", "eeeeeeeeeeee", "mcp_claim = false\n"),
        ("mcp-claim.bad.toml", "ffffffffffff", "mcp_claim = 'true'\n"),
        ("mcp-claim.legacy.toml", "111111111111", ""),
    ] {
        let path = plain.with_file_name(name);
        std::fs::write(path, lease_toml(id, "bug-2698", None) + field).unwrap();
    }
    let leases = crate::leases::list_leases_strict_all_with_paths(tmp.path(), "bug-2698").unwrap();
    let blockers: Vec<_> = leases
        .iter()
        .filter(|(_, lease, _)| lease.branch == "bug-2698")
        .collect();
    let message = crate::queue_cmd::canonical_branch_lease_refusal("bug-2698", &blockers);

    assert!(
        message.starts_with("canonical branch `bug-2698` still has 6 leases"),
        "{message}"
    );
    for needle in [
        "session lease aaaaaaaaaaaa (BUG-2698)",
        &format!("file {}", plain.display()),
        "pid 4242",
        "next: aida session end aaaaaaaaaaaa",
        "MCP claim lease bbbbbbbbbbbb (BUG-2698)",
        "MCP claim lease dddddddddddd (BUG-2698)",
        "session lease eeeeeeeeeeee (BUG-2698)",
        "unknown kind of lease ffffffffffff (BUG-2698)",
        "next: inspect the lease file",
        "MCP claim lease 111111111111 (BUG-2698)",
        "next: inspect the legacy claim file (classified by filename)",
        &format!("file {}", claim.display()),
        "pid unknown",
        r#"next: MCP release_task({"lease_id":"bbbbbbbbbbbb"})"#,
        r#"next: MCP release_task({"lease_id":"dddddddddddd"})"#,
        "host dell1",
        "owner test@example.com",
        "role implementer",
        "started 2026-11-18T19:49:00+00:00",
    ] {
        assert!(
            message.contains(needle),
            "missing `{needle}` in:\n{message}"
        );
    }
    assert!(!message.contains("cccccccccccc"), "{message}");
    assert_eq!(message.matches("aida session end").count(), 2, "{message}");
    assert_eq!(message.matches("release_task").count(), 2, "{message}");
}

#[test]
fn bug_2698_refusal_uses_singular_for_one_lease() {
    let (tmp, _plain, _claim) = fixture();
    let leases = crate::leases::list_leases_strict_all_with_paths(tmp.path(), "bug-2698").unwrap();
    let blockers: Vec<_> = leases
        .iter()
        .filter(|(_, lease, _)| lease.id == "aaaaaaaaaaaa")
        .collect();
    let message = crate::queue_cmd::canonical_branch_lease_refusal("bug-2698", &blockers);
    assert!(
        message.starts_with("canonical branch `bug-2698` still has a lease;"),
        "{message}"
    );
    let last_line = message.lines().last();
    assert_eq!(last_line, Some("    next: aida session end aaaaaaaaaaaa"));
}

// trace:TASK-3678 | ai:codex
#[test]
fn task_3678_claim_refusal_suggests_only_mcp_release() {
    let (tmp, _plain, claim) = fixture();
    let leases = crate::leases::list_leases_strict_all_with_paths(tmp.path(), "bug-2698").unwrap();
    let blockers: Vec<_> = leases
        .iter()
        .filter(|(path, _, _)| *path == claim)
        .collect();
    let message = crate::queue_cmd::canonical_branch_lease_refusal("bug-2698", &blockers);
    assert!(message.contains(r#"next: MCP release_task({"lease_id":"bbbbbbbbbbbb"})"#));
    assert!(!message.contains("aida session end"), "{message}");
}

// trace:TASK-3680 | ai:codex
#[test]
fn bug_2698_refusal_keeps_scanned_kind_without_opening_replacement() {
    use std::{ffi::CString, io::Read, os::fd::FromRawFd};

    let (tmp, path, _) = fixture();
    let raw = lease_toml("aaaaaaaaaaaa", "bug-2698", Some(4242));
    std::fs::write(&path, format!("{raw}mcp_claim = true\n")).unwrap();
    let leases = crate::leases::list_leases_strict_all_with_paths(tmp.path(), "bug-2698").unwrap();
    let blocker = leases.iter().find(|(file, _, _)| *file == path).unwrap();
    let replacement = tmp.path().join("replacement");
    std::fs::write(&replacement, raw).unwrap();
    std::fs::rename(replacement, &path).unwrap();

    let name = CString::new(path.as_os_str().as_encoded_bytes()).unwrap();
    let fd = unsafe { libc::inotify_init1(libc::IN_NONBLOCK | libc::IN_CLOEXEC) };
    assert!(fd >= 0, "{}", std::io::Error::last_os_error());
    let mut events = unsafe { std::fs::File::from_raw_fd(fd) };
    let watch = unsafe { libc::inotify_add_watch(fd, name.as_ptr(), libc::IN_OPEN) };
    assert!(watch >= 0, "{}", std::io::Error::last_os_error());

    let message = crate::queue_cmd::canonical_branch_lease_refusal("bug-2698", &[blocker]);
    assert!(
        message.contains("MCP claim lease aaaaaaaaaaaa"),
        "{message}"
    );
    let mut buffer = [0; 256];
    assert_eq!(
        events.read(&mut buffer).unwrap_err().kind(),
        std::io::ErrorKind::WouldBlock
    );
    let _opened = std::fs::File::open(&path).unwrap();
    assert!(events.read(&mut buffer).unwrap() > 0);
}
