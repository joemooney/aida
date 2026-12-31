//! BUG-3150: `aida pull --store-only` fetches and checks before it takes the
//! store write lock, and checks again when HEAD moved meanwhile.
// trace:BUG-3150 | ai:claude

use crate::store_pull_coalesce::bug_2565_store_pull_coalesce_tests::{add_origin, project};
use aida_core::git_ops::{head_sha, STORE_PULL_SEAM};
use aida_core::models::{Relationship, RelationshipType, Requirement, RequirementStatus as Status};
use std::path::{Path, PathBuf};
use std::sync::{mpsc, Arc, Mutex};
use std::time::Duration;

/// Git through `crate::test_git`, so no automatic maintenance starts.
fn git(repo: &Path, args: &[&str]) -> String {
    let mut git = crate::test_git::git_command();
    let out = git.arg("-C").arg(repo).args(args).output().unwrap();
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "git {args:?}: {err}");
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

fn row(spec: &str) -> Requirement {
    let mut row = Requirement::new(format!("title of {spec}"), "body".into());
    row.spec_id = Some(spec.into());
    row
}

/// Write `row` as an existing object: issuing a new ID needs a node binding.
fn write(repo: &Path, row: &Requirement) {
    let spec = row.spec_id.as_deref().unwrap();
    let path = repo.join(aida_core::object_store::relative_object_path(spec).unwrap());
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, serde_yaml::to_string(row).unwrap()).unwrap();
}

fn read(repo: &Path, spec: &str) -> Requirement {
    aida_core::object_store::read_object(&repo.join("objects"), spec).unwrap()
}

fn retitle(repo: &Path, spec: &str, title: &str) {
    write(
        repo,
        &Requirement {
            title: title.into(),
            ..read(repo, spec)
        },
    );
}

fn commit(repo: &Path, msg: &str) {
    git(repo, &["add", "-A"]);
    git(repo, &["commit", "-qm", msg]);
}

fn publish(repo: &Path, msg: &str) {
    commit(repo, msg);
    git(repo, &["push", "-q", "origin", "HEAD"]);
}

type Fixture = (tempfile::TempDir, PathBuf, PathBuf);

/// The BUG-2565 project with `seed` in its store, a bare origin and a
/// second clone of that origin.
fn fixture(seed: &[Requirement]) -> Fixture {
    let (tmp, _, store) = project();
    seed.iter().for_each(|row| write(&store, row));
    commit(&store, "seed");
    let origin = add_origin(tmp.path(), &store);
    git(&store, &["push", "-q", "-u", "origin", "aida-store"]);
    let other = tmp.path().join("other");
    git(
        tmp.path(),
        &[
            "clone",
            "-q",
            origin.to_str().unwrap(),
            other.to_str().unwrap(),
        ],
    );
    git(&other, &["config", "user.email", "other@example.com"]);
    git(&other, &["config", "user.name", "Other"]);
    (tmp, store, other)
}

/// Seeded with BUG-1 and BUG-2; origin retitled BUG-1 "news".
fn with_news() -> Fixture {
    let f = fixture(&[row("BUG-1"), row("BUG-2")]);
    retitle(&f.2, "BUG-1", "news");
    publish(&f.2, "news");
    f
}

fn pull(store: &Path) -> anyhow::Result<bool> {
    crate::store_push_pull::handle_pull_command(store, false, true, true, true, false)
}

/// `aida pull --store-only` on its own thread with `seam`; 15 s at most.
fn pull_within(store: &Path, seam: impl FnMut(&str) + Send + 'static) -> anyhow::Result<bool> {
    let (store, (tx, rx)) = (store.to_path_buf(), mpsc::channel());
    std::thread::spawn(move || {
        STORE_PULL_SEAM.with(|s| *s.borrow_mut() = Some(Box::new(seam)));
        let _ = tx.send(pull(&store));
    });
    rx.recv_timeout(Duration::from_secs(15))
        .expect("the pull ended within 15 s")
}

type Seen = Arc<Mutex<Vec<String>>>;

/// A seam recording the HEAD each preparation read, then running `each`
/// with the preparation's number.
fn recording(
    store: &Path,
    mut each: impl FnMut(usize) + Send + 'static,
) -> (Seen, impl FnMut(&str) + Send + 'static) {
    let (seen, store) = (Seen::default(), store.to_path_buf());
    let log = seen.clone();
    let seam = move |point: &str| {
        if point == "head" {
            let mut log = log.lock().unwrap();
            log.push(head_sha(&store).unwrap());
            let n = log.len() - 1;
            drop(log);
            each(n);
        }
    };
    (seen, seam)
}

#[test]
fn bug_3150_a_a_writer_does_not_wait_for_the_preparation_and_is_checked() {
    let (_tmp, store, _) = with_news();
    let (writer, written) = (store.clone(), Seen::default());
    let mark = written.clone();
    let (seen, seam) = recording(&store, move |n| {
        if n > 0 {
            return;
        }
        let (writer, (tx, rx)) = (writer.clone(), mpsc::channel());
        std::thread::spawn(move || {
            let _ = tx.send(aida_core::db::with_store_write_lock(&writer, || {
                retitle(&writer, "BUG-2", "written meanwhile");
                commit(&writer, "another writer");
                head_sha(&writer)
            }));
        });
        let done = rx
            .recv_timeout(Duration::from_secs(5))
            .expect("the writer waited");
        mark.lock().unwrap().push(done.unwrap());
    });
    pull_within(&store, seam).unwrap();
    assert_eq!(read(&store, "BUG-1").title, "news");
    assert_eq!(read(&store, "BUG-2").title, "written meanwhile");
    let seen = seen.lock().unwrap().clone();
    assert_eq!(seen.len(), 2, "HEAD moved, so the pull prepares twice");
    assert_eq!(
        seen[1],
        written.lock().unwrap()[0],
        "the check saw the writer"
    );
}

/// A hypothesis SPIKE-1 linked to the experiment TASK-2, both open.
fn hypothesis_rows() -> (Requirement, Requirement) {
    let (mut hypothesis, result) = (row("SPIKE-1"), row("TASK-2"));
    hypothesis.req_type = aida_core::models::RequirementType::Spike;
    hypothesis.tags.insert("hypothesis".into());
    hypothesis.relationships.push(Relationship {
        rel_type: RelationshipType::References,
        target_id: result.id,
        created_at: None,
        created_by: None,
    });
    (hypothesis, result)
}

#[test]
fn bug_3150_b_a_lock_an_earlier_pull_left_out_is_written_without_news() {
    let (hypothesis, mut result) = hypothesis_rows();
    let (_tmp, store, _) = fixture(&[hypothesis, result.clone()]);
    // What a pull that ended after git's fast-forward and before the lock
    // commit leaves: the result completed, no lock, origin level with HEAD.
    result.status = Status::Completed;
    write(&store, &result);
    publish(&store, "fast-forwarded");
    pull_within(&store, |_| {}).unwrap();
    let subject = git(&store, &["log", "-1", "--format=%s"]);
    assert_eq!(subject, "aida: lock hypothesis evidence after store sync");
    assert!(read(&store, "SPIKE-1").hypothesis_lock.is_some());
}

#[test]
fn bug_3150_c_head_moving_at_every_preparation_ends_under_the_lock() {
    let (_tmp, store, other) = with_news();
    let writer = store.clone();
    let (seen, seam) = recording(&store, move |n| {
        retitle(&writer, "BUG-2", &format!("move {n}"));
        commit(&writer, &format!("move {n}"));
    });
    pull_within(&store, seam).unwrap();
    assert_eq!(
        seen.lock().unwrap().len(),
        2,
        "two preparations, then the lock"
    );
    assert_eq!(read(&store, "BUG-1").title, "news");
    assert_eq!(read(&store, "BUG-2").title, "move 1");
    let news = git(&other, &["rev-parse", "HEAD"]);
    assert_eq!(git(&store, &["rev-parse", "HEAD~2"]), news);
}

#[test]
fn bug_3150_d_a_new_branch_name_on_the_same_commit_counts_as_moved() {
    let (_tmp, store, other) = fixture(&[row("BUG-1")]);
    git(&store, &["push", "-q", "origin", "aida-store:twin"]);
    retitle(&other, "BUG-1", "news");
    publish(&other, "news");
    let (writer, start) = (store.clone(), head_sha(&store).unwrap());
    let (seen, seam) = recording(&store, move |n| {
        if n == 0 {
            git(&writer, &["checkout", "-q", "-b", "twin"]);
        }
    });
    pull_within(&store, seam).unwrap();
    assert_eq!(seen.lock().unwrap().len(), 2);
    // The pull went on with the branch HEAD names now; its origin has no news.
    assert_eq!(git(&store, &["symbolic-ref", "HEAD"]), "refs/heads/twin");
    assert_eq!(head_sha(&store).unwrap(), start);
}

#[test]
fn bug_3150_e_two_pulls_and_a_push_at_once_all_end() {
    // No news, so the push of the local commit is not refused for it.
    let (_tmp, store, _) = fixture(&[row("BUG-1"), row("BUG-2")]);
    retitle(&store, "BUG-2", "local");
    commit(&store, "local");
    let (tx, rx) = mpsc::channel();
    for job in 0..3 {
        let (store, tx) = (store.clone(), tx.clone());
        std::thread::spawn(move || {
            let done = match job {
                2 => crate::store_push_pull::handle_push_command(
                    &store, false, true, None, true, true,
                ),
                _ => pull(&store).map(|_| ()),
            };
            let _ = tx.send((job, done.map_err(|e| format!("{e:#}"))));
        });
    }
    for _ in 0..3 {
        let (job, done) = rx.recv_timeout(Duration::from_secs(15)).expect("ended");
        assert!(done.is_ok(), "job {job}: {done:?}");
    }
    assert_eq!(git(&store, &["for-each-ref", "refs/aida/store-pull/"]), "");
    assert_eq!(read(&store, "BUG-2").title, "local");
}

/// The fixture of one refusal row and the text `aida pull --store-only`
/// ends with on main (b232ba2551c); `{store}` stands for the store path.
fn refused(name: &str) -> (Fixture, String) {
    let (hypothesis, mut result) = hypothesis_rows();
    let f = fixture(&[row("BUG-1"), hypothesis.clone(), result.clone()]);
    let (store, other) = (&f.1, &f.2);
    let at = |repo: &Path| head_sha(repo).unwrap()[..12].to_string();
    let sync = "allocation claims check refused this store sync";
    let repair = "Nothing was merged, rebased, reset or pushed. Keep every UUID; repair by claiming a fresh disjoint block on the authoritative clone, recording a reviewed ID mapping, and retrying the sync.)";
    let text = match name {
        "evidence" => {
            result.status = Status::Completed;
            write(other, &result);
            let lock = aida_core::models::HypothesisLock {
                locked_at: chrono::DateTime::from_timestamp(1_700_000_000, 0).unwrap(),
                description_sha256: format!("{:x}", <sha2::Sha256 as sha2::Digest>::digest("body")),
            };
            write(
                other,
                &Requirement {
                    hypothesis_lock: Some(lock),
                    ..hypothesis.clone()
                },
            );
            publish(other, "result");
            write(
                store,
                &Requirement {
                    description: "rewritten".into(),
                    ..hypothesis
                },
            );
            commit(store, "offline edit");
            "store leg pull_rebase failed: SPIKE-1 has a locked hypothesis description that one store changed; restore the frozen description there and append amendments with aida comment add SPIKE-1 instead)".into()
        }
        "claims" => {
            let (theirs, ours) = (row("BUG-50"), row("BUG-50"));
            write(other, &theirs);
            publish(other, "other issues BUG-50");
            write(store, &ours);
            commit(store, "store issues BUG-50");
            // Main lists the two claims in the order of their commits.
            let mut claims = [
                (head_sha(other).unwrap(), theirs.id),
                (head_sha(store).unwrap(), ours.id),
            ];
            claims.sort();
            let [(at_a, a), (at_b, b)] = claims;
            let (at_a, at_b) = (&at_a[..12], &at_b[..12]);
            format!("store leg pull_rebase failed: {sync}: 1 conflict(s), status complete\n  different objects claim one display ID: {a} (objects#1 @ {at_a}), {b} (objects#1 @ {at_b})\n{repair}")
        }
        "unreadable" => {
            std::fs::create_dir_all(other.join("registry")).unwrap();
            let nodes = "[[nodes]]\nid = 1\nhostname = [\n";
            std::fs::write(other.join("registry/nodes.toml"), nodes).unwrap();
            publish(other, "other breaks the node registry");
            format!("store leg pull_rebase failed: {sync}: 0 conflict(s), status incomplete\n  incomplete: a record could not be read strictly in registry/nodes.toml#0 @ {}\n{repair}", at(other))
        }
        _ => {
            retitle(other, "BUG-1", "theirs");
            publish(other, "theirs");
            retitle(store, "BUG-1", "ours");
            commit(store, "ours");
            git(store, &["fetch", "-q", "origin"]);
            let mut rebase = crate::test_git::git_command();
            rebase
                .arg("-C")
                .arg(store)
                .args(["rebase", "origin/aida-store"]);
            assert!(!rebase.output().unwrap().status.success());
            "store leg could not start: refusing AIDA store write: store worktree detached / rebase in progress. Run `git -C {store} rebase --continue` to finish recovery or `git -C {store} rebase --abort`, then retry the AIDA command)".into()
        }
    };
    (f, text)
}

#[test]
fn bug_3150_f_refusals_read_as_on_main_and_change_nothing() {
    for name in ["evidence", "claims", "unreadable", "rebase"] {
        let ((_tmp, store, _), text) = refused(name);
        let state = || {
            (
                head_sha(&store).unwrap(),
                git(&store, &["status", "--porcelain"]),
            )
        };
        let before = state();
        let error = pull(&store).unwrap_err();
        assert_eq!(crate::exit_code_for_error(&error), 1, "{name}");
        let error = format!("{error:#}");
        let store_text = store.to_str().unwrap();
        let text = format!(
            "aida pull: store leg failed ({}",
            text.replace("{store}", store_text)
        );
        assert_eq!(error, text, "{name}");
        assert_eq!(state(), before, "{name}: the store changed");
    }
}

#[test]
fn bug_3150_g_a_change_that_appears_before_the_lock_is_committed() {
    let (_tmp, store, _) = with_news();
    let writer = store.clone();
    let (seen, seam) = recording(&store, move |n| {
        if n == 0 {
            retitle(&writer, "BUG-2", "uncommitted meanwhile");
        }
    });
    pull_within(&store, seam).unwrap();
    assert_eq!(seen.lock().unwrap().len(), 2);
    assert_eq!(read(&store, "BUG-1").title, "news");
    assert_eq!(read(&store, "BUG-2").title, "uncommitted meanwhile");
    assert_eq!(
        git(&store, &["status", "--porcelain", "--untracked-files=no"]),
        ""
    );
    let log = git(&store, &["log", "--format=%s"]);
    assert_eq!(
        log.matches("chore: sync pending changes").count(),
        1,
        "{log}"
    );
}

#[test]
fn bug_3150_h_pending_changes_and_mail_are_committed_once_under_the_lock() {
    // Publishing mail takes the lock by itself; with mail copying off only
    // the leg's own first lock keeps its commit out of another's hold.
    for mail in [true, false] {
        let (_tmp, store, _) = with_news();
        retitle(&store, "BUG-2", "pending");
        let project = store.parent().unwrap();
        if mail {
            let mail = super::mailbox_digest_autotrigger_tests::msg("bug-3150");
            crate::mailbox_store::write_message(project, &mail).unwrap();
        } else {
            std::fs::create_dir_all(project.join(".aida")).unwrap();
            let off = "[mailbox]\nautosync = false\n";
            std::fs::write(project.join(".aida/config.toml"), off).unwrap();
        }
        // Another program holds the store write lock as the pull starts;
        // while it holds it, nothing is committed.
        let (holder, (held, hold)) = (store.clone(), mpsc::channel());
        let holder = std::thread::spawn(move || {
            aida_core::db::with_store_write_lock(&holder, || {
                held.send(head_sha(&holder)?).unwrap();
                std::thread::sleep(Duration::from_millis(1500));
                head_sha(&holder)
            })
        });
        let start = hold.recv().unwrap();
        pull_within(&store, |_| {}).unwrap();
        let held = holder.join().unwrap().unwrap();
        assert_eq!(held, start, "committed under another's lock, mail {mail}");
        let log = git(&store, &["log", "--format=%s"]);
        let pending = log.matches("chore: sync pending changes").count();
        assert_eq!(pending, 1, "{log}");
        if mail {
            let mailbox = git(&store, &["log", "--format=%s", "--", "mailbox"]);
            assert_eq!(mailbox, "chore: sync pending changes", "published once");
        }
        assert_eq!(read(&store, "BUG-2").title, "pending");
        assert_eq!(read(&store, "BUG-1").title, "news");
    }
}
