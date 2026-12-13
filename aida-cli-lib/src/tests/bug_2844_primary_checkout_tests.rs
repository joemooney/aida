//! A primary checkout is never removed by AIDA's seat cleanup, however it is
//! spelled, while ordinary seat clones and linked worktrees still go.
// trace:BUG-2844 | ai:claude

use aida_core::primary_checkout::{is_primary_checkout, remove_checkout, PrimaryCheckoutRefusal};
use std::fs;
use std::path::{Path, PathBuf};

/// `main` (the project root, with one linked worktree registered), a donor
/// checkout with its own objects, and an ordinary private seat clone.
struct Fx {
    _tmp: tempfile::TempDir,
    main: PathBuf,
    donor: PathBuf,
    seat: PathBuf,
}

fn checkout(dir: &Path) {
    fs::create_dir_all(dir.join(".git/objects/info")).unwrap();
    fs::write(dir.join("keep.txt"), "keep\n").unwrap();
}

fn fixture() -> Fx {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().canonicalize().unwrap();
    let (main, donor, seat) = (
        root.join("main"),
        root.join("donor"),
        root.join("aida-seat-a"),
    );
    for dir in [&main, &donor, &seat] {
        checkout(dir);
    }
    fs::create_dir_all(main.join(".git/worktrees/linked")).unwrap();
    fs::create_dir_all(main.join(".aida/sessions")).unwrap();
    let alternates = main.join(".git/objects").display().to_string();
    fs::write(seat.join(".git/objects/info/alternates"), alternates + "\n").unwrap();
    lease(&main, "a", &seat);
    Fx {
        _tmp: tmp,
        main,
        donor,
        seat,
    }
}

fn lease(main: &Path, name: &str, seat: &Path) {
    let path = toml::Value::String(seat.display().to_string());
    let body = format!("tree_kind = \"clone\"\nworktree_path = {path}\n");
    fs::write(main.join(format!(".aida/sessions/{name}.toml")), body).unwrap();
}

fn assert_refused(path: &Path, main: &Path, survivor: &Path) {
    let err = remove_checkout(path, main).unwrap_err();
    assert!(err.is::<PrimaryCheckoutRefusal>(), "{err:#}");
    let text = format!("{err:#}");
    assert!(text.contains(&path.display().to_string()), "{text}");
    assert!(
        text.contains("this is the primary checkout; AIDA never deletes it"),
        "{text}"
    );
    assert!(survivor.join("keep.txt").exists());
}

#[test]
fn bug_2844_symlinked_and_trailing_slash_spellings_of_primary_are_refused() {
    let fx = fixture();
    let link = fx.main.parent().unwrap().join("main-link");
    #[cfg(unix)]
    std::os::unix::fs::symlink(&fx.main, &link).unwrap();
    #[cfg(unix)]
    assert_refused(&link, &fx.main, &fx.main);
    let slashed = PathBuf::from(format!("{}/", fx.main.display()));
    assert_refused(&slashed, &fx.main, &fx.main);
    let dotted = fx.seat.join("..").join("main");
    assert_refused(&dotted, &fx.main, &fx.main);
}

#[test]
fn bug_2844_ordinary_seat_clone_and_linked_worktree_are_still_removed() {
    let fx = fixture();
    assert!(!is_primary_checkout(&fx.seat, &fx.main).unwrap());
    remove_checkout(&fx.seat, &fx.main).unwrap();
    assert!(!fx.seat.exists());

    let linked = fx.main.parent().unwrap().join("aida-wt-b");
    fs::create_dir_all(&linked).unwrap();
    fs::write(
        linked.join(".git"),
        "gitdir: ../main/.git/worktrees/linked\n",
    )
    .unwrap();
    remove_checkout(&linked, &fx.main).unwrap();
    assert!(!linked.exists());
    assert!(fx.main.join("keep.txt").exists());
}

#[test]
fn bug_2844_checkout_a_seat_borrows_objects_from_is_refused() {
    let fx = fixture();
    assert!(!is_primary_checkout(&fx.donor, &fx.main).unwrap());
    // A relative alternates line resolves against the seat's objects dir.
    let alternates = fx.seat.join(".git/objects/info/alternates");
    fs::write(
        &alternates,
        "\n../../../main/.git/objects\n../../../donor/.git/objects\n",
    )
    .unwrap();
    assert_refused(&fx.donor, &fx.main, &fx.donor);
}

#[cfg(unix)]
#[test]
fn bug_2844_unreadable_seat_alternates_refuses() {
    let fx = fixture();
    let alternates = fx.seat.join(".git/objects/info/alternates");
    fs::remove_file(&alternates).unwrap();
    let fifo = std::ffi::CString::new(alternates.display().to_string()).unwrap();
    // SAFETY: a valid NUL-terminated path and mode.
    assert_eq!(unsafe { libc::mkfifo(fifo.as_ptr(), 0o600) }, 0);
    assert_refused(&fx.donor, &fx.main, &fx.donor);
}

#[test]
fn bug_2844_dangling_spelling_is_refused_and_absent_path_is_not() {
    let fx = fixture();
    assert!(!is_primary_checkout(&fx.main.join("no-such"), &fx.main).unwrap());
    #[cfg(unix)]
    {
        let dangling = fx.main.parent().unwrap().join("dangling");
        std::os::unix::fs::symlink(fx.main.join("no-such"), &dangling).unwrap();
        assert!(is_primary_checkout(&dangling, &fx.main).is_err());
    }
}
