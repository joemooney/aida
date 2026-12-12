//! STORY-2894 S2: the keyed-ledger (E2) coverage of scripts/store-writers.toml,
//! the wider regeneration post-condition, and the before-sha check.
// trace:TASK-3966 | ai:claude
use super::*;
// The parent test module's `LEDGER` is fixture text; this is the path.
use crate::gate::train_generated::LEDGER;
use crate::pr_train::{build, build_with, verify_structure, Built, Member};

const HEAD: &str = "# c\nversion = 2\n\n";
const OP: &str = "operation = [\n  { id = \"o\", disposition = \"blocked\" },\n]\n";

/// A ledger in generator form with `rows` (`id` or `id:disposition`) as its
/// writer rows.
fn ledger(rows: &[&str]) -> String {
    let rows: String = rows
        .iter()
        .map(|row| {
            let (id, disposition) = row.split_once(':').unwrap_or((row, "blocked"));
            format!("  {{ id = \"{id}\", disposition = \"{disposition}\" }},\n")
        })
        .collect();
    format!("{HEAD}writer = [\n{rows}]\n\n{OP}")
}

fn store(entry: &str) -> &'static TrainEntry {
    TRAIN_GENERATED.iter().find(|e| e.name == entry).unwrap()
}

/// A base holding the ledger [a, z]; member `pr` adds its writer row and
/// edits its own source file (`code`).
struct Train {
    _dir: tempfile::TempDir,
    repo: std::path::PathBuf,
    base: String,
}

impl Train {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path().join("repo");
        std::fs::create_dir_all(repo.join("scripts")).unwrap();
        fixture_git(&repo, &["init", "-q", "-b", "main"]);
        std::fs::write(repo.join(LEDGER), ledger(&["a", "z"])).unwrap();
        std::fs::write(repo.join("x.rs"), "x\n").unwrap();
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

    fn member(&self, pr: u64, rows: &[&str], code: &str, body: &str) -> Member {
        self.member_files(pr, rows, &[(code, body)])
    }

    /// [`Train::member`], editing several source files.
    fn member_files(&self, pr: u64, rows: &[&str], files: &[(&str, &str)]) -> Member {
        fixture_git(
            &self.repo,
            &["checkout", "-q", "-B", &format!("m{pr}"), &self.base],
        );
        std::fs::write(self.repo.join(LEDGER), ledger(rows)).unwrap();
        for (code, body) in files {
            std::fs::write(self.repo.join(code), body).unwrap();
        }
        fixture_git(&self.repo, &["add", "."]);
        fixture_git(
            &self.repo,
            &[
                "-c",
                "maintenance.auto=false",
                "-c",
                "gc.auto=0",
                "commit",
                "-qm",
                "member",
            ],
        );
        Member {
            pr,
            head: fixture_git(&self.repo, &["rev-parse", "HEAD"]),
            subject: format!("member {pr}"),
            ..Default::default()
        }
    }

    fn build(&self, members: &[Member]) -> Built {
        build_with(
            &self.repo,
            &self.base,
            members,
            Some(store("store-writers")).into(),
        )
        .unwrap()
    }
}

/// AC1: two members that each add a different row (adjacent lines, so git's
/// line merge conflicts) both land in one train; the tip carries both rows
/// in generator order and the landing proof rebuilds the row merge.
#[test]
fn two_disjoint_row_additions_land_in_one_train() {
    let t = Train::new();
    let members = [
        t.member(1, &["a", "b", "z"], "y.rs", "y\n"),
        t.member(2, &["a", "c", "z"], "w.rs", "w\n"),
    ];
    let strict = build(&t.repo, &t.base, &members).unwrap();
    assert_eq!(strict.cars.len(), 1, "git's line merge conflicts today");
    let train = t.build(&members);
    assert_eq!(train.cars.len(), 2, "{:?}", train.dropped);
    assert!(train.cars[0].row_merged.is_empty());
    assert_eq!(train.cars[1].row_merged, [LEDGER]);
    let tip = fixture_git(&t.repo, &["show", &format!("{}:{LEDGER}", train.tip)]);
    assert_eq!(format!("{tip}\n"), ledger(&["a", "b", "c", "z"]));
    verify_structure(&t.repo, &train, Some(store("store-writers")).into()).unwrap();
    // A config that now protects the ledger, or a forged car, refuses.
    let why = verify_structure(&t.repo, &train, Default::default()).unwrap_err();
    assert!(
        format!("{why:#}").contains("row merge is not allowed"),
        "{why:#}"
    );
    let mut forged = train.clone();
    forged.cars[1].row_merged = vec!["x.rs".into()];
    assert!(verify_structure(&t.repo, &forged, Some(store("store-writers")).into()).is_err());
}

/// AC1: the same id changed by an earlier member ejects as a hand-written
/// conflict, and so does a conflict outside the ledger.
#[test]
fn a_same_id_conflict_or_a_hand_written_conflict_ejects() {
    let t = Train::new();
    let first = t.member(1, &["a", "b", "z"], "y.rs", "y\n");
    let same_id = t.member(2, &["a", "b:host_only", "z"], "w.rs", "w\n");
    let train = t.build(&[first.clone(), same_id]);
    assert_eq!(train.cars.len(), 1);
    assert!(
        train.dropped[0]
            .reason
            .contains("also edits store-writers row `b`"),
        "{:?}",
        train.dropped
    );
    let hand = t.member(3, &["a", "c", "z"], "y.rs", "other\n");
    let train = t.build(&[first, hand]);
    assert_eq!(train.cars.len(), 1);
    assert!(
        train.dropped[0]
            .reason
            .contains("conflicts outside the store-writers rows"),
        "{:?}",
        train.dropped
    );
}

/// Only a member that changes the ledger and some hand-written path, but not
/// the generator, is row-merged; a protected ledger is never row-merged.
#[test]
fn only_an_eligible_member_is_row_merged() {
    let e = store("store-writers");
    let paths = |p: &[&str]| p.iter().map(|s| s.to_string()).collect::<Vec<_>>();
    assert!(ledger_member(e, &paths(&[LEDGER, "x.rs"])));
    assert!(!ledger_member(e, &paths(&[LEDGER])));
    assert!(!ledger_member(
        e,
        &paths(&[LEDGER, "x.rs", "scripts/check-store-writers.py"])
    ));
    assert!(!ledger_member(e, &paths(&["x.rs"])));
    assert!(!ledger_member(
        store("showcase-search"),
        &paths(&[LEDGER, "x.rs"])
    ));
    assert!(ledger_entry(&ProtectedPaths::floor()).is_some());
    let mut protected = ProtectedPaths::floor();
    protected.extend(PathSource::Committed, [LEDGER.to_string()]);
    assert!(ledger_entry(&protected).is_none());
    let (entries, _) = runnable(&ProtectedPaths::floor());
    let one = vec![vec!["x.rs".to_string()]];
    assert_eq!(
        select(&entries, &one, &[LEDGER.to_string()]),
        ["store-writers"]
    );
}

/// The row merge itself: rows in key order, the header taken from the side
/// that changed it, and a row or header both sides changed refused.
#[test]
fn the_row_merge_applies_exactly_the_member_delta() {
    let (f, t, h) = (
        ledger(&["a", "z"]),
        ledger(&["a", "b", "z"]),
        ledger(&["c", "z"]),
    );
    assert_eq!(ledger_merge(&f, &t, &h).unwrap(), ledger(&["b", "c", "z"]));
    let v3 = |s: &str| s.replace("version = 2", "version = 3");
    assert_eq!(
        ledger_merge(&f, &t, &v3(&h)).unwrap(),
        v3(&ledger(&["b", "c", "z"]))
    );
    assert!(ledger_merge(&f, &v3(&t), &v3(&h))
        .unwrap_err()
        .contains("row ``"));
    let deleted = ledger(&["z"]);
    assert!(ledger_merge(&f, &deleted, &h)
        .unwrap_err()
        .contains("row `a`"));
    let commented = f.replace("writer = [\n", "writer = [\n  # note\n");
    assert!(
        ledger_merge(&commented, &t, &h).is_err(),
        "not generator form"
    );
    assert!(
        ledger_merge(&f, &t, &ledger(&["a", "a", "z"])).is_err(),
        "duplicate id"
    );
}

/// E2's coverage identity at build: an earlier member adds the same `y.rs`
/// line, so git resolves `y.rs` cleanly and the later car's diff outside the
/// ledger vanishes (its `w.rs` change keeps the car's diff non-empty). The
/// approval no longer covers the car, so it ejects.
#[test]
fn a_row_merge_whose_outside_diff_changes_ejects() {
    let t = Train::new();
    let members = [
        t.member(1, &["a", "b", "z"], "y.rs", "L\n"),
        t.member_files(2, &["a", "c", "z"], &[("y.rs", "L\n"), ("w.rs", "w\n")]),
    ];
    let train = t.build(&members);
    assert_eq!(train.cars.len(), 1, "{:?}", train.cars);
    assert_eq!(train.dropped.len(), 1);
    assert!(
        train.dropped[0]
            .reason
            .contains("its diff outside the store-writers rows changes too"),
        "{:?}",
        train.dropped
    );
}

/// E2's coverage identity at landing: a hand-built row-merged car whose diff
/// outside the ledger differs from its member's is refused, even with a
/// self-consistent recorded patch-id; the honest car passes.
#[test]
fn a_row_merged_car_with_a_drifted_outside_diff_is_refused() {
    let t = Train::new();
    let members = [
        t.member(1, &["a", "b", "z"], "y.rs", "y\n"),
        t.member(2, &["a", "c", "z"], "w.rs", "w\n"),
    ];
    let train = t.build(&members);
    assert_eq!(train.cars[1].row_merged, [LEDGER]);
    verify_structure(&t.repo, &train, Some(store("store-writers")).into()).unwrap();
    let (parent, car) = (&train.cars[0].commit, &train.cars[1]);
    fixture_git(&t.repo, &["checkout", "-q", "--detach", &car.commit]);
    std::fs::write(t.repo.join("extra.rs"), "unreviewed\n").unwrap();
    fixture_git(&t.repo, &["add", "extra.rs"]);
    let tree = fixture_git(&t.repo, &["write-tree"]);
    let message = crate::pr_train::car_message(&car.member);
    let commit = fixture_git(
        &t.repo,
        &[
            "-c",
            "maintenance.auto=false",
            "-c",
            "gc.auto=0",
            "commit-tree",
            &tree,
            "-p",
            parent,
            "-m",
            &message,
        ],
    );
    let mut forged = train.clone();
    forged.cars[1].patch_id =
        crate::gate::review_carryover::patch_id_excluding(&t.repo, parent, &commit, &[LEDGER])
            .unwrap();
    forged.cars[1].commit = commit.clone();
    forged.tip = commit;
    let why = verify_structure(&t.repo, &forged, Some(store("store-writers")).into()).unwrap_err();
    assert!(
        format!("{why:#}").contains("train patch proof changed"),
        "{why:#}"
    );
}

/// A ledger whose mediated routes are `routes` (`operation` or
/// `operation:scope`), in that order.
fn routed(writers: &[&str], routes: &[&str]) -> String {
    let rows: String = routes
        .iter()
        .map(|row| {
            let (op, scope) = row.split_once(':').unwrap_or((row, "x"));
            format!("  {{ operation = \"{op}\", scope = \"{scope}\" }},\n")
        })
        .collect();
    format!("{}\nmediated_route = [\n{rows}]\n", ledger(writers))
}

/// The merge writes what the generator writes: writer and operation rows
/// sorted by id, mediated routes in the tip's (unsorted) file order, a route
/// the member adds after the route it follows in the member's file. An
/// unsorted writer table (main's base has one) is sorted, as regeneration
/// would.
#[test]
fn the_row_merge_keeps_the_generator_order() {
    let f = routed(&["a", "z"], &["q", "edit", "p"]);
    let t = routed(&["a", "b", "z"], &["q", "edit", "p"]);
    let h = routed(&["a", "c", "z"], &["q", "edit", "r", "p:y"]);
    assert_eq!(
        ledger_merge(&f, &t, &h).unwrap(),
        routed(&["a", "b", "c", "z"], &["q", "edit", "r", "p:y"])
    );
    // A route the member adds first, and a route the train already deleted
    // as the one it follows.
    let t = routed(&["a", "b", "z"], &["q", "p"]);
    let h = routed(&["a", "c", "z"], &["n", "q", "edit", "s", "p"]);
    assert_eq!(
        ledger_merge(&f, &t, &h).unwrap(),
        routed(&["a", "b", "c", "z"], &["n", "q", "s", "p"])
    );
    // An unsorted tip writer table comes out sorted.
    let f = routed(&["a", "z", "m"], &["q", "p"]);
    let t = routed(&["a", "z", "m", "b"], &["q", "p"]);
    let h = routed(&["a", "z", "m", "c"], &["q", "p"]);
    assert_eq!(
        ledger_merge(&f, &t, &h).unwrap(),
        routed(&["a", "b", "c", "m", "z"], &["q", "p"])
    );
}

/// AC2 and the deletion fold-in, on the Rust side of the regen check.
#[test]
fn the_ledger_check_covers_every_table_deletions_and_the_version() {
    let op = r#"{ id = "o", sites = ["s"], disposition = "blocked", lock = "l" }"#;
    let route = r#"{ operation = "o", scope = "x" }"#;
    let inv = |writer: &str, ops: &str, routes: &str, version: u8| {
        let table = |name: &str, rows: &str| {
            if rows.is_empty() {
                String::new()
            } else {
                format!("\n{name} = [\n  {rows},\n]\n")
            }
        };
        format!(
            "version = {version}\nwriter = [\n  {writer},\n]\n{}{}",
            table("operation", ops),
            table("mediated_route", routes)
        )
    };
    let row = r#"{ id = "a", disposition = "blocked" }"#;
    let base = inv(row, op, route, 2);
    assert_eq!(ledger_violation(&base, &base), None);
    assert_eq!(
        ledger_violation(&base, &inv(row, &op.replace("\"s\"", "\"t\""), route, 2)),
        None
    );
    for (after, reason) in [
        (
            inv(r#"{ id = "z", disposition = "blocked" }"#, op, route, 2),
            "deleted reviewed writer row a",
        ),
        (inv(row, "", route, 2), "deleted reviewed operation row o"),
        (inv(row, op, "", 2), "deleted reviewed mediated_route row o"),
        (
            inv(row, &op.replace("\"l\"", "\"e\""), route, 2),
            "reviewed row o (operation)",
        ),
        (
            inv(row, op, &route.replace("\"x\"", "\"y\""), 2),
            "reviewed row o (mediated_route)",
        ),
        (
            inv(
                row,
                &format!(r#"{op}, {{ id = "p", disposition = "s2_typed" }}"#),
                route,
                2,
            ),
            "non-blocked row p (operation)",
        ),
        (
            inv(row, op, &format!(r#"{route}, {{ operation = "p" }}"#), 2),
            "row p (mediated_route)",
        ),
        (inv(row, op, route, 3), "header (version)"),
    ] {
        let got = ledger_violation(&base, &after).unwrap_or_default();
        assert!(got.contains(reason), "{reason}: {got}");
    }
}

/// AC3: a report whose `before` is not the tip's blob refuses with no commit.
#[test]
#[cfg(unix)]
fn a_tampered_before_sha_refuses() {
    let f = fixture(HONEST);
    let fresh = b"fresh\n";
    let forged = serde_json::to_string(&entry_report(0, b"not the tip\n", fresh)).unwrap();
    let launch = stub_launch(&f, "forged-before", "printf 'fresh\\n' > \"$out\"", fresh);
    let script = std::fs::read_to_string(&launch.program).unwrap();
    let honest = serde_json::to_string(&entry_report(0, STALE, fresh)).unwrap();
    crate::test_exec::write_executable(
        std::path::Path::new(&launch.program),
        &script.replace(&honest, &forged),
    );
    let refs = f.git(&["for-each-ref"]);
    assert_eq!(
        regen(&f, &f.train, &launch),
        Err(format!("{SEARCH} before-sha is not the train tip's blob"))
    );
    assert_eq!(f.git(&["for-each-ref"]), refs);
}
