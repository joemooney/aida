use super::pickup_launch_rollback_tests::{distributed_store, start};
use super::tests::{fixture, git_ok};
use crate::{claim_record, coordination, lane_recovery::shared_claim_holds};
use aida_core::{git_ops, Comment, Requirement, RequirementStatus, Storage};
use std::{fs, path::Path};

const SPEC: &str = "BUG-2970";
const OBJECT: &str = "objects/BUG/000/BUG-NODE-1.yaml";

fn origin_blob(origin: &Path, rel: &str) -> String {
    git_ok(origin, &["show", &format!("aida-store:{rel}")])
}

#[test]
fn restart_and_recovery() {
    if crate::test_env::run_path_isolated_test() {
        return;
    }
    let _scan = aida_core::mailbox_lifecycle::activation::test_writer_scan(true);
    for race in ["none", "before refresh", "rejected push"] {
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
        req.status = RequirementStatus::Approved;
        fs::create_dir_all(store.join(OBJECT).parent().unwrap()).unwrap();
        fs::write(store.join(OBJECT), serde_yaml::to_string(&req).unwrap()).unwrap();
        git_ops::add(&store, &[OBJECT]).unwrap();
        git_ops::commit(&store, "seed spec").unwrap();
        assert!(git_ops::push(&store, "origin", "aida-store").unwrap());
        let mut receipt = start(SPEC, None).unwrap();
        let id = receipt.lease_id.clone().unwrap();
        receipt.disarm();

        let file = coordination::claim_path(&store, SPEC);
        let rel = file.strip_prefix(&store).unwrap().to_str().unwrap();
        let old = origin_blob(&origin, rel);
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
        assert_eq!(origin_blob(&origin, rel), old);
        let storage = Storage::new(&store);
        let snapshot = storage.load().unwrap();
        assert_eq!(
            snapshot.get_requirement_by_spec_id(SPEC).unwrap().status,
            RequirementStatus::Approved
        );
        assert!(!shared_claim_holds(&fx.main, &storage, &snapshot, SPEC).unwrap());
        let mut successor: coordination::Claim = toml::from_str(&old).unwrap();
        let old_id = successor.claim_id.clone().unwrap();
        successor.claim_id = Some("successor".into());
        let next = toml::to_string(&successor).unwrap();
        fs::write(&file, &next).unwrap();
        assert!(shared_claim_holds(&fx.main, &storage, &snapshot, SPEC).unwrap());
        fs::write(&file, format!("{old}\n")).unwrap();

        if race == "none" {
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
        if race == "rejected push" {
            crate::test_exec::write_executable(&fx.root.join("git"), &format!(
                "#!/bin/sh\nset -eu\ncase \" $* \" in *' push --end-of-options origin '*) /usr/bin/git -C '{}' update-ref refs/heads/aida-store refs/heads/successor;; esac\nexec /usr/bin/git \"$@\"\n",
                origin.display(),
            ));
        }
        let Err(error) = start(SPEC, Some("bug-2970-restart")) else {
            panic!("accepted {race}")
        };
        assert!(
            error
                .to_string()
                .contains("Claim record mismatch: claim_id"),
            "{race}: {error:#}"
        );
        assert_eq!(
            git_ok(&origin, &["rev-parse", &format!("aida-store:{rel}")]),
            git_ok(&peer, &["rev-parse", &format!("HEAD:{rel}")]),
            "{race}",
        );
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
        "alias lease",
        "invalid lease",
    ] {
        let mut holder = saved.clone();
        claim_record::write_held(&fx.main, &saved);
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
            "alias lease" => fs::write(&lease, format!(
                "id = 'another'\nscope = 'BUG-node-1'\nslug = 'bug'\nowner = 'test'\nworktree_path = {:?}\nbranch = 'feat'\nstarted_at = '2026-10-16T00:00:00Z'\nhostname = 'h'\n",
                fx.main.display().to_string()
            )).unwrap(),
            "invalid lease" => fs::write(&lease, "[").unwrap(),
            _ => (),
        }
        let result = claim_record::ended_here(
            &fx.main,
            &holder,
            |scope| Ok(scope == "BUG-node-1"),
            &mut None,
        );
        match row {
            "invalid" | "invalid lease" => assert!(result.is_err(), "{row}: {result:?}"),
            _ => assert_eq!(result.unwrap(), row == "exact", "{row}"),
        }
        if lease.exists() {
            fs::remove_file(&lease).unwrap();
        }
    }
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
