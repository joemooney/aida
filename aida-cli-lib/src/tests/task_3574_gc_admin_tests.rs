use super::{git, repo};

// trace:TASK-3574 | ai:codex
#[test]
fn agent_gc_judges_leftover_owners_by_collision_suffixed_admin_path() {
    use crate::agent_registry_root::LeftoverOwners;
    use aida_core::liveness::LeaseState;
    use aida_core::mailbox_lifecycle::leftovers::{scan, scan_scoped, Owner, OwnerLiveness, Scope};
    use std::os::unix::fs::PermissionsExt;

    let repo = repo();
    let root = repo.path().canonicalize().unwrap();
    let external = tempfile::tempdir().unwrap();
    let first = external.path().canonicalize().unwrap().join("lane");
    let second = first.join("lane");
    let third = second.join("third");
    for checkout in [&first, &second, &third] {
        git(
            &root,
            &[
                "worktree",
                "add",
                "-q",
                "--detach",
                checkout.to_str().unwrap(),
            ],
        );
    }
    let admin = root.join(".git/worktrees/lane1");
    assert_eq!(
        git(&second, &["rev-parse", "--absolute-git-dir"]),
        admin.to_str().unwrap()
    );
    let owner = Owner::Worktree(admin.clone());
    let mut owners = LeftoverOwners {
        leases: vec![
            (first.clone(), LeaseState::Live),
            (second.clone(), LeaseState::Live),
        ],
        session_cwds: vec![],
        complete: true,
    };
    assert_eq!(owners.judge(&owner), OwnerLiveness::Live);

    let git_file = second.join(".git");
    let pointer = second.join("git-pointer");
    std::fs::remove_file(&git_file).unwrap();
    std::fs::write(
        &pointer,
        format!(
            "gitdir: ../../../{}/.git/worktrees/lane1\n",
            root.file_name().unwrap().to_str().unwrap()
        ),
    )
    .unwrap();
    std::os::unix::fs::symlink("git-pointer", &git_file).unwrap();
    assert_eq!(owners.judge(&owner), OwnerLiveness::Live);
    owners.leases.pop();
    assert_eq!(owners.judge(&owner), OwnerLiveness::Dead);

    let nested = second.join("nested");
    std::fs::create_dir(&nested).unwrap();
    owners.session_cwds.push(nested.clone());
    assert_eq!(owners.judge(&owner), OwnerLiveness::Live);

    let fake_admin = external.path().join("fake-admin");
    std::fs::create_dir(&fake_admin).unwrap();
    std::fs::write(fake_admin.join("HEAD"), "").unwrap();
    let first_pointer = first.join(".git");
    let saved = std::fs::read(&first_pointer).unwrap();
    std::fs::write(
        fake_admin.join("commondir"),
        root.join(".git").as_os_str().as_encoded_bytes(),
    )
    .unwrap();
    std::fs::write(
        fake_admin.join("gitdir"),
        first_pointer.as_os_str().as_encoded_bytes(),
    )
    .unwrap();
    owners.session_cwds.clear();
    for target in [&fake_admin, &root.join(".git/worktrees/third")] {
        std::fs::write(&first_pointer, format!("gitdir: {}\n", target.display())).unwrap();
        assert_eq!(owners.judge(&owner), OwnerLiveness::Unknown);
    }
    std::fs::write(first_pointer, saved).unwrap();

    std::fs::remove_dir_all(&admin).unwrap();
    owners.leases.push((second, LeaseState::Live));
    let marker = root.join(".git/aida/mail-lifecycle/nonce-era/lane1");
    scan(&root, false);
    std::fs::create_dir_all(marker.parent().unwrap()).unwrap();
    let record = serde_json::json!({
        "admin": "lane1", "admin_dir": admin, "dev": 1, "ino": 2,
    });
    std::fs::write(&marker, record.to_string()).unwrap();
    std::fs::set_permissions(&marker, std::fs::Permissions::from_mode(0o600)).unwrap();
    let assert_held = |owners: &LeftoverOwners, case: &str| {
        let scope = Scope {
            min_age: None,
            owner: &|owner| owners.judge(owner),
        };
        let result = scan_scoped(&root, true, &scope);
        assert_eq!(result.held.len(), 1, "{case}");
        assert_eq!(result.held[0].path, marker, "{case}");
        assert_eq!(result.held[0].owner, OwnerLiveness::Unknown, "{case}");
        assert!(marker.is_file(), "{case}");
    };
    std::fs::write(&pointer, format!("gitdir: {}\0\n", admin.display())).unwrap();
    assert_held(&owners, "live lease with a malformed pointer");
    std::fs::write(&pointer, format!("gitdir: {}\n", admin.display())).unwrap();
    assert_held(&owners, "live lease with a missing admin directory");
    std::fs::write(&pointer, format!("gitdir: {}\n", fake_admin.display())).unwrap();
    assert_held(
        &owners,
        "live lease with a pointer to a non-admin directory",
    );
    std::fs::remove_file(git_file).unwrap();
    assert_held(&owners, "live lease with a missing pointer");

    owners.leases.pop();
    owners.session_cwds.push(nested);
    assert_held(&owners, "live nested process with a missing pointer");
    owners.session_cwds.clear();
    owners.session_cwds.push(third.clone());
    assert_held(&owners, "live linked checkout below the missing pointer");
    owners.session_cwds.clear();
    owners.leases.push((third, LeaseState::Live));
    assert_held(&owners, "live linked lease below the missing pointer");
}
