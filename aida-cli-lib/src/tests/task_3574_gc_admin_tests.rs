use super::{git, repo};

// trace:TASK-3574 | ai:codex
#[test]
fn agent_gc_judges_leftover_owners_by_collision_suffixed_admin_path() {
    use crate::agent_registry_root::LeftoverOwners;
    use aida_core::liveness::LeaseState;
    use aida_core::mailbox_lifecycle::leftovers::{Owner, OwnerLiveness};

    let repo = repo();
    let root = repo.path().canonicalize().unwrap();
    let first = root.join("first/lane");
    let second = root.join("second/lane");
    for checkout in [&first, &second] {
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
    std::fs::remove_dir_all(admin.parent().unwrap()).unwrap();

    let owner = Owner::Worktree(admin);
    let mut owners = LeftoverOwners {
        leases: vec![
            (first, LeaseState::Live),
            (second.clone(), LeaseState::Live),
        ],
        session_cwds: vec![],
        complete: true,
    };
    assert_eq!(owners.judge(&owner), OwnerLiveness::Live);

    let git_file = second.join(".git");
    std::fs::remove_file(&git_file).unwrap();
    std::fs::write(
        second.join("git-pointer"),
        "gitdir: ../../.git/worktrees/lane1\n",
    )
    .unwrap();
    std::os::unix::fs::symlink("git-pointer", git_file).unwrap();
    assert_eq!(owners.judge(&owner), OwnerLiveness::Live);
    owners.leases.pop();
    assert_eq!(owners.judge(&owner), OwnerLiveness::Dead);

    let nested = second.join("nested");
    std::fs::create_dir(&nested).unwrap();
    owners.session_cwds.push(nested);
    assert_eq!(owners.judge(&owner), OwnerLiveness::Live);
}
