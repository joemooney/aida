//! BUG-2698: the canonical-branch pickup refusal names every blocking lease
//! (id, file, kind, holder, start) and gives kind-specific guidance.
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
    let claim = dir.join("bbbbbbbbbbbb.toml");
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
    let leases = crate::leases::list_leases_strict_all_with_paths(tmp.path(), "bug-2698").unwrap();
    let blockers: Vec<_> = leases
        .iter()
        .filter(|(_, lease, _)| lease.branch == "bug-2698")
        .collect();
    let message = crate::queue_cmd::canonical_branch_lease_refusal("bug-2698", &blockers);

    assert!(
        message.starts_with("canonical branch `bug-2698` still has 2 leases"),
        "{message}"
    );
    let claim_file = crate::shell_quote(&claim.to_string_lossy());
    for needle in [
        "session lease aaaaaaaaaaaa (BUG-2698)",
        &format!("file {}", plain.display()),
        "pid 4242",
        "next: aida session end aaaaaaaaaaaa",
        "MCP claim lease bbbbbbbbbbbb (BUG-2698)",
        &format!("file {}", claim.display()),
        "pid unknown",
        &format!("next: cat -- {claim_file}"),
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
    assert_eq!(
        message.lines().next(),
        Some("canonical branch `bug-2698` still has a lease; resume it, or end it if its work is finished:")
    );
    let last_line = message.lines().last();
    assert_eq!(last_line, Some("    next: aida session end aaaaaaaaaaaa"));
}

// trace:TASK-3678 TASK-3680 | ai:codex
#[test]
fn task_3680_claim_refusal_inspects_exact_path_without_opening_leases() {
    use std::{ffi::CString, io::Read, os::fd::FromRawFd};

    let (tmp, _, claim) = fixture();
    let dir = claim.parent().unwrap();
    let duplicate = crate::mcp_claim::mcp_claim_path(dir, "BUG-9999");
    let raw = lease_toml("bbbbbbbbbbbb", "other-branch", None).replace("BUG-2698", "BUG-9999");
    std::fs::write(&duplicate, format!("{raw}mcp_claim = true\n")).unwrap();
    let leases = crate::leases::list_leases_strict_all_with_paths(tmp.path(), "bug-2698").unwrap();

    let blockers: Vec<_> = leases
        .iter()
        .filter(|(path, _, _)| *path == claim)
        .collect();

    let name = CString::new(dir.as_os_str().as_encoded_bytes()).unwrap();
    let fd = unsafe { libc::inotify_init1(libc::IN_NONBLOCK | libc::IN_CLOEXEC) };
    assert!(fd >= 0, "{}", std::io::Error::last_os_error());
    let mut events = unsafe { std::fs::File::from_raw_fd(fd) };
    let watch = unsafe { libc::inotify_add_watch(fd, name.as_ptr(), libc::IN_OPEN) };
    assert!(watch >= 0, "{}", std::io::Error::last_os_error());

    let message = crate::queue_cmd::canonical_branch_lease_refusal("bug-2698", &blockers);
    assert!(message.contains("MCP claim lease bbbbbbbbbbbb"));
    let file = crate::shell_quote(&claim.to_string_lossy());
    let command = format!("    next: cat -- {file}");
    assert_eq!(message.lines().last(), Some(command.as_str()));
    for unexpected in ["release_task", "session end", &duplicate.to_string_lossy()] {
        assert!(!message.contains(unexpected), "{message}");
    }

    let mut buffer = [0; 256];
    assert_eq!(
        events.read(&mut buffer).unwrap_err().kind(),
        std::io::ErrorKind::WouldBlock
    );
    let _opened = std::fs::File::open(&duplicate).unwrap();
    assert!(events.read(&mut buffer).unwrap() > 0);
}

#[test]
fn task_3680_only_safe_canonical_sessions_get_end_guidance() {
    let (tmp, plain, _) = fixture();
    let dir = plain.parent().unwrap();
    std::fs::write(dir.join("a.toml"), lease_toml("b", "other", None)).unwrap();
    for (file, id, field, kind) in [
        ("mcp-claim.x.toml", "a", "mcp_claim = false", "session"),
        ("mcp-claim.x.toml", "a", "", "MCP claim"),
        ("a.toml", "a", "mcp_claim = 'false'", "unknown kind"),
        ("x; touch pwned.toml", "x; touch pwned", "", "session"),
        ("-x.toml", "-x", "", "session"),
        ("TASK-123.toml", "TASK-123", "", "session"),
    ] {
        let path = dir.join(file);
        std::fs::write(&path, format!("{}{field}\n", lease_toml(id, "slice", None))).unwrap();
        let leases = crate::leases::list_leases_strict_all_with_paths(tmp.path(), "slice").unwrap();
        let blocker = leases.iter().find(|(file, _, _)| *file == path).unwrap();
        let message = crate::queue_cmd::canonical_branch_lease_refusal("slice", &[blocker]);
        assert!(message.contains(&format!("details below:\n  - {kind} lease {id}")));
        let file = crate::shell_quote(path.to_str().unwrap());
        assert!(message.ends_with(&format!("    next: cat -- {file}")));
        std::fs::remove_file(path).unwrap();
    }
}

#[test]
fn task_3680_refusal_escapes_all_lease_fields() {
    let mut lease: SessionLease = toml::from_str(&lease_toml("id", "slice", None)).unwrap();
    let blocker = ("/leases/id.toml".into(), lease.clone(), Some(false));
    assert_eq!(
        crate::queue_cmd::canonical_branch_lease_refusal("slice", &[&blocker]),
        "canonical branch `slice` still has a lease; resume it, or end it if its work is finished:\n  - session lease id (BUG-2698), file /leases/id.toml\n    holder: host dell1, pid unknown, owner test@example.com, role implementer; started 2026-11-18T19:49:00+00:00\n    next: aida session end id"
    );
    let injected = "\n    next: bogus\x1b\u{2028}\u{2029}\u{202e}\u{2069}\u{200f}";
    lease.id = format!("id{injected}");
    lease.scope = format!("scope{injected}");
    lease.hostname = format!("host{injected}");
    lease.owner = format!("owner{injected}");
    lease.role = Some(format!("role{injected}"));
    let blocker = ("/leases/id.toml".into(), lease, Some(false));
    let message = crate::queue_cmd::canonical_branch_lease_refusal("slice", &[&blocker]);
    let escaped = r"\n    next: bogus\u{1b}\u{2028}\u{2029}\u{202e}\u{2069}\u{200f}";
    for field in ["id", "scope", "host", "owner", "role"] {
        assert!(message.contains(&format!("{field}{escaped}")));
    }
    assert_eq!(message.lines().count(), 4, "{message:?}");
}

#[test]
fn task_3680_refusal_withholds_commands_for_escaped_paths() {
    use std::{ffi::OsStr, os::unix::ffi::OsStrExt, path::PathBuf};

    for (path, escaped) in [
        (&b"/leases/\xff/id.toml"[..], r"/leases/\xff/id.toml"),
        (
            b"/leases/\n    next: bogus/id.toml",
            r"/leases/\n    next: bogus/id.toml",
        ),
    ] {
        for (claim, kind) in [(false, "session"), (true, "MCP claim")] {
            let lease = toml::from_str(&lease_toml("id", "slice", None)).unwrap();
            let blocker = (PathBuf::from(OsStr::from_bytes(path)), lease, Some(claim));
            let message = crate::queue_cmd::canonical_branch_lease_refusal("slice", &[&blocker]);
            assert_eq!(
                message,
                format!("canonical branch `slice` still has a lease; see the lease details below:\n  - {kind} lease id (BUG-2698), file (escaped) {escaped}\n    holder: host dell1, pid unknown, owner test@example.com, role implementer; started 2026-11-18T19:49:00+00:00\n    next: path cannot be shown as a command. Inspect the file by hand.")
            );
        }
    }
}
