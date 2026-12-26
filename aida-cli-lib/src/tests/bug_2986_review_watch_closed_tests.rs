//! The watcher archives its own notices of a closed change.
// trace:BUG-2986 | ai:claude
use super::*;
use std::cell::Cell;

fn mail(root: &Path, id: &str) -> PathBuf {
    let path = root.join(".aida/mailbox").join(format!("{id}.json"));
    let message = serde_json::json!({
        "id": id, "thread_id": id, "from": "review-watch", "timestamp": 10,
        "to": {"kind": "agent", "agent": "advisor"}, "subject": "PR-7", "body": id,
    });
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(&path, message.to_string()).unwrap();
    path
}
fn archived(path: &Path) -> bool {
    let bytes = std::fs::read(path).unwrap();
    let message: aida_core::mailbox::Message = serde_json::from_slice(&bytes).unwrap();
    message.archived
}
fn remember(store: &Store, key: &str, ids: &[&str]) {
    let save = |state: &mut State| {
        let entry = state.entries.entry(key.into()).or_default();
        entry.sent_ids.extend(ids.iter().map(|id| id.to_string()));
        Ok(())
    };
    store.transaction(key, save).unwrap();
}
fn keys(store: &Store) -> Vec<String> {
    load(&store.dir).unwrap().into_keys().collect()
}
fn fixture() -> (tempfile::TempDir, Store) {
    let temp = tempfile::tempdir().unwrap();
    let store = Store::open(temp.path(), "github:github.com/owner/repo").unwrap();
    (temp, store)
}

/// Two whole watcher passes with a fake `gh`: the first drops the entry and
/// notes its IDs, the second, an hour later, reads the change and archives.
#[test]
fn bug_2986_a_pass_archives_the_notices_of_a_merged_change() {
    if crate::test_env::run_path_isolated_test() {
        return;
    }
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    crate::test_exec::write_executable(
        &root.join("gh"),
        r#"#!/bin/sh
case "$*" in
    'api rate_limit'*) echo '{"resources":{"core":{"limit":5000,"remaining":5000}}}' ;;
    'pr list '*) echo '[]' ;;
    'pr view 7 '*) echo '{"number":7,"state":"MERGED"}' ;;
    *) exit 1 ;;
esac
"#,
    );
    let path = format!("{}:/usr/bin:/bin", root.display());
    let _env = crate::test_env::AmbientGuard::hermetic_with_seat_and(
        root,
        "advisor",
        &["reviewer"],
        &[("PATH", Some(&path)), ("AIDA_TEST_GH_BINARY", None)],
    );
    for args in [
        &["init", "-q"][..],
        &["remote", "add", "origin", "https://github.com/org/repo.git"],
    ] {
        let mut git = crate::test_git::git_command();
        assert!(git.current_dir(root).args(args).status().unwrap().success());
    }
    let repo = forge::Repository::load(root).unwrap();
    let store = Store::open(root, &repo.identity).unwrap();
    let (own, other) = (mail(root, "own"), mail(root, "other"));
    remember(&store, "PR-7", &["own"]);
    let args = ReviewWatchArgs {
        once: true,
        interval: 10,
        max_concurrent: Some(1),
        vendor: None,
        control: None,
        release: None,
        launch_reservation: None,
    };
    run_with_program(&args, root, None).unwrap();
    assert!(!archived(&own), "archived before the hour");
    let mut notes = load(&store.dir).unwrap();
    notes.get_mut("PR-7").unwrap().next = Utc::now();
    let bytes = serde_json::to_vec(&notes).unwrap();
    store.dir.write(CLOSED, &bytes).unwrap();
    run_with_program(&args, root, None).unwrap();
    assert_eq!((archived(&own), archived(&other)), (true, false));
    assert!(keys(&store).is_empty());
}

/// Only a clear "closed" archives; an open change waits again; a failing
/// read is given up after a day. admission.lock is free during the read.
#[test]
fn bug_2986_only_a_closed_change_is_archived() {
    let (temp, store) = fixture();
    let own = mail(temp.path(), "own");
    remember(&store, "PR-7", &["own", "gone"]);
    store.prune(&["PR-7".to_string()].into()).unwrap();
    assert!(keys(&store).is_empty(), "an open change is not noted");
    store.prune(&BTreeSet::new()).unwrap();
    assert_eq!(keys(&store), ["PR-7"]);
    let start = Utc::now();
    let asked = Cell::new(0);
    let pass = |minutes: i64, answer: fn() -> Result<bool>| {
        let now = start + Duration::minutes(minutes);
        let is_closed = |id| {
            asked.set(asked.get() + 1);
            assert_eq!(id, 7);
            drop(store.dir.admission_lock("the lock is free").unwrap());
            answer()
        };
        archive_due(&store, now, is_closed).unwrap();
        (asked.get(), archived(&own), keys(&store).len())
    };
    let failed: fn() -> Result<bool> = || anyhow::bail!("forge is away");
    assert_eq!(pass(50, || Ok(true)), (0, false, 1), "before the hour");
    assert_eq!(pass(61, || Ok(false)), (1, false, 1), "open");
    assert_eq!(
        pass(100, || Ok(true)),
        (1, false, 1),
        "the hour starts again"
    );
    assert_eq!(pass(122, failed), (2, false, 1), "unreadable");
    assert_eq!(pass(125, || Ok(true)), (2, false, 1), "ten minutes later");
    assert_eq!(pass(133, || Ok(true)), (3, true, 0), "closed");
    remember(&store, "PR-7", &["own"]);
    store.prune(&BTreeSet::new()).unwrap();
    assert_eq!(pass(25 * 60, failed), (4, true, 0), "given up after a day");
}

type Hook = Box<dyn FnMut(&str) -> Result<()>>;
thread_local!(static HOOK: std::cell::RefCell<Option<Hook>> = const { std::cell::RefCell::new(None) });
pub(super) fn step(at: &str) -> Result<()> {
    HOOK.with_borrow_mut(|hook| hook.as_mut().map_or(Ok(()), |hook| hook(at)))
}

/// A marker written before the taking or before the publishing stays as it is;
/// after a failure the notice is back; admission.lock is free meanwhile.
#[test]
fn bug_2986_archiving_never_replaces_a_marker() {
    let (temp, store) = fixture();
    let file = mail(temp.path(), "own");
    let live = std::fs::read(&file).unwrap();
    let mut marker: Message = serde_json::from_slice(&live).unwrap();
    (marker.deleted, marker.body) = (true, String::new());
    let marker = serde_json::to_vec(&marker).unwrap();
    for (at, fails) in [
        ("take", false),
        ("take", true),
        ("publish", false),
        ("publish", true),
    ] {
        std::fs::write(&file, &live).unwrap();
        let want = if fails { &live } else { &marker };
        let (path, marker, root) = (file.clone(), marker.clone(), temp.path().to_path_buf());
        HOOK.set(Some(Box::new(move |now| {
            if now == at {
                let store = Store::open(&root, "github:github.com/owner/repo")?;
                drop(store.dir.admission_lock("free meanwhile")?);
                anyhow::ensure!(!fails, "disk full");
                std::fs::write(&path, &marker)?;
            }
            Ok(())
        })));
        assert_eq!(archive(&store.runtime, "own").is_err(), fails, "{at}");
        assert_eq!(&std::fs::read(&file).unwrap(), want, "{at} {fails}");
        assert!(!file.with_file_name(".own.archiving").exists());
    }
    HOOK.set(None);
    // A pass that ended after the taking, then one that ended after publishing.
    let aside = file.with_file_name(".own.archiving");
    std::fs::rename(&file, &aside).unwrap();
    archive(&store.runtime, "own").unwrap();
    assert!(archived(&file));
    std::fs::write(&aside, &live).unwrap();
    archive(&store.runtime, "own").unwrap();
    assert_eq!((archived(&file), aside.exists()), (true, false));
}

#[test]
fn bug_2986_the_forge_must_answer_clearly() {
    let read = |state: &str, gitlab: bool, id: u64| {
        let field = if gitlab { "iid" } else { "number" };
        forge::closed_state(&serde_json::json!({field: 7, "state": state}), gitlab, id).ok()
    };
    for state in ["CLOSED", "MERGED"] {
        assert_eq!(read(state, false, 7), Some(true));
    }
    for state in ["closed", "merged"] {
        assert_eq!(read(state, true, 7), Some(true));
        assert_eq!(read(state, false, 7), None, "GitHub never says {state}");
    }
    assert_eq!(read("MERGED", true, 7), None);
    assert_eq!(
        (read("OPEN", false, 7), read("opened", true, 7)),
        (Some(false), Some(false))
    );
    assert_eq!((read("", false, 7), read("MERGED", false, 8)), (None, None));
}
