//! Fixtures for mailbox tombs, creator staging and stale nonce-era markers.
//! trace:TASK-b6b1278890774ef993d2ebc327862470-052 | ai:claude

use super::leftovers::{
    reap_stale_staging, scan_at, scan_scoped_at, HeldLeftover, Leftovers, Owner, OwnerLiveness,
    Scope, STALE_AFTER,
};
use super::tests::{repo, source};
use super::*;
use std::time::SystemTime;

fn later() -> SystemTime {
    SystemTime::now() + STALE_AFTER + Duration::from_secs(60)
}

/// A directory holding a creation nonce and an empty subdirectory, plus
/// `extra` files.
fn tomb_like(path: &Path, extra: &[&str]) {
    std::fs::create_dir_all(path.join("inbox")).unwrap();
    std::fs::write(path.join(SOURCE_ID_FILE), "0".repeat(32)).unwrap();
    for name in extra {
        std::fs::write(path.join(name), "{}").unwrap();
    }
}

#[test]
fn stale_creator_staging_is_reaped_and_young_staging_is_kept() {
    let dir = tempfile::tempdir().unwrap();
    let aida = dir.path().join(".aida");
    let staging = aida.join(".mailbox.creating.0123");
    std::fs::create_dir_all(&staging).unwrap();
    std::fs::write(staging.join(SOURCE_ID_FILE), "0".repeat(32)).unwrap();
    reap_stale_staging(&aida, "mailbox", SystemTime::now());
    assert!(staging.is_dir(), "a creator may still be placing it");
    reap_stale_staging(&aida, "mailbox", later());
    assert!(!staging.exists());
}

#[test]
fn staging_holding_anything_but_its_nonce_is_kept() {
    let dir = tempfile::tempdir().unwrap();
    let aida = dir.path().join(".aida");
    let staging = aida.join(".mailbox.creating.0123");
    tomb_like(&staging, &["m.json"]);
    reap_stale_staging(&aida, "mailbox", later());
    assert!(staging.join("m.json").is_file());
}

#[test]
fn empty_tombs_are_reaped_and_tombs_holding_mail_only_reported() {
    let dir = repo();
    let root = dir.path();
    let aida = root.join(".aida");
    let empty = aida.join(".mailbox-tomb-aaaa");
    let full = aida.join(".mailbox-tomb-bbbb");
    tomb_like(&empty, &[]);
    tomb_like(&full, &["late.json"]);

    let report = scan_at(root, false, later());
    assert_eq!(
        report,
        Leftovers {
            stranded_tombs: vec![full.clone()],
            reapable: vec![empty.clone()],
            corrupt: Vec::new(),
            held: Vec::new(),
        }
    );
    assert!(empty.is_dir(), "a report removes nothing");

    let young = scan_at(root, true, SystemTime::now());
    assert!(young.reapable.is_empty() && empty.is_dir(), "{young:?}");

    let reaped = scan_at(root, true, later());
    assert_eq!(reaped.reapable, [empty.clone()]);
    assert!(!empty.exists());
    assert!(full.join("late.json").is_file(), "mail is never reaped");
    assert_eq!(reaped.stranded_tombs, [full]);
}

#[test]
fn a_marker_whose_admin_entry_was_pruned_is_reaped() {
    let dir = repo();
    let anchor = source(dir.path()).anchor;
    let era = anchor.join(NONCE_ERA_DIR);
    ensure_dir(&era, true).unwrap();
    let pruned = era.join("pruned");
    let record = EraMarker {
        admin: "gone".into(),
        admin_dir: dir.path().join(".git").join("worktrees").join("gone"),
        dev: 1,
        ino: 2,
    };
    std::fs::write(&pruned, serde_json::to_vec(&record).unwrap()).unwrap();
    // A pre-record marker cannot be judged without its checkout: kept.
    let bare = era.join("bare");
    std::fs::write(&bare, "gone").unwrap();
    for path in [&pruned, &bare] {
        std::fs::set_permissions(path, std::os::unix::fs::PermissionsExt::from_mode(0o600))
            .unwrap();
    }

    assert_eq!(
        scan_at(dir.path(), false, later()).reapable,
        [pruned.clone()]
    );
    assert!(pruned.is_file());
    scan_at(dir.path(), true, SystemTime::now());
    assert!(!pruned.exists());
    assert!(bare.is_file());
}

/// The retention dry run carries the leftovers scan.
// trace:TASK-b6b1278890774ef993d2ebc327862470-059 | ai:claude
#[test]
fn the_retention_dry_run_reports_stranded_tombs() {
    let dir = repo();
    let full = dir.path().join(".aida").join(".mailbox-tomb-cccc");
    tomb_like(&full, &["late.json"]);
    let scope = Scope {
        min_age: None,
        owner: &|_: &Owner| OwnerLiveness::Live,
    };
    let report = super::activation::dry_run_report(dir.path(), &scope);
    assert_eq!(report.leftovers.stranded_tombs, [full]);
}

/// The retention dry run judges leftovers with the caller's owner scope, as
/// `aida agent gc` does: a live owner's stale tomb is held, not reapable.
// trace:TASK-3918 | ai:claude
#[test]
fn task3918_retention_dry_run_holds_a_live_owners_leftovers() {
    let dir = repo();
    let empty = dir.path().join(".aida").join(".mailbox-tomb-dddd");
    tomb_like(&empty, &[]);
    let judged = |liveness: OwnerLiveness| {
        let owner = move |_: &Owner| liveness;
        let scope = Scope {
            min_age: None,
            owner: &owner,
        };
        super::activation::dry_run_report_at(dir.path(), &scope, later()).leftovers
    };
    let live = judged(OwnerLiveness::Live);
    assert!(live.reapable.is_empty(), "{live:?}");
    assert_eq!(
        live.held,
        [HeldLeftover {
            path: empty.clone(),
            owner: OwnerLiveness::Live,
        }]
    );
    let dead = judged(OwnerLiveness::Dead);
    assert_eq!(dead.reapable, [empty.clone()]);
    assert!(
        dead.held.is_empty() && empty.is_dir(),
        "a report removes nothing"
    );
}

/// A drop aside an earlier build left is touched only once old: a stale one
/// is removed, a fresh one is linked back when its marker is gone, and is
/// removed beside a marker that stands.
// trace:TASK-b6b1278890774ef993d2ebc327862470-067 | ai:claude
#[test]
fn old_drop_asides_are_settled_and_young_ones_left() {
    let dir = repo();
    let anchor = source(dir.path()).anchor;
    let era = anchor.join(NONCE_ERA_DIR);
    ensure_dir(&era, true).unwrap();
    let git = std::fs::canonicalize(dir.path().join(".git")).unwrap();
    let meta = std::fs::metadata(&git).unwrap();
    let fresh = serde_json::to_vec(&EraMarker {
        admin: String::new(),
        admin_dir: git.clone(),
        dev: meta.dev(),
        ino: meta.ino(),
    })
    .unwrap();
    let stale = serde_json::to_vec(&EraMarker {
        admin: "gone".into(),
        admin_dir: git.join("worktrees").join("gone"),
        dev: 1,
        ino: 2,
    })
    .unwrap();
    let put = |name: &str, bytes: &[u8]| {
        let path = era.join(name);
        std::fs::write(&path, bytes).unwrap();
        std::fs::set_permissions(&path, std::os::unix::fs::PermissionsExt::from_mode(0o600))
            .unwrap();
        path
    };
    let stale_aside = put(".s.drop.1", &stale);
    let lost_aside = put(".l.drop.2", &fresh);
    let kept_aside = put(".k.drop.3", &fresh);
    let kept = put("k", b"{}");

    let young = scan_at(dir.path(), true, SystemTime::now());
    assert!(young.reapable.is_empty(), "{young:?}");
    assert!(stale_aside.is_file() && lost_aside.is_file() && kept_aside.is_file());

    let mut reaped = scan_at(dir.path(), true, later()).reapable;
    reaped.sort();
    let mut want = vec![kept_aside.clone(), lost_aside.clone(), stale_aside.clone()];
    want.sort();
    assert_eq!(reaped, want);
    assert!(!stale_aside.exists() && !lost_aside.exists() && !kept_aside.exists());
    assert!(!era.join("s").exists(), "a stale aside is never restored");
    assert_eq!(
        std::fs::read(era.join("l")).unwrap(),
        fresh,
        "a fresh aside whose marker was lost is linked back"
    );
    assert_eq!(
        std::fs::read(&kept).unwrap(),
        b"{}",
        "a standing marker stays"
    );
}

/// An aside of a pre-record marker (its body the bare admin name) is judged
/// against that admin name's entry: a lost fresh one is linked back, a
/// stale one removed.
// trace:TASK-b6b1278890774ef993d2ebc327862470-072 | ai:claude
#[test]
fn pre_record_drop_asides_are_judged_by_admin_name() {
    let dir = repo();
    let anchor = source(dir.path()).anchor;
    let era = anchor.join(NONCE_ERA_DIR);
    ensure_dir(&era, true).unwrap();
    let put = |name: &str, bytes: &[u8]| {
        let path = era.join(name);
        std::fs::write(&path, bytes).unwrap();
        std::fs::set_permissions(&path, std::os::unix::fs::PermissionsExt::from_mode(0o600))
            .unwrap();
        path
    };
    // "wt" names a worktree admin entry that exists; "gone" names none.
    std::fs::create_dir_all(dir.path().join(".git").join("worktrees").join("wt")).unwrap();
    let lost = put(".m.drop.1", b"wt");
    let stale = put(".g.drop.2", b"gone");

    assert_eq!(
        scan_at(dir.path(), false, later()).reapable,
        [stale.clone(), lost.clone()]
    );
    scan_at(dir.path(), true, later());
    assert!(!lost.exists() && !stale.exists());
    assert_eq!(
        std::fs::read(era.join("m")).unwrap(),
        b"wt",
        "the lost pre-record marker is linked back"
    );
    assert!(!era.join("g").exists(), "a stale one is never restored");
}

/// A torn record aside (a partial JSON body) or any body that cannot be a
/// bare admin name is undecidable: reported as corrupt, never removed or
/// restored, however old.
// trace:TASK-b6b1278890774ef993d2ebc327862470-075 | ai:claude
#[test]
fn a_torn_era_marker_aside_is_reported_and_kept() {
    let dir = repo();
    let anchor = source(dir.path()).anchor;
    let era = anchor.join(NONCE_ERA_DIR);
    ensure_dir(&era, true).unwrap();
    let mut asides = Vec::new();
    // trace:TASK-b6b1278890774ef993d2ebc327862470-078 | ai:claude
    let long = vec![b'a'; 256];
    for (i, body) in [
        &b"{\"admin\":\"wt\",\"admin_d"[..],
        b"a/b",
        b"x\0y",
        b"..",
        b".",
        &long,
        b"\"",
        b"{",
        b"}",
    ]
    .into_iter()
    .enumerate()
    {
        let path = era.join(format!(".t{i}.drop.{i}"));
        std::fs::write(&path, body).unwrap();
        std::fs::set_permissions(&path, std::os::unix::fs::PermissionsExt::from_mode(0o600))
            .unwrap();
        asides.push(path);
    }
    let reaped = scan_at(dir.path(), true, later());
    assert_eq!(reaped.corrupt, asides);
    assert!(reaped.reapable.is_empty(), "{reaped:?}");
    for (i, aside) in asides.iter().enumerate() {
        assert!(aside.is_file(), "kept: {}", aside.display());
        assert!(!era.join(format!("t{i}")).exists(), "never restored");
    }
}

/// An era marker is written whole or not at all, create-new; a crashed
/// writer's temp file is reaped once old.
// trace:TASK-b6b1278890774ef993d2ebc327862470-075 | ai:claude
#[test]
fn era_marker_writes_are_atomic_and_temps_reaped() {
    let dir = repo();
    let anchor = source(dir.path()).anchor;
    let era = anchor.join(NONCE_ERA_DIR);
    ensure_dir(&era, true).unwrap();
    let marker = era.join("m");
    write_source_id(&marker, b"first").unwrap();
    let again = write_source_id(&marker, b"second").unwrap_err();
    assert_eq!(again.kind(), std::io::ErrorKind::AlreadyExists);
    assert_eq!(std::fs::read(&marker).unwrap(), b"first");
    let names = |d: &Path| -> Vec<String> {
        std::fs::read_dir(d)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .filter(|n| n.starts_with(ID_TEMP_PREFIX))
            .collect()
    };
    assert!(names(&anchor).is_empty(), "no temp left behind");
    // Without a no-replace rename it is linked in instead.
    NOREPLACE_UNSUPPORTED.with(|f| f.set(true));
    let linked = write_source_id(&era.join("n"), b"linked");
    let refused = write_source_id(&marker, b"third");
    NOREPLACE_UNSUPPORTED.with(|f| f.set(false));
    linked.unwrap();
    assert_eq!(
        refused.unwrap_err().kind(),
        std::io::ErrorKind::AlreadyExists
    );
    assert_eq!(std::fs::read(era.join("n")).unwrap(), b"linked");
    assert_eq!(std::fs::metadata(era.join("n")).unwrap().nlink(), 1);
    assert!(names(&anchor).is_empty(), "no temp left behind");
    // A crashed writer's temp: kept while young, reaped once old.
    let temp = anchor.join(format!("{ID_TEMP_PREFIX}dead.tmp"));
    std::fs::write(&temp, b"{").unwrap();
    scan_at(dir.path(), true, SystemTime::now());
    assert!(temp.is_file());
    assert!(scan_at(dir.path(), true, later()).reapable.contains(&temp));
    assert!(!temp.exists());
}

/// An empty pre-record body is the main checkout's admin name, whose entry
/// is the common Git dir: its aside is settled as before, never reported
/// corrupt. Lost, it is linked back; beside a standing marker, removed.
// trace:TASK-b6b1278890774ef993d2ebc327862470-075 | ai:claude
#[test]
fn a_main_checkout_pre_record_aside_is_settled_not_corrupt() {
    let dir = repo();
    let anchor = source(dir.path()).anchor;
    let era = anchor.join(NONCE_ERA_DIR);
    ensure_dir(&era, true).unwrap();
    let put = |name: &str, bytes: &[u8]| {
        let path = era.join(name);
        std::fs::write(&path, bytes).unwrap();
        std::fs::set_permissions(&path, std::os::unix::fs::PermissionsExt::from_mode(0o600))
            .unwrap();
        path
    };
    let lost = put(".m.drop.1", b"");
    let redundant = put(".k.drop.2", b"");
    let kept = put("k", b"standing");

    let reaped = scan_at(dir.path(), true, later());
    assert!(reaped.corrupt.is_empty(), "{reaped:?}");
    assert_eq!(reaped.reapable, [redundant.clone(), lost.clone()]);
    assert!(!lost.exists() && !redundant.exists());
    assert_eq!(
        std::fs::read(era.join("m")).unwrap(),
        b"",
        "the lost main-checkout marker is linked back"
    );
    assert_eq!(
        std::fs::read(&kept).unwrap(),
        b"standing",
        "a standing marker stays"
    );
}

/// A 255-byte admin name is still a name: judged, not reported corrupt.
// trace:TASK-b6b1278890774ef993d2ebc327862470-078 | ai:claude
#[test]
fn a_255_byte_bare_admin_name_is_judged() {
    let dir = repo();
    let anchor = source(dir.path()).anchor;
    let era = anchor.join(NONCE_ERA_DIR);
    ensure_dir(&era, true).unwrap();
    let aside = era.join(".n.drop.1");
    std::fs::write(&aside, vec![b'a'; 255]).unwrap();
    std::fs::set_permissions(&aside, std::os::unix::fs::PermissionsExt::from_mode(0o600)).unwrap();
    let report = scan_at(dir.path(), false, later());
    assert!(report.corrupt.is_empty(), "{report:?}");
    assert_eq!(report.reapable, [aside], "no such worktree: stale");
}

/// A temp a crashed mailbox mint left in the checkout's `.aida` is kept
/// while young and reaped once old; its nonce never reaches the mailbox.
// trace:TASK-b6b1278890774ef993d2ebc327862470-078 | ai:claude
#[test]
fn a_crashed_mint_temp_in_the_checkout_is_reaped_once_old() {
    let dir = repo();
    let aida = dir.path().join(".aida");
    std::fs::create_dir_all(&aida).unwrap();
    let temp = aida.join(format!("{ID_TEMP_PREFIX}dead.tmp"));
    std::fs::write(&temp, "0".repeat(32)).unwrap();
    assert!(scan_at(dir.path(), true, SystemTime::now())
        .reapable
        .is_empty());
    assert!(temp.is_file(), "a writer may still be placing it");
    assert_eq!(scan_at(dir.path(), true, later()).reapable, [temp.clone()]);
    assert!(!temp.exists());
}

/// Without a no-replace rename or hard links, the write falls back to
/// create-new on the final name: it still succeeds, still refuses an
/// existing file, and leaves no temp.
// trace:TASK-b6b1278890774ef993d2ebc327862470-078 | ai:claude
#[test]
fn without_rename_or_links_the_write_falls_back_to_create_new() {
    let dir = repo();
    let anchor = source(dir.path()).anchor;
    let era = anchor.join(NONCE_ERA_DIR);
    ensure_dir(&era, true).unwrap();
    let marker = era.join("m");
    NOREPLACE_UNSUPPORTED.with(|f| f.set(true));
    LINK_UNSUPPORTED.with(|f| f.set(true));
    let written = write_source_id(&marker, b"first");
    let again = write_source_id(&marker, b"second");
    NOREPLACE_UNSUPPORTED.with(|f| f.set(false));
    LINK_UNSUPPORTED.with(|f| f.set(false));
    written.unwrap();
    assert_eq!(again.unwrap_err().kind(), std::io::ErrorKind::AlreadyExists);
    assert_eq!(std::fs::read(&marker).unwrap(), b"first");
    let meta = std::fs::metadata(&marker).unwrap();
    assert_eq!(meta.mode() & 0o777, 0o600);
    let temps: Vec<_> = std::fs::read_dir(&anchor)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .filter(|n| n.starts_with(ID_TEMP_PREFIX))
        .collect();
    assert!(temps.is_empty(), "{temps:?}");
}

/// Run `f` with `faults` armed in `write_source_id`; `no_rename` and
/// `no_link` make the filesystem lack a no-replace rename / hard links.
fn with_faults<T>(
    faults: &[&'static str],
    no_rename: bool,
    no_link: bool,
    f: impl FnOnce() -> T,
) -> T {
    SOURCE_ID_FAULTS.with(|v| *v.borrow_mut() = faults.to_vec());
    NOREPLACE_UNSUPPORTED.with(|c| c.set(no_rename));
    LINK_UNSUPPORTED.with(|c| c.set(no_link));
    let out = f();
    SOURCE_ID_FAULTS.with(|v| v.borrow_mut().clear());
    NOREPLACE_UNSUPPORTED.with(|c| c.set(false));
    LINK_UNSUPPORTED.with(|c| c.set(false));
    out
}

fn id_temps(dir: &Path) -> Vec<String> {
    std::fs::read_dir(dir)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .filter(|n| n.starts_with(ID_TEMP_PREFIX))
        .collect()
}

/// A fallback write that cannot fill its file leaves no partial file at the
/// final name, so a retry writes it whole instead of meeting AlreadyExists.
/// A failed temp write leaves neither the temp nor the target.
// trace:TASK-b6b1278890774ef993d2ebc327862470-082 | ai:claude
#[test]
fn a_failed_fallback_write_leaves_no_partial_file() {
    let dir = tempfile::tempdir().unwrap();
    let anchor = dir.path().join("anchor");
    let era = anchor.join(NONCE_ERA_DIR);
    std::fs::create_dir_all(&era).unwrap();
    let marker = era.join("m");
    let failed = with_faults(&["write-final"], true, true, || {
        write_source_id(&marker, b"m")
    });
    assert_eq!(failed.unwrap_err().raw_os_error(), Some(libc::EIO));
    assert!(!marker.exists(), "the partial file was unlinked");
    assert!(id_temps(&anchor).is_empty());
    with_faults(&[], true, true, || write_source_id(&marker, b"m")).unwrap();
    assert_eq!(std::fs::read(&marker).unwrap(), b"m");

    let other = era.join("o");
    let failed = with_faults(&["write-temp"], false, false, || {
        write_source_id(&other, b"o")
    });
    assert_eq!(failed.unwrap_err().raw_os_error(), Some(libc::EIO));
    assert!(!other.exists());
    assert!(id_temps(&anchor).is_empty());
}

/// Once the target is placed, failing to remove the temp or sync a
/// directory is a warning: the write returns Ok with the file whole, on the
/// rename path and on the link path (whose temp then survives for gc).
// trace:TASK-b6b1278890774ef993d2ebc327862470-082 | ai:claude
#[test]
fn post_placement_failures_warn_and_return_ok() {
    let dir = tempfile::tempdir().unwrap();
    let anchor = dir.path().join("anchor");
    let era = anchor.join(NONCE_ERA_DIR);
    std::fs::create_dir_all(&era).unwrap();
    for (name, no_rename, temps_left) in [("renamed", false, 0), ("linked", true, 1)] {
        let marker = era.join(name);
        with_faults(&["remove-temp", "sync-dir"], no_rename, false, || {
            write_source_id(&marker, b"whole")
        })
        .unwrap_or_else(|e| panic!("{name}: {e}"));
        assert_eq!(std::fs::read(&marker).unwrap(), b"whole", "{name}");
        assert_eq!(id_temps(&anchor).len(), temps_left, "{name}");
        for temp in id_temps(&anchor) {
            std::fs::remove_file(anchor.join(temp)).unwrap();
        }
    }
}

/// A pruned worktree's era marker, owned by admin name `admin`.
// trace:BUG-2770 | ai:claude
fn pruned_marker(root: &Path, admin: &str) -> PathBuf {
    let era = source(root).anchor.join(NONCE_ERA_DIR);
    ensure_dir(&era, true).unwrap();
    let path = era.join(admin);
    let record = EraMarker {
        admin: admin.into(),
        admin_dir: root.join(".git").join("worktrees").join(admin),
        dev: 1,
        ino: 2,
    };
    std::fs::write(&path, serde_json::to_vec(&record).unwrap()).unwrap();
    std::fs::set_permissions(&path, std::os::unix::fs::PermissionsExt::from_mode(0o600)).unwrap();
    path
}

/// Leftovers whose owner is live are never removed, and a dry run reports
/// them as live beside the dead owner's candidates it would remove.
// trace:BUG-2770 trace:BUG-2770.AC1 trace:BUG-2770.AC3 trace:BUG-2770.AC4 | ai:claude
#[test]
fn a_live_owner_keeps_its_leftovers() {
    let dir = repo();
    let root = dir.path().to_path_buf();
    let tomb = root.join(".aida").join(".mailbox-tomb-aaaa");
    tomb_like(&tomb, &[]);
    let live = pruned_marker(&root, "lane-live");
    let dead = pruned_marker(&root, "lane-dead");
    let live_admin = root
        .canonicalize()
        .unwrap()
        .join(".git/worktrees/lane-live");
    let judge = |owner: &Owner| match owner {
        Owner::Checkout(c) if *c == root => OwnerLiveness::Live,
        Owner::Worktree(admin) if *admin == live_admin => OwnerLiveness::Live,
        _ => OwnerLiveness::Dead,
    };
    let scope = Scope {
        min_age: None,
        owner: &judge,
    };
    let dry = scan_scoped_at(&root, false, later(), &scope);
    assert_eq!(dry.reapable, [dead.clone()]);
    let mut held = dry.held.clone();
    held.sort_by(|a, b| a.path.cmp(&b.path));
    let mut want = vec![
        HeldLeftover {
            path: tomb.clone(),
            owner: OwnerLiveness::Live,
        },
        HeldLeftover {
            path: live.clone(),
            owner: OwnerLiveness::Live,
        },
    ];
    want.sort_by(|a, b| a.path.cmp(&b.path));
    assert_eq!(held, want);

    let reaped = scan_scoped_at(&root, true, later(), &scope);
    assert_eq!(reaped.reapable, [dead.clone()]);
    assert!(!dead.exists());
    assert!(
        tomb.is_dir() && live.is_file(),
        "a live owner's leftovers stay"
    );
}

/// An owner that cannot be judged is skipped, fail-safe.
// trace:BUG-2770 trace:BUG-2770.AC3 trace:BUG-2770.AC4 | ai:claude
#[test]
fn an_unknown_owner_is_kept() {
    let dir = repo();
    let marker = pruned_marker(dir.path(), "lane-x");
    let unknown = |_: &Owner| OwnerLiveness::Unknown;
    let scope = Scope {
        min_age: None,
        owner: &unknown,
    };
    let report = scan_scoped_at(dir.path(), true, later(), &scope);
    assert!(report.reapable.is_empty(), "{report:?}");
    assert_eq!(
        report.held,
        [HeldLeftover {
            path: marker.clone(),
            owner: OwnerLiveness::Unknown,
        }]
    );
    assert!(marker.is_file());
}

/// `min_age` scopes every mailbox leftover, era markers included: one
/// younger than it is not even a candidate.
// trace:BUG-2770 trace:BUG-2770.AC2 trace:BUG-2770.AC4 | ai:claude
#[test]
fn older_than_scopes_mailbox_leftovers() {
    let dir = repo();
    let marker = pruned_marker(dir.path(), "lane-y");
    let tomb = dir.path().join(".aida").join(".mailbox-tomb-bbbb");
    tomb_like(&tomb, &[]);
    let dead = |_: &Owner| OwnerLiveness::Dead;
    let day = Duration::from_secs(86_400);
    let scope = Scope {
        min_age: Some(day),
        owner: &dead,
    };
    let young = scan_scoped_at(dir.path(), true, later(), &scope);
    assert!(
        young.reapable.is_empty() && young.held.is_empty(),
        "{young:?}"
    );
    assert!(marker.is_file() && tomb.is_dir());

    let aged = SystemTime::now() + day + Duration::from_secs(60);
    let mut reaped = scan_scoped_at(dir.path(), true, aged, &scope).reapable;
    reaped.sort();
    let mut want = vec![marker.clone(), tomb.clone()];
    want.sort();
    assert_eq!(reaped, want);
    assert!(!marker.exists() && !tomb.exists());
}

/// An id temp under the anchor belongs to no checkout, so a scoped scan
/// cannot judge its owner: it is held while younger than
/// `ORPHAN_TEMP_AFTER` and reaped once older, while a checkout's own temp
/// still waits on its owner and `min_age` still scopes both.
// trace:TASK-3478 | ai:claude
#[test]
fn an_unattributed_anchor_temp_is_reaped_past_the_orphan_floor() {
    use super::leftovers::ORPHAN_TEMP_AFTER;
    let dir = repo();
    let root = dir.path().to_path_buf();
    let anchor = source(&root).anchor;
    let orphan = anchor.join(format!("{ID_TEMP_PREFIX}orphan.tmp"));
    std::fs::write(&orphan, b"{").unwrap();
    let owned = root
        .join(".aida")
        .join(format!("{ID_TEMP_PREFIX}owned.tmp"));
    std::fs::write(&owned, b"0").unwrap();
    // The `aida agent gc` judge: unattributed is Unknown; this checkout is live.
    let judge = |owner: &Owner| match owner {
        Owner::Unattributed => OwnerLiveness::Unknown,
        _ => OwnerLiveness::Live,
    };
    let scope = Scope {
        min_age: None,
        owner: &judge,
    };
    let young = scan_scoped_at(&root, true, later(), &scope);
    assert!(young.reapable.is_empty(), "{young:?}");
    assert!(young.held.contains(&HeldLeftover {
        path: orphan.clone(),
        owner: OwnerLiveness::Unknown,
    }));
    assert!(orphan.is_file() && owned.is_file());

    let aged = SystemTime::now() + ORPHAN_TEMP_AFTER + Duration::from_secs(60);
    let week = Duration::from_secs(7 * 86_400);
    let scoped = Scope {
        min_age: Some(week),
        owner: &judge,
    };
    let floored = scan_scoped_at(&root, true, aged, &scoped);
    assert!(floored.reapable.is_empty(), "min_age still scopes it");
    assert!(orphan.is_file());

    let reaped = scan_scoped_at(&root, true, aged, &scope);
    assert_eq!(reaped.reapable, [orphan.clone()]);
    assert!(!orphan.exists());
    assert!(owned.is_file(), "a live checkout's temp stays");
    assert_eq!(
        reaped.held,
        [HeldLeftover {
            path: owned.clone(),
            owner: OwnerLiveness::Live,
        }]
    );
}
