use super::pickup_launch_rollback_tests::{distributed_store, start, start_with_rollback};
use super::tests::{fixture, git_ok};
use crate::{claim_record, coordination};
use aida_core::{git_ops, Comment, Requirement, RequirementStatus};
use std::os::unix::fs::{symlink, PermissionsExt};
use std::{fs, path::Path};

const SPEC: &str = "BUG-2970";
const OBJECT: &str = "objects/BUG/000/BUG-NODE-1.yaml";
const TRACKING: &str = "refs/remotes/origin/aida-store";

fn origin_blob(origin: &Path, rel: &str) -> String {
    git_ok(origin, &["show", &format!("aida-store:{rel}")])
}

#[test]
fn restart_replaces_own_ended_claim() {
    if crate::test_env::run_path_isolated_test() {
        return;
    }
    let _scan = aida_core::mailbox_lifecycle::activation::test_writer_scan(true);
    let failures = ["rewritten", "unleased", "rollback", "kept"];
    for race in ["before refresh", "none", "rejected push"]
        .into_iter()
        .chain(failures)
    {
        let fx = fixture();
        let (store, origin) = distributed_store(&fx);
        let gh = fx.root.join("gh");
        crate::test_exec::write_executable(
            &gh,
            "#!/bin/sh\ncase \" $* \" in *' -q '*|*' --jq '*) exit 0;; esac\necho '[]'\n",
        );
        let environment = aida_core::exec_context::Environment::capture();
        let path = format!("{}:{}", fx.root.display(), environment.var("PATH").unwrap());
        let _ambient = crate::test_env::AmbientGuard::hermetic_with_seat_and(
            &fx.main,
            "implementer",
            &[],
            &[("PATH", Some(&path)), ("AIDA_TEST_GH_BINARY", gh.to_str())],
        );
        fs::write(
            fx.main.join(".aida/config.toml"),
            "store_path = \".aida-store\"\n[forge]\nprovider = \"github\"\n",
        )
        .unwrap();
        let mut req = Requirement::new("admission".into(), "fixture".into());
        req.spec_id = Some("BUG-NODE-1".into());
        req.agreed_id = Some(SPEC.into());
        req.status = if race == "unleased" {
            RequirementStatus::Draft
        } else {
            RequirementStatus::Approved
        };
        fs::create_dir_all(store.join(OBJECT).parent().unwrap()).unwrap();
        fs::write(store.join(OBJECT), serde_yaml::to_string(&req).unwrap()).unwrap();
        let retired = aida_core::node_alias::RETIRED_IDS_TOML_REL;
        fs::create_dir_all(store.join("registry")).unwrap();
        let uuid = req.id;
        let map = format!("[[retired]]\nold='BUG-1-42'\nnew='BUG-NODE-1'\nuuid='{uuid}'\n");
        fs::write(store.join(retired), map).unwrap();
        git_ops::add(&store, &[OBJECT, retired]).unwrap();
        git_ops::commit(&store, "seed spec").unwrap();
        assert!(git_ops::push(&store, "origin", "aida-store").unwrap());
        let file = coordination::claim_path(&store, SPEC);
        let rel = file.strip_prefix(&store).unwrap().to_str().unwrap();
        let record = claim_record::path(&fx.main, SPEC);
        if failures.contains(&race) {
            let shim = fx.root.join("git");
            let pending = store.join(retired);
            let install = |pattern: &str, action: &str| {
                crate::test_exec::write_executable(&shim, &format!(
                    "#!/bin/sh\nset -eu\ncase \" $* \" in *'{pattern}'*) rm '{}'; {action};; esac\nexec /usr/bin/git \"$@\"\n",
                    shim.display(),
                ));
            };
            let push = " push --end-of-options origin ";
            match race {
                "rewritten" => {
                    install(push, &format!(
                        "cd '{}'; /usr/bin/git commit --amend -qm rewritten; peer=$(/usr/bin/git commit-tree 'HEAD~1^{{tree}}' -p HEAD~1 -m peer); /usr/bin/git push origin \"$peer:refs/heads/aida-store\"",
                        store.display(),
                    ));
                    let error = start(SPEC, None).err().unwrap().to_string();
                    assert!(error.contains("was not dropped"), "{error}");
                }
                "unleased" => {
                    let pending = pending.display();
                    install(
                        push,
                        &format!("/usr/bin/git \"$@\"; echo '# pending' >> '{pending}'; exit 0"),
                    );
                    let result = start_with_rollback(SPEC, None, false);
                    let error = result.err().unwrap().to_string();
                    assert!(error.contains("is Draft"), "{error}");
                    req.status = RequirementStatus::Approved;
                    fs::write(store.join(OBJECT), serde_yaml::to_string(&req).unwrap()).unwrap();
                }
                _ => {
                    let receipt = start(SPEC, None).unwrap();
                    let tree = crate::list_leases(&fx.main).pop().unwrap().worktree_path;
                    let git = tree.join(".git");
                    if race == "kept" {
                        let held = origin_blob(&origin, rel);
                        fs::rename(&git, tree.join("parked")).unwrap();
                        drop(receipt);
                        assert!(fs::read_to_string(&record)
                            .unwrap()
                            .contains("state = \"held\""));
                        assert!(start(SPEC, Some("different-branch")).is_err());
                        assert_eq!(origin_blob(&origin, rel), held);
                        fs::rename(tree.join("parked"), git).unwrap();
                        continue;
                    }
                    let fetch =
                        " fetch --no-write-fetch-head --no-tags origin refs/heads/aida-store:";
                    install(
                        fetch,
                        &format!("echo '# pending' >> '{}'", pending.display()),
                    );
                    drop(receipt);
                    assert!(!tree.exists() && crate::list_leases(&fx.main).is_empty());
                }
            }
            let old = coordination::read_claim(&file).unwrap().claim_id;
            if race == "rewritten" {
                git_ops::pull_rebase(&store, "origin", "aida-store").unwrap();
                assert!(git_ops::push(&store, "origin", "aida-store").unwrap());
                let orphan: coordination::Claim =
                    toml::from_str(&origin_blob(&origin, rel)).unwrap();
                assert_eq!(orphan.claim_id, old);
            }
            start(SPEC, None)
                .unwrap_or_else(|error| panic!("{race}: {error:#}"))
                .disarm();
            let claim: coordination::Claim = toml::from_str(&origin_blob(&origin, rel)).unwrap();
            assert_ne!(claim.claim_id, old, "{race}");
            let new = coordination::read_claim(&file).unwrap().claim_id;
            assert_eq!(new, claim.claim_id);
            if race != "rewritten" {
                assert!(origin_blob(&origin, retired).contains("# pending"));
            }
            continue;
        }
        let mut receipt = start(SPEC, None).unwrap();
        let id = receipt.lease_id.clone().unwrap();
        receipt.disarm();

        let old = origin_blob(&origin, rel);
        let blob = || {
            let out = crate::test_git::git_command()
                .current_dir(&origin)
                .args(["cat-file", "blob", &format!("aida-store:{rel}")])
                .output()
                .unwrap();
            assert!(out.status.success(), "{out:?}");
            out.stdout
        };
        let before = blob();
        aida_core::db::with_store_write_lock(&store, || {
            let mut req: Requirement = serde_yaml::from_slice(&fs::read(store.join(OBJECT))?)?;
            assert_eq!(req.status, RequirementStatus::InProgress);
            req.add_comment(Comment::new("lane".into(), "pending write".into()));
            fs::write(store.join(OBJECT), serde_yaml::to_string(&req)?)?;
            Ok(())
        })
        .unwrap();
        crate::session_end::session_end(
            Some(&id),
            None,
            None,
            true,
            true,
            false,
            false,
            false,
            true,
            false,
            true,
            false,
        )
        .unwrap();
        assert_eq!(blob(), before, "R1");
        req = serde_yaml::from_slice(&fs::read(store.join(OBJECT)).unwrap()).unwrap();
        assert_eq!(req.status, RequirementStatus::Approved, "R1");
        git_ops::add(&store, &[OBJECT]).unwrap();
        git_ops::commit(&store, "approve restart").unwrap();
        assert!(git_ops::push(&store, "origin", "aida-store").unwrap());
        let old_claim: coordination::Claim = toml::from_str(&old).unwrap();
        let mut successor = old_claim.clone();
        let old_id = successor.claim_id.clone().unwrap();
        successor.claim_id = Some("successor".into());
        let next = toml::to_string(&successor).unwrap();
        fs::write(&file, format!("{old}\n")).unwrap();

        let recover = |row, expected| {
            let before = blob();
            for observed in [true, false] {
                let path = store.join(OBJECT);
                let mut req: Requirement =
                    serde_yaml::from_slice(&fs::read(&path).unwrap()).unwrap();
                req.status = RequirementStatus::InProgress;
                fs::write(&path, serde_yaml::to_string(&req).unwrap()).unwrap();
                if observed {
                    crate::lane_recovery::reconcile_observed(&fx.main, SPEC, "ended", None)
                        .unwrap();
                } else {
                    crate::lane_recovery::reconcile_reference(&fx.main, SPEC, "merge").unwrap();
                }
                let req: Requirement = serde_yaml::from_slice(&fs::read(&path).unwrap()).unwrap();
                assert_eq!(req.status, expected, "{row} (observed={observed})");
                assert_eq!(blob(), before, "{row} (observed={observed})");
            }
        };

        if race == "none" {
            let lease = crate::leases::lease_path(&fx.main, "another");
            fs::create_dir_all(lease.parent().unwrap()).unwrap();
            let refuses = |row: &str, reason: &str| {
                let result = start(SPEC, Some("bug-2970-restart"));
                assert_eq!(blob(), before, "{row}");
                let Err(error) = result else {
                    panic!("accepted {row}");
                };
                assert!(error.to_string().contains(reason), "{row}: {error:#}");
            };
            let sessions = lease.parent().unwrap();
            let git = fx.root.join("git");
            crate::test_exec::write_executable(&git, &format!(
                "#!/bin/sh\nset -eu\ncase \" $* \" in *' fetch --no-write-fetch-head --no-tags origin refs/heads/aida-store:'*) if [ ! -L '{0}' ] && [ ! -e '{0}.parked' ]; then mv '{0}' '{0}.parked'; ln -s '{0}.missing' '{0}'; fi;; esac\nexec /usr/bin/git \"$@\"\n",
                sessions.display(),
            ));
            refuses("dangling sessions link", "Claim record check refused");
            fs::remove_file(sessions).unwrap();
            fs::rename(sessions.with_extension("parked"), sessions).unwrap();
            fs::create_dir(sessions.with_extension("missing")).unwrap();
            refuses("existing sessions link", "Claim record check refused");
            recover("R6 sessions link", RequirementStatus::InProgress);
            fs::remove_file(git).unwrap();
            fs::remove_file(sessions).unwrap();
            fs::rename(sessions.with_extension("parked"), sessions).unwrap();
            let write_lease = |id, scope| {
                fs::write(crate::leases::lease_path(&fx.main, id), format!(
                    "id = '{id}'\nscope = '{scope}'\nslug = 'bug'\nowner = 'test'\nworktree_path = {:?}\nbranch = 'other'\nstarted_at = '2026-10-16T00:00:00Z'\nhostname = 'h'\n",
                    fx.main.display().to_string()
                )).unwrap();
            };
            for scope in ["BUG-02970", "bug-node-1", "bug-919191", "BUG-1-42"] {
                write_lease("another", scope);
                refuses(scope, "local lease still present");
            }
            recover("R4 retired ID", RequirementStatus::InProgress);
            write_lease("another", "PR-1");
            write_lease("gitlab-review", "MR-7");
            let dir = record.parent().unwrap();
            let ended = fs::read_to_string(&record).unwrap();
            fs::write(
                &record,
                ended.replace("state = \"ended\"", "state = \"held\""),
            )
            .unwrap();
            refuses("held", "Claim record mismatch: state");
            recover("R3 held record", RequirementStatus::InProgress);
            fs::write(&record, "[").unwrap();
            refuses("unparseable", "invalid claim record");
            let set_mode = |path: &Path, mode| {
                fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap()
            };
            let copy = dir.join("copy");
            fs::write(&copy, &ended).unwrap();
            set_mode(&copy, 0o600);
            for row in ["fifo", "symlink", "hardlink", "mode", "size", "directory"] {
                fs::remove_file(&record).unwrap();
                match row {
                    "fifo" => {
                        // This test runs in an isolated child. Bound both FIFO reads.
                        unsafe { libc::alarm(30) };
                        rustix::fs::mkfifoat(rustix::fs::CWD, &record, rustix::fs::Mode::RUSR)
                            .unwrap();
                    }
                    "symlink" => symlink(&copy, &record).unwrap(),
                    "hardlink" => fs::hard_link(&copy, &record).unwrap(),
                    _ => {
                        fs::write(&record, &ended).unwrap();
                        set_mode(&record, if row == "mode" { 0o660 } else { 0o600 });
                    }
                }
                if row == "size" {
                    fs::write(&record, format!("{ended}{}", " ".repeat(65537))).unwrap();
                }
                if row == "directory" {
                    set_mode(dir, 0o770);
                }
                assert!(
                    claim_record::ended_here(&fx.main, &old_claim, |_| Ok(false), &mut None)
                        .is_err(),
                    "{row}"
                );
                refuses(row, "Claim record check refused");
                if row == "fifo" {
                    unsafe { libc::alarm(0) };
                }
            }
            set_mode(dir, 0o700);
            let other_object = "objects/BUG/000/BUG-NODE-2.yaml";
            let mut other = Requirement::new("other".into(), "fixture".into());
            other.spec_id = Some("BUG-NODE-2".into());
            fs::write(
                store.join(other_object),
                serde_yaml::to_string(&other).unwrap(),
            )
            .unwrap();
            git_ops::add(&store, &[other_object]).unwrap();
            git_ops::commit(&store, "seed unrelated spec").unwrap();
            fs::write(&record, &ended).unwrap();
            write_lease("folded", "BUG-NODE-2");
            let folded = crate::leases::lease_path(&fx.main, "folded");
            let lease_body = fs::read_to_string(&folded).unwrap();
            fs::write(&folded, format!("{lease_body}folded = ['{uuid}']\n")).unwrap();
            recover("R5 folded UUID", RequirementStatus::InProgress);
            fs::write(&folded, lease_body).unwrap();
            recover("R7 unrelated leases", RequirementStatus::Approved);
            for path in [
                &lease,
                &folded,
                &crate::leases::lease_path(&fx.main, "gitlab-review"),
            ] {
                fs::remove_file(path).unwrap();
            }
            assert_eq!(fs::read_dir(sessions).unwrap().count(), 0);
            let good = git_ok(&store, &["rev-parse", "HEAD"]);
            let path = store.join(OBJECT);
            let correct = fs::read_to_string(&path).unwrap();
            let wrong = uuid::Uuid::new_v4();
            fs::write(
                &path,
                correct.replace(&uuid.to_string(), &wrong.to_string()),
            )
            .unwrap();
            git_ops::add(&store, &[OBJECT]).unwrap();
            git_ops::commit(&store, "seed wrong committed identity").unwrap();
            fs::write(&path, &correct).unwrap();
            recover("R9 wrong identity", RequirementStatus::InProgress);
            git_ok(&store, &["reset", "--mixed", &good]);
            recover("R9 matching identity", RequirementStatus::Approved);
            let tip = git_ok(&store, &["rev-parse", TRACKING]);
            git_ok(&store, &["update-ref", "-d", TRACKING]);
            recover("R10 missing tracking ref", RequirementStatus::InProgress);
            git_ok(&store, &["update-ref", TRACKING, &tip]);
            fs::write(path, correct).unwrap();
            start(SPEC, Some("bug-2970-restart")).unwrap().disarm();
            let published: coordination::Claim =
                toml::from_str(&origin_blob(&origin, rel)).unwrap();
            assert_ne!(published.claim_id.as_deref().unwrap(), old_id);
            assert_eq!(
                published.claim_id,
                coordination::list_claims(&store)[0].claim_id
            );
            assert!(origin_blob(&origin, OBJECT).contains("pending write"));
            continue;
        }
        let peer = fx.root.join("peer");
        git_ok(
            &fx.root,
            &["clone", origin.to_str().unwrap(), peer.to_str().unwrap()],
        );
        fs::write(peer.join(rel), &next).unwrap();
        let git_peer = |args: &[&str]| {
            let out = crate::test_git::git_command()
                .current_dir(&peer)
                .args(args)
                .output()
                .unwrap();
            assert!(out.status.success(), "{args:?}: {out:?}");
        };
        git_peer(&[
            "-c",
            "user.name=Peer",
            "-c",
            "user.email=p@e.test",
            "commit",
            "-am",
            "successor",
        ]);
        let tip = if race == "before refresh" {
            "aida-store"
        } else {
            "successor"
        };
        git_peer(&["push", "origin", &format!("HEAD:refs/heads/{tip}")]);
        if race == "before refresh" {
            crate::test_git::submodule::git(&store, &["fetch", "origin"]);
            let fetched: coordination::Claim =
                toml::from_str(&git_ok(&store, &["show", &format!("{TRACKING}:{rel}")])).unwrap();
            assert_eq!(fetched.claim_id, successor.claim_id);
            assert_eq!(
                coordination::read_claim(&file).unwrap().claim_id,
                old_claim.claim_id
            );
            let body = fs::read(store.join(OBJECT)).unwrap();
            recover("R8 stale checkout", RequirementStatus::InProgress);
            fs::write(store.join(OBJECT), body).unwrap();
        }
        if race == "rejected push" {
            crate::test_exec::write_executable(&fx.root.join("git"), &format!(
                "#!/bin/sh\nset -eu\ncase \" $* \" in *' push --end-of-options origin '*) /usr/bin/git -C '{}' update-ref refs/heads/aida-store refs/heads/successor;; esac\nexec /usr/bin/git \"$@\"\n",
                origin.display(),
            ));
        }
        let receipt_before = fs::read(&record).unwrap();
        let Err(error) = start(SPEC, Some("bug-2970-restart")) else {
            panic!("accepted {race}")
        };
        assert!(
            error
                .to_string()
                .contains("Claim record mismatch: claim_id"),
            "{race}: {error:#}"
        );
        assert_eq!(fs::read(&record).unwrap(), receipt_before, "{race}");
        assert_eq!(
            git_ok(&origin, &["rev-parse", &format!("aida-store:{rel}")]),
            git_ok(&peer, &["rev-parse", &format!("HEAD:{rel}")]),
            "{race}",
        );
        if race == "before refresh" {
            recover("R2 successor claim", RequirementStatus::InProgress);
        }
    }
}

#[test]
fn exact_ended_record() {
    let fx = fixture();
    let (store, _) = distributed_store(&fx);
    let (_, claim) = coordination::acquire_claim_bound(
        &store,
        SPEC,
        &fx.main,
        "implementer",
        false,
        false,
        Some("lease"),
    )
    .unwrap();
    let saved = claim.unwrap();
    let path = claim_record::path(&fx.main, SPEC);
    let lease = crate::leases::lease_path(&fx.main, "another");
    fs::create_dir_all(lease.parent().unwrap()).unwrap();
    let mut copied = Vec::new();
    for row in [
        "exact",
        "lease_id",
        "claim_id",
        "unbound",
        "clone_path",
        "host",
        "reviewer",
        "held",
        "invalid",
        "missing",
        "local host",
        "local clone_path",
        "invalid lease",
    ] {
        let mut holder = saved.clone();
        match row {
            "local host" => holder.host.push_str("-other"),
            "local clone_path" => holder.clone_path.push_str("-copy"),
            _ => (),
        }
        claim_record::write_held(&fx.main, &holder);
        if row != "held" {
            claim_record::mark_ended(&fx.main, SPEC, "lease");
        }
        match row {
            "lease_id" => holder.lease_id = Some("another".into()),
            "claim_id" => holder.claim_id = Some("another".into()),
            "unbound" => holder.claim_id = None,
            "clone_path" => holder.clone_path.push_str("-copy"),
            "host" => holder.host.push_str("-other"),
            "reviewer" => holder.review_verb = true,
            "invalid" => fs::write(&path, "[").unwrap(),
            "missing" => fs::remove_file(&path).unwrap(),
            "invalid lease" => fs::write(&lease, "[").unwrap(),
            _ => (),
        }
        let mut mismatch = None;
        let result = claim_record::ended_here(&fx.main, &holder, |_| Ok(false), &mut mismatch);
        match row {
            "local host" | "local clone_path" => copied.push((result.unwrap(), mismatch)),
            "invalid" | "invalid lease" => assert!(result.is_err(), "{row}: {result:?}"),
            _ => assert_eq!(result.unwrap(), row == "exact", "{row}"),
        }
        if lease.exists() {
            fs::remove_file(&lease).unwrap();
        }
    }
    assert_eq!(
        copied,
        [
            (false, Some("local host")),
            (false, Some("local clone_path"))
        ]
    );
}

#[test]
fn unreadable_lease_table() {
    let fx = fixture();
    let dir = crate::leases::leases_dir(&fx.main);
    fs::create_dir_all(dir.parent().unwrap()).unwrap();
    symlink(&dir, &dir).unwrap();
    let directory = crate::leases::list_leases_strict_all(&fx.main);
    fs::remove_file(&dir).unwrap();
    fs::create_dir(&dir).unwrap();
    let lease = crate::leases::lease_path(&fx.main, "loop");
    symlink(&lease, &lease).unwrap();
    let entry = crate::leases::list_leases_strict_all(&fx.main);
    assert!(
        directory.is_err() && entry.is_err(),
        "{directory:?}; {entry:?}"
    );
}

#[test]
fn receipt_outside_contained_write_set() {
    use crate::session::{contained_session_write_roots_from, contained_write_set};
    let fx = fixture();
    distributed_store(&fx);
    let clone = fx.root.join("aida-seat-bug-2970");
    super::create(&fx.main, &clone, "seat", "origin/main").unwrap();
    super::tests::write_lease(&fx.main, &clone, "clone");
    let linked = fx.root.join("linked");
    git_ok(
        &fx.main,
        &["worktree", "add", "--detach", linked.to_str().unwrap()],
    );
    let receipt = fx.main.join(".aida/claim-receipts");
    for tree in [&clone, &linked] {
        let roots = contained_session_write_roots_from(tree);
        assert!(!roots.is_empty());
        let set = contained_write_set(Some(&fx.main), &roots).unwrap();
        assert_eq!(set.clone.is_some(), tree == &clone);
        for path in roots.iter().chain(&set.grant_paths) {
            assert!(
                !receipt.starts_with(path) && !path.starts_with(&receipt),
                "{}",
                path.display()
            );
        }
    }
}
