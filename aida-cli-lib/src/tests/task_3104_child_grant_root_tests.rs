// A headless child's grant is checked against the main checkout's roster,
// never the seat's own files. trace:TASK-3104 | ai:claude
use crate::gate::test_support::HERMETIC_TEST_USER;
use std::path::{Path, PathBuf};

/// `seat_store`: None leaves the seat's `.aida-store` link dangling; Some
/// makes it a real store whose roster allows those seats. `main_seats`
/// replaces the main roster the grant fixture wrote.
fn task_3104_run(
    seat_store: Option<&[&str]>,
    main_seats: &[&str],
    host_main: bool,
    resume: bool,
) -> (anyhow::Result<()>, bool, usize) {
    let tmp = tempfile::tempdir().unwrap();
    let (main, seat) = (tmp.path().join("main"), tmp.path().join("seat"));
    let (marker, fake) = (tmp.path().join("ran"), tmp.path().join("fake-agent"));
    let body = format!("#!/bin/sh\necho ran > '{}'\n", marker.display());
    crate::test_exec::write_executable(&fake, body);
    let _ambient = crate::test_env::AmbientGuard::hermetic_with_seat_and(
        &main,
        "advisor",
        &["implementer"],
        &[("AIDA_AGENT_CMD", Some(fake.to_str().unwrap())), ("AIDA_OS_WRAP", Some("0"))]
            .into_iter()
            .chain(["AIDA_HEADLESS_VENDOR", "AIDA_CONTAINED"].map(|k| (k, None)))
            .chain([("AIDA_HEADLESS_LANE", None)])
            .chain([("AIDA_STANDALONE_IMPLEMENTER", None), ("AIDA_TEE_HEADLESS", Some("0"))])
            .collect::<Vec<_>>(),
    );
    let roster = |store: PathBuf, seats: &[&str]| {
        std::fs::create_dir_all(store.join("objects")).unwrap();
        let seats: Vec<String> = seats.iter().map(|s| s.to_string()).collect();
        let user = HERMETIC_TEST_USER;
        aida_core::team::write_member_seats(&store, user, None, |_| Some(seats.clone())).unwrap();
    };
    roster(main.join(".aida-store"), main_seats);
    std::fs::create_dir_all(seat.join(".aida")).unwrap();
    std::fs::write(seat.join(".aida/config.toml"), "store_path = \".aida-store\"\n").unwrap();
    match seat_store {
        Some(seats) => roster(seat.join(".aida-store"), seats),
        None => std::os::unix::fs::symlink(tmp.path().join("gone"), seat.join(".aida-store"))
            .unwrap(),
    }
    let _cwd = crate::session::contained_cwd_seam::pin(&seat);
    let grants = || std::fs::read_dir(crate::gate::seat_authority::grant_dir().unwrap())
        .map_or(0, |d| d.count());
    let before = grants();
    let (log, sid) = (tmp.path().join("log"), "sid-3104");
    let tee = crate::headless_tee::TeeOptions { enabled: false, label: None };
    let host = host_main.then_some(main.as_path());
    let out = if resume {
        crate::session::spawn_claude_headless_resume_granted(
            host, "go", sid, &log, &seat, &tee, false, "implementer",
        )
    } else {
        use crate::session::HeadlessVendor::Claude;
        use aida_core::agents_config::AgentSeat::Implementer;
        let spawn = crate::session::spawn_vendor_headless_with_seat_granted;
        spawn(host, Claude, Implementer, "go", sid, &log, &tee, false)
    };
    (out.map(|_| ()), marker.exists(), grants() - before)
}

const BOTH: &[&str] = &["advisor", "implementer"];

#[test]
fn task_3104_dangling_seat_store_launches_from_the_main_roster() {
    for resume in [false, true] {
        let (out, ran, minted) = task_3104_run(None, BOTH, true, resume);
        out.unwrap_or_else(|e| panic!("resume={resume}: {e:#}"));
        assert!(ran && minted == 1, "resume={resume}: ran={ran} minted={minted}");
    }
}

#[test]
fn task_3104_main_roster_refusal_wins_over_the_seat_roster() {
    for resume in [false, true] {
        let (out, ran, minted) = task_3104_run(Some(BOTH), &["advisor"], true, resume);
        assert!(out.is_err(), "resume={resume}: the seat's roster decided its launch");
        assert!(!ran && minted == 0, "resume={resume}: ran={ran} minted={minted}");
    }
}

#[test]
fn task_3104_without_host_main_the_seat_root_decides_as_before() {
    assert_eq!(super::child_grant_root(None, Path::new("/s")), Path::new("/s"));
    let (out, ran, _) = task_3104_run(Some(BOTH), &["advisor"], false, false);
    out.unwrap();
    assert!(ran);
    let (out, ran, minted) = task_3104_run(None, BOTH, false, true);
    assert!(out.is_err() && !ran && minted == 0);
}
