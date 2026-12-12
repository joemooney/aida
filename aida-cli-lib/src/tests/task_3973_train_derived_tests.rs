//! STORY-2894 S3a: a member's edit to a registered derived output (the
//! showcase search data) is left to the train's regeneration (E1).
// trace:TASK-3973 | ai:claude
use super::*;
use crate::gate::train_generated::{derived_excluded, Tolerance};
use crate::pr_train::{build, build_with, regen, verify_structure, Built, Member, STACKED_DRIFT};

const DOCS: &str = "1\n2\n3\n4\n5\n6\n7\n";

struct Docs {
    _dir: tempfile::TempDir,
    repo: std::path::PathBuf,
    base: String,
}

impl Docs {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path().join("repo");
        std::fs::create_dir_all(repo.join("docs/showcase")).unwrap();
        fixture_git(&repo, &["init", "-q", "-b", "main"]);
        for (path, body) in [
            ("docs/showcase/build.py", "print()\n"),
            ("docs/a.md", DOCS),
            ("docs/b.md", "b\n"),
            (SEARCH, "a\nb\n"),
        ] {
            std::fs::write(repo.join(path), body).unwrap();
        }
        fixture_git(&repo, &["add", "."]);
        fixture_git(
            &repo,
            &[
                "-c",
                "maintenance.auto=false",
                "-c",
                "gc.auto=0",
                "commit",
                "-qm",
                "base",
            ],
        );
        let base = fixture_git(&repo, &["rev-parse", "HEAD"]);
        Self {
            _dir: dir,
            repo,
            base,
        }
    }

    /// Member `pr`: `files` written on a branch from the base.
    fn member(&self, pr: u64, files: &[(&str, &str)]) -> Member {
        let branch = format!("m{pr}");
        fixture_git(&self.repo, &["checkout", "-q", "-B", &branch, &self.base]);
        for (path, body) in files {
            std::fs::write(self.repo.join(path), body).unwrap();
        }
        fixture_git(
            &self.repo,
            &[
                "-c",
                "maintenance.auto=false",
                "-c",
                "gc.auto=0",
                "commit",
                "-qam",
                "m",
            ],
        );
        Member {
            pr,
            head: fixture_git(&self.repo, &["rev-parse", "HEAD"]),
            subject: format!("member {pr}"),
            ..Default::default()
        }
    }

    /// #1 and #2 each edit a guide and the search data on adjacent lines, so
    /// git's line merge conflicts; `extra` adds to #2's files.
    fn pair(&self, extra: &[(&str, &str)]) -> [Member; 2] {
        let mut second = vec![("docs/b.md", "B\n"), (SEARCH, "a\nB\n")];
        second.extend_from_slice(extra);
        let first = self.member(1, &[("docs/a.md", "A\n"), (SEARCH, "A\nb\n")]);
        [first, self.member(2, &second)]
    }

    fn build(&self, members: &[Member], tolerance: Tolerance) -> Built {
        build_with(&self.repo, &self.base, members, tolerance).unwrap()
    }

    fn search(&self, rev: &str) -> String {
        fixture_git(&self.repo, &["show", &format!("{rev}:{SEARCH}")])
    }
}

fn floor() -> Tolerance {
    Tolerance::of(&ProtectedPaths::floor())
}

fn ejected(train: &Built, cause: &str) {
    assert_eq!(train.cars.len(), 1, "{:?}", train.dropped);
    let reason = &train.dropped.iter().find(|e| e.pr == 2).unwrap().reason;
    assert!(reason.starts_with(cause), "{reason}");
}

/// a: both members land; #2's car keeps the tip's search data and names it,
/// the landing proof rebuilds it, and the regeneration commit carries the
/// regenerated file.
#[test]
#[cfg(unix)]
fn two_docs_members_that_each_edit_the_search_data_land_in_one_train() {
    let d = Docs::new();
    let members = d.pair(&[]);
    let strict = build(&d.repo, &d.base, &members).unwrap();
    assert_eq!(strict.cars.len(), 1, "git's line merge conflicts today");
    let train = d.build(&members, floor());
    assert_eq!(train.cars.len(), 2, "{:?}", train.dropped);
    assert!(train.cars[0].row_merged.is_empty());
    assert_eq!(train.cars[1].row_merged, [SEARCH]);
    assert_eq!(d.search(&train.tip), "A\nb");
    verify_structure(&d.repo, &train, floor()).unwrap();
    let body = "printf 'A\\nB\\n' > \"$out\"";
    let launch = stub_launch_in(&d.repo, "fresh", body, b"A\nb\n", b"A\nB\n");
    let (entries, _) = runnable(&ProtectedPaths::floor());
    let regen = regen::regen_commit_with(&d.repo, &train, &entries, &launch);
    assert_eq!(d.search(&regen.unwrap().unwrap().commit), "A\nB");
}

/// b: a hand-written guide edit that drifts when stacked still ejects.
#[test]
fn a_hand_written_drift_outside_the_excluded_paths_still_ejects() {
    let d = Docs::new();
    let line = |n: usize, to: &str| DOCS.replacen(&format!("{n}\n"), &format!("{to}\n"), 1);
    let (two, four) = (line(2, "two"), line(4, "four"));
    let members = [
        d.member(1, &[("docs/a.md", &two), (SEARCH, "A\nb\n")]),
        d.member(2, &[("docs/a.md", &four), (SEARCH, "a\nB\n")]),
    ];
    ejected(&d.build(&members, floor()), STACKED_DRIFT);
}

/// c: a conflict in the search data and in a guide ejects as a conflict.
#[test]
fn a_conflict_in_an_excluded_and_another_file_ejects() {
    let d = Docs::new();
    let members = [
        d.member(1, &[("docs/b.md", "B1\n"), (SEARCH, "A\nb\n")]),
        d.member(2, &[("docs/b.md", "B2\n"), (SEARCH, "a\nB\n")]),
    ];
    ejected(&d.build(&members, floor()), "it conflicts with main");
}

/// d: a config layer that protects the search data disables its exclusion.
#[test]
fn a_search_data_path_protected_by_a_config_layer_is_never_excluded() {
    let mut protected = ProtectedPaths::floor();
    protected.extend(PathSource::Committed, [SEARCH.to_string()]);
    let tolerance = Tolerance::of(&protected);
    let paths = ["docs/b.md".to_string(), SEARCH.to_string()];
    assert_eq!(derived_excluded(floor(), &paths), [SEARCH]);
    assert!(derived_excluded(tolerance, &paths).is_empty());
    let d = Docs::new();
    ejected(&d.build(&d.pair(&[]), tolerance), "it conflicts with main");
}

/// e: a member that changes the generator is judged strictly.
#[test]
fn a_member_that_changes_build_py_is_judged_strictly() {
    let d = Docs::new();
    let members = d.pair(&[("docs/showcase/build.py", "print(2)\n")]);
    ejected(&d.build(&members, floor()), "it conflicts with main");
}

/// f: a regeneration that refuses (the sandbox cannot start, or another car
/// changed the generator) never lands #2's car with the stale search data:
/// the train is rebuilt once, strictly, and #2 is ejected.
#[test]
#[cfg(unix)]
fn a_refused_regeneration_rebuilds_the_train_strictly_once() {
    let d = Docs::new();
    let (entries, _) = runnable(&ProtectedPaths::floor());
    let missing = regen::Launch {
        program: d.repo.join("no-such-bwrap").into(),
        timeout: std::time::Duration::from_secs(5),
    };
    let body = "printf 'A\\nB\\n' > \"$out\"";
    let honest = stub_launch_in(&d.repo, "honest", body, b"A\nb\n", b"A\nB\n");
    let generator = [
        ("docs/showcase/build.py", "print(3)\n"),
        ("docs/a.md", "A\n"),
        (SEARCH, "A\nb\n"),
    ];
    let generator = d.member(3, &generator);
    let [first, second] = d.pair(&[]);
    for (members, launch) in [
        ([first, second.clone()], &missing),
        ([generator, second], &honest),
    ] {
        let mut builds = Vec::new();
        let train =
            regen::regenerate_or_rebuild(&d.repo, d.build(&members, floor()), floor(), |t| {
                t.regen_refused = regen::regen_commit_with(&d.repo, t, &entries, launch).err();
                builds.push(t.cars.len());
            })
            .unwrap();
        assert_eq!(builds, [2, 1]);
        assert_eq!(train.cars[0].member.pr, members[0].pr);
        ejected(&train, "it conflicts with main");
    }
}

/// h: a member that only touches generated outputs is judged strictly: no
/// exclusion, so a conflict with an earlier car ejects with the strict
/// conflict reason, not a refusal from the excluded patch-id.
// trace:TASK-3973 | ai:claude
#[test]
fn a_member_that_only_touches_the_search_data_is_judged_strictly() {
    assert!(derived_excluded(floor(), &[SEARCH.to_string()]).is_empty());
    let d = Docs::new();
    let members = [
        d.member(1, &[("docs/a.md", "A\n"), (SEARCH, "A\nb\n")]),
        d.member(2, &[(SEARCH, "a\nB\n")]),
    ];
    ejected(&d.build(&members, floor()), "it conflicts with main");
}

/// g: the landing proof refuses a car whose excluded list was extended, and
/// an honest car once a config layer protects the search data.
#[test]
fn verify_structure_refuses_a_car_whose_excluded_list_was_extended() {
    let d = Docs::new();
    let train = d.build(&d.pair(&[]), floor());
    let mut forged = train.clone();
    forged.cars[1].row_merged.push("docs/b.md".into());
    let why = verify_structure(&d.repo, &forged, floor()).unwrap_err();
    assert!(format!("{why:#}").contains("not allowed"), "{why:#}");
    assert!(verify_structure(&d.repo, &train, floor().strict()).is_err());
}
