//! STORY-HOME-1112: `[seat.default_delegations]` config resolution, trust
//! boundary (global widens/sets, worktree may only narrow), and team-roster
//! intersection.
// trace:STORY-b6b1278890774ef993d2ebc327862470-1112 | ai:antigravity

use super::*;

fn resolve(global: &str, project: &str, seat: &str) -> DefaultDelegations {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path().join("home");
    let proj = dir.path().join("proj");
    std::fs::create_dir_all(home.join(".aida")).unwrap();
    std::fs::create_dir_all(proj.join(".aida")).unwrap();
    if !global.is_empty() {
        std::fs::write(home.join(".aida/config.toml"), global).unwrap();
    }
    if !project.is_empty() {
        std::fs::write(proj.join(".aida/config.toml"), project).unwrap();
    }
    resolve_default_delegations_from(Some(&home), Some(&proj), seat)
}

#[test]
fn builtin_defaults_cover_advisor_and_each_other_seat_itself() {
    let advisor = resolve("", "", "advisor");
    assert_eq!(
        advisor.seats,
        vec!["advisor", "implementer", "integrator", "reviewer"]
    );
    assert_eq!(advisor.source, CapSource::Default);

    // Deprecated alias `dialog` normalizes to `advisor`.
    let dialog = resolve("", "", "dialog");
    assert_eq!(dialog, advisor);

    // Every other seat delegates only itself (STORY-HOME-1118): never a
    // reviewer, advisor or integrator for an implementer.
    // trace:STORY-b6b1278890774ef993d2ebc327862470-1118 | ai:claude
    for seat in ["implementer", "reviewer", "integrator", "product"] {
        let got = resolve("", "", seat);
        assert_eq!(got.seats, vec![seat], "{seat} should default to itself");
        assert_eq!(got.source, CapSource::Default);
    }
    assert!(resolve("", "", "human").seats.is_empty());
}

#[test]
fn global_config_overrides_builtin_defaults_including_empty_and_other_seats() {
    let narrowed = resolve(
        "[seat.default_delegations]\nadvisor = [\"advisor\", \"reviewer\"]\n",
        "",
        "advisor",
    );
    assert_eq!(narrowed.seats, vec!["advisor", "reviewer"]);
    assert_eq!(narrowed.source, CapSource::Global);

    let cleared = resolve("[seat.default_delegations]\nadvisor = []\n", "", "advisor");
    assert!(cleared.seats.is_empty());
    assert_eq!(cleared.source, CapSource::Global);

    let integrator = resolve(
        "[seat.default_delegations]\nintegrator = [\"reviewer\"]\n",
        "",
        "integrator",
    );
    assert_eq!(integrator.seats, vec!["reviewer"]);
    assert_eq!(integrator.source, CapSource::Global);
}

#[test]
fn project_config_may_only_narrow_never_widen() {
    // Worktree narrows built-in advisor default.
    let narrowed_builtin = resolve(
        "",
        "[seat.default_delegations]\nadvisor = [\"advisor\", \"implementer\"]\n",
        "advisor",
    );
    assert_eq!(narrowed_builtin.seats, vec!["advisor", "implementer"]);
    assert_eq!(narrowed_builtin.source, CapSource::Project);

    // A worktree cannot widen a seat's built-in default past itself.
    let attempt_widen = resolve(
        "",
        "[seat.default_delegations]\nintegrator = [\"reviewer\", \"implementer\", \"integrator\"]\n",
        "integrator",
    );
    assert_eq!(attempt_widen.seats, vec!["integrator"]);
    // ...and can remove the self-entry.
    let removed = resolve("", "[seat.default_delegations]\nproduct = []\n", "product");
    assert!(removed.seats.is_empty());

    // Worktree cannot widen past a narrowed global config; only intersection survives.
    let global = "[seat.default_delegations]\nadvisor = [\"advisor\", \"implementer\"]\n";
    let project =
        "[seat.default_delegations]\nadvisor = [\"advisor\", \"reviewer\", \"integrator\"]\n";
    let intersected = resolve(global, project, "advisor");
    assert_eq!(intersected.seats, vec!["advisor"]);
    assert_eq!(intersected.source, CapSource::Project);

    // Worktree naming a superset of global leaves global untouched (source stays Global).
    let superset = resolve(
        global,
        "[seat.default_delegations]\nadvisor = [\"advisor\", \"implementer\", \"reviewer\"]\n",
        "advisor",
    );
    assert_eq!(superset.seats, vec!["advisor", "implementer"]);
    assert_eq!(superset.source, CapSource::Global);

    // Worktree may narrow to empty.
    let cleared = resolve(
        global,
        "[seat.default_delegations]\nadvisor = []\n",
        "advisor",
    );
    assert!(cleared.seats.is_empty());
    assert_eq!(cleared.source, CapSource::Project);
}

#[test]
fn malformed_entries_fall_back_safely() {
    let wrong_type = resolve(
        "[seat.default_delegations]\nadvisor = \"reviewer\"\n",
        "",
        "advisor",
    );
    assert_eq!(
        wrong_type.seats,
        vec!["advisor", "implementer", "integrator", "reviewer"]
    );
    assert_eq!(wrong_type.source, CapSource::Default);

    let non_string_item = resolve(
        "[seat.default_delegations]\nadvisor = [\"advisor\", 42]\n",
        "",
        "advisor",
    );
    assert_eq!(
        non_string_item.seats,
        vec!["advisor", "implementer", "integrator", "reviewer"]
    );
    assert_eq!(non_string_item.source, CapSource::Default);
}

#[test]
fn resolve_default_delegations_for_user_intersects_with_team_roster() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path().join("home");
    let proj = dir.path().join("proj");
    std::fs::create_dir_all(home.join(".aida")).unwrap();
    std::fs::create_dir_all(proj.join(".aida")).unwrap();
    // Create a minimal git repo + roster allowing only advisor and implementer.
    let status = crate::test_git::git_command()
        .args(["init", "-q", "-b", "main"])
        .current_dir(&proj)
        .status()
        .unwrap();
    assert!(status.success());
    let store = proj.join(".aida-store");
    std::fs::create_dir_all(store.join("objects")).unwrap();
    std::fs::write(
        proj.join(".aida/config.toml"),
        "store_path = \".aida-store\"\n",
    )
    .unwrap();
    aida_core::team::write_member_seats(&store, "roster-user", None, |_| {
        Some(vec!["advisor".into(), "implementer".into()])
    })
    .unwrap();

    let resolved =
        resolve_default_delegations_for_user_from(Some(&home), &proj, "roster-user", "advisor");
    assert_eq!(resolved.seats, vec!["advisor", "implementer"]);
    assert_eq!(resolved.source, CapSource::Default);
}
