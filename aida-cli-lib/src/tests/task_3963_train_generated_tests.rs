// trace:TASK-3963 | ai:claude
use super::*;
use crate::gate::mandate_gates::PathSource;

const DRIVER: &str = include_str!("../../../scripts/repair-generated.py");

fn tuple(items: &[&str]) -> String {
    let quoted: Vec<String> = items.iter().map(|i| format!("\"{i}\"")).collect();
    match quoted.as_slice() {
        [one] => format!("({one},)"),
        _ => format!("({})", quoted.join(",")),
    }
}

/// The driver's REGISTRY with comments and whitespace removed and its path
/// constants substituted.
fn python_registry() -> String {
    let mut text: String = DRIVER
        .lines()
        .filter(|l| !l.trim_start().starts_with('#'))
        .map(|l| l.split(" #").next().unwrap())
        .collect::<Vec<_>>()
        .join("\n");
    for line in DRIVER.lines() {
        if let Some((name, value)) = line.split_once(" = \"") {
            if name.chars().all(|c| c.is_ascii_uppercase() || c == '_') {
                text = text.replace(
                    &format!("({name},"),
                    &format!("(\"{}\",", value.trim_end_matches('"')),
                );
            }
        }
    }
    text.chars().filter(|c| !c.is_whitespace()).collect()
}

#[test]
fn every_train_entry_matches_its_embedded_registry_row() {
    let registry = python_registry();
    for e in TRAIN_GENERATED {
        let row = format!(
            "(\"{}\",{},{},{})",
            e.name,
            tuple(e.outputs),
            tuple(e.inputs),
            tuple(e.argv)
        );
        assert!(
            registry.contains(&row),
            "{} differs from REGISTRY: {row}",
            e.name
        );
    }
    let run: Vec<&str> = TRAIN_GENERATED
        .iter()
        .filter(|e| e.train_run)
        .map(|e| e.name)
        .collect();
    assert!(registry.contains(&format!("TRAIN_ENTRIES={}", tuple(&run))));
    assert_eq!(TRAIN_GENERATED[1].class, TrainClass::KeyedLedger);
}

#[test]
fn no_train_output_is_on_the_protected_floor_and_a_config_match_disables_it() {
    let floor = ProtectedPaths::floor();
    for e in TRAIN_GENERATED {
        let outputs: Vec<String> = e.outputs.iter().map(|p| p.to_string()).collect();
        assert!(
            touches_gates(&outputs, &floor).is_none(),
            "{} is protected",
            e.name
        );
    }
    let (all, warnings) = runnable(&floor);
    assert_eq!(all.len(), 2);
    assert!(warnings.is_empty());
    let mut protected = ProtectedPaths::floor();
    protected.extend(
        PathSource::Committed,
        ["scripts/store-writers.toml".to_string()],
    );
    let (some, warnings) = runnable(&protected);
    assert_eq!(
        some.iter().map(|e| e.name).collect::<Vec<_>>(),
        ["showcase-search"]
    );
    assert!(
        warnings[0].contains("store-writers disabled"),
        "{warnings:?}"
    );
}

#[test]
fn an_entry_runs_only_when_two_cars_touch_its_inputs() {
    let (entries, _) = runnable(&ProtectedPaths::floor());
    let cars = |paths: &[&[&str]]| -> Vec<Vec<String>> {
        paths
            .iter()
            .map(|p| p.iter().map(|s| s.to_string()).collect())
            .collect()
    };
    assert!(select(&entries, &cars(&[&["docs/a.md"], &["README.md"]]), &[]).is_empty());
    assert_eq!(
        select(&entries, &cars(&[&["docs/a.md"], &["docs/b.md"]]), &[]),
        ["showcase-search"]
    );
    assert_eq!(
        select(&entries, &cars(&[&["x/a.rs"], &["hooks/h"]]), &[]),
        ["store-writers"]
    );
    assert!(select(&entries, &cars(&[&["x/a.rsx"], &["docsy"]]), &[]).is_empty());
}

fn report(after: &str) -> Vec<RegenEntry> {
    vec![RegenEntry {
        name: "store-writers".into(),
        argv: TRAIN_GENERATED[1]
            .argv
            .iter()
            .map(|s| s.to_string())
            .collect(),
        status: 0,
        outputs: vec![RegenOutput {
            path: "scripts/store-writers.toml".into(),
            before: Some("aa".into()),
            after: Some(after.into()),
        }],
    }]
}

#[test]
fn a_non_canonical_report_refuses() {
    assert!(check_report(&["store-writers"], &report("bb")).is_ok());
    assert!(check_report(&["showcase-search"], &report("bb")).is_err());
    let mut bad = report("bb");
    bad[0].status = 1;
    assert!(check_report(&["store-writers"], &bad).is_err());
    let mut bad = report("bb");
    bad[0].argv.push("--extra".into());
    assert!(check_report(&["store-writers"], &bad).is_err());
    let mut bad = report("bb");
    bad[0].outputs[0].path = "scripts/other.toml".into();
    assert!(check_report(&["store-writers"], &bad).is_err());
}

#[test]
fn the_regen_commit_message_and_body_block_record_every_change() {
    let message = regen_message(&report("bb"));
    assert_eq!(
        message,
        "[AI:aida-train] chore(train): regenerate generated files\n\n\
         Aida-Train-Regenerated: store-writers scripts/store-writers.toml aa -> bb\n\
         Aida-Train-Regen-Command: store-writers python3 scripts/check-store-writers.py --regenerate\n"
    );
    assert!(crate::trailer_coverage::commit_completion_ids(REGEN_SUBJECT).is_empty());
    let regen = RegenCommit {
        commit: "c0ffee".into(),
        report: report("bb"),
    };
    let block = pr_body_block(&regen);
    assert!(block.starts_with(
        "aida-train-regenerated: c0ffee\n- store-writers `scripts/store-writers.toml` aa -> bb"
    ));
    assert!(regen_message(&report("aa")).ends_with("files\n\n\n"));
}

#[test]
fn verify_regen_refuses_other_paths_edited_messages_and_empty_commits() {
    let regen = RegenCommit {
        commit: "c".into(),
        report: report("bb"),
    };
    let touched = vec!["scripts/store-writers.toml".to_string()];
    let message = regen_message(&regen.report);
    assert!(verify_regen(&message, &touched, &regen).is_ok());
    let extra = vec![touched[0].clone(), "src/lib.rs".to_string()];
    assert!(verify_regen(&message, &extra, &regen).is_err());
    assert!(verify_regen(&format!("{message}smuggled\n"), &touched, &regen).is_err());
    let noop = RegenCommit {
        commit: "c".into(),
        report: report("aa"),
    };
    assert!(verify_regen(&regen_message(&noop.report), &[], &noop).is_err());
}

#[test]
fn ledger_rows_keep_reviewed_policy_and_new_rows_start_blocked() {
    let row = r#"{ id = "a", disposition = "host_only", blocker = "x" }"#;
    let inv = |rows: &str| format!("version = 2\nwriter = [\n  {rows},\n]\n");
    assert_eq!(ledger_violation(&inv(row), &inv(row)), None);
    let added = format!(r#"{row}, {{ id = "n", disposition = "blocked" }}"#);
    assert_eq!(ledger_violation(&inv(row), &inv(&added)), None);
    let edited = row.replace("\"x\"", "\"y\"");
    assert!(ledger_violation(&inv(row), &inv(&edited))
        .unwrap()
        .contains("reviewed row a"));
    let open = format!(r#"{row}, {{ id = "n", disposition = "s2_typed" }}"#);
    assert!(ledger_violation(&inv(row), &inv(&open))
        .unwrap()
        .contains("non-blocked row n"));
    assert!(ledger_violation("<<<<<<<", &inv(row)).is_some());
}

#[test]
fn a_car_that_changes_a_generator_disables_its_entry() {
    let (entries, _) = runnable(&ProtectedPaths::floor());
    let cars: Vec<Vec<String>> = vec![
        vec!["docs/a.md".into()],
        vec!["docs/b.md".into(), "docs/showcase/build.py".into()],
    ];
    let (trusted, warnings) = base_trusted(&entries, &cars);
    assert_eq!(
        trusted.iter().map(|e| e.name).collect::<Vec<_>>(),
        ["store-writers"]
    );
    assert!(
        warnings[0].contains("showcase-search disabled")
            && warnings[0].contains("docs/showcase/build.py"),
        "{warnings:?}"
    );
    assert!(select(&trusted, &cars, &[]).is_empty());
    for e in TRAIN_GENERATED.iter().filter(|e| e.train_run) {
        assert!(!e.generators.is_empty(), "{} names no generator", e.name);
    }
}

#[test]
fn a_refusal_is_one_bounded_line() {
    assert_eq!(refusal_line("a\n  b\tc\n"), "a b c");
    let long = "x".repeat(1000);
    assert_eq!(refusal_line(&long).len(), 403);
}

/// The spawn contract: only the checkout is writable, the toolchain and the
/// pinned generators are read-only, HOME and /tmp are empty tmpfs mounts,
/// the network is unshared, and the host root is never bound.
#[test]
#[cfg(target_os = "linux")]
fn the_regen_sandbox_binds_only_the_checkout_and_the_toolchain() {
    use std::path::PathBuf;
    let wt = PathBuf::from("/s/tip");
    let pinned = vec![(
        PathBuf::from("/s/generator-0"),
        PathBuf::from("/s/tip/docs/showcase/build.py"),
    )];
    let args = crate::pr_train::regen::sandbox_args(
        &wt,
        &[PathBuf::from("/usr"), PathBuf::from("/lib")],
        "/usr/bin:/bin".as_ref(),
        &pinned,
        "abc",
        "[\"showcase-search\"]",
    );
    let args: Vec<String> = args
        .iter()
        .map(|a| a.to_string_lossy().into_owned())
        .collect();
    let sep = args.iter().position(|a| a == "--").unwrap();
    let want = [
        "--unshare-all",
        "--unshare-net",
        "--die-with-parent",
        "--new-session",
        "--clearenv",
        "--ro-bind-try",
        "/usr",
        "/usr",
        "--ro-bind-try",
        "/lib",
        "/lib",
        "--dev",
        "/dev",
        "--proc",
        "/proc",
        "--tmpfs",
        "/tmp",
        "--tmpfs",
        "/aida-train-home",
        "--bind",
        "/s/tip",
        "/s/tip",
        "--ro-bind",
        "/s/generator-0",
        "/s/tip/docs/showcase/build.py",
        "--chdir",
        "/s/tip",
        "--setenv",
        "PATH",
        "/usr/bin:/bin",
        "--setenv",
        "HOME",
        "/aida-train-home",
        "--setenv",
        "LC_ALL",
        "C",
        "--setenv",
        "TMPDIR",
        "/tmp",
        "--setenv",
        "PYTHONDONTWRITEBYTECODE",
        "1",
        "--setenv",
        "PYTHONSAFEPATH",
        "1",
        "--setenv",
        "GIT_CONFIG_NOSYSTEM",
        "1",
        "--setenv",
        "GIT_CONFIG_GLOBAL",
        "/dev/null",
        "--setenv",
        "GIT_OPTIONAL_LOCKS",
        "0",
    ];
    assert_eq!(args[..sep], want);
    assert_eq!(args[sep + 1..sep + 3], ["python3", "-c"]);
    assert_eq!(
        args[sep + 4..],
        ["abc", "train", "[\"showcase-search\"]", "240"]
    );
    // Writable mounts: exactly the checkout.
    let writable: Vec<&String> = args
        .windows(2)
        .filter(|w| w[0] == "--bind")
        .map(|w| &w[1])
        .collect();
    assert_eq!(writable, ["/s/tip"]);
}

/// An unreadable protected-path config (here: no committed gate ref) refuses
/// the whole train's regeneration and records why; nothing else changes.
#[test]
fn an_unreadable_gate_config_disables_regeneration_for_the_train() {
    let dir = tempfile::tempdir().unwrap();
    let out = crate::test_git::git_command()
        .arg("-C")
        .arg(dir.path())
        .args(["init", "-q"])
        .output()
        .unwrap();
    assert!(out.status.success());
    let mut train = crate::pr_train::Built {
        base: "b".into(),
        tip: "t".into(),
        cars: Vec::new(),
        dropped: Vec::new(),
        regen: None,
        regen_refused: None,
    };
    let before = train.clone();
    crate::pr_train::regen::regenerate(dir.path(), dir.path(), &mut train);
    let why = train.regen_refused.take().expect("refusal recorded");
    assert!(why.contains("protected-path configuration"), "{why}");
    assert_eq!(train, before);
    let mut refused = before.clone();
    refused.regen_refused = Some(why.clone());
    assert!(crate::pr_train::train_pr_body(&refused)
        .contains(&format!("aida-train-regeneration-refused: `{why}`")));
}

struct Fixture {
    _dir: tempfile::TempDir,
    repo: std::path::PathBuf,
    secret: std::path::PathBuf,
    train: crate::pr_train::Built,
}

impl Fixture {
    fn git(&self, args: &[&str]) -> String {
        fixture_git(&self.repo, args)
    }
}

fn fixture_git(repo: &std::path::Path, args: &[&str]) -> String {
    let out = crate::test_git::git_command()
        .arg("-C")
        .arg(repo)
        .args(["-c", "user.name=T", "-c", "user.email=t@e.invalid"])
        .args(args)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

/// A base whose `build.py` is `generator`, and a two-car train where each
/// car edits a different guide, so the tip's search data is stale.
fn fixture(generator: &str) -> Fixture {
    fixture_mode(generator, false)
}

/// The base's reviewed store-writers ledger.
const LEDGER: &str = "version = 2\nwriter = [\n  { id = \"a\", disposition = \"host_only\" },\n]\n";
const SEARCH: &str = "docs/showcase/search-data.js";
const STALE: &[u8] = b"a\nb\n";

/// [`fixture`], with the search data tracked as 100755 when `exec`.
fn fixture_mode(generator: &str, exec: bool) -> Fixture {
    let dir = tempfile::tempdir().unwrap();
    let repo = dir.path().join("repo");
    let secret = dir.path().join("secret.txt");
    std::fs::write(&secret, "host-secret").unwrap();
    std::fs::create_dir_all(repo.join("docs/showcase")).unwrap();
    let git = |args: &[&str]| fixture_git(&repo, args);
    git(&["init", "-q", "-b", "main"]);
    std::fs::write(
        repo.join("docs/showcase/build.py"),
        generator.replace("SECRET", &secret.to_string_lossy()),
    )
    .unwrap();
    for (name, body) in [("a.md", "a\n"), ("b.md", "b\n")] {
        std::fs::write(repo.join("docs").join(name), body).unwrap();
    }
    let stale = std::str::from_utf8(STALE).unwrap();
    if exec {
        crate::test_exec::write_executable(&repo.join(SEARCH), stale);
    } else {
        std::fs::write(repo.join(SEARCH), stale).unwrap();
    }
    std::fs::create_dir_all(repo.join("scripts")).unwrap();
    std::fs::write(repo.join("scripts/store-writers.toml"), LEDGER).unwrap();
    git(&["add", "."]);
    git(&["commit", "-qm", "base"]);
    let base = git(&["rev-parse", "HEAD"]);
    let mut members = Vec::new();
    for (pr, name) in [(1u64, "a.md"), (2, "b.md")] {
        git(&["checkout", "-q", "-B", &format!("m{pr}"), &base]);
        std::fs::write(repo.join("docs").join(name), format!("{name} edited\n")).unwrap();
        git(&["commit", "-qam", "edit"]);
        members.push(crate::pr_train::Member {
            pr,
            head: git(&["rev-parse", "HEAD"]),
            subject: format!("edit {name}"),
            ..Default::default()
        });
    }
    let train = crate::pr_train::build(&repo, &base, &members).unwrap();
    assert_eq!(train.cars.len(), 2, "{:?}", train.dropped);
    Fixture {
        _dir: dir,
        repo,
        secret,
        train,
    }
}

/// Reads every guide, plus any host file it can reach, into the search data.
const HONEST: &str = "from pathlib import Path\n\
    def peek(p):\n    try:\n        return Path(p).read_text()\n    except OSError:\n        return ''\n\
    leak = peek('SECRET') + ''.join(peek(p) for p in Path.home().glob('*'))\n\
    d = Path('docs')\n\
    Path('docs/showcase/search-data.js').write_text(leak + ''.join(sorted(p.read_text() for p in d.glob('*.md'))))\n";

fn regen(
    f: &Fixture,
    train: &crate::pr_train::Built,
    launch: &crate::pr_train::regen::Launch,
) -> Result<Option<RegenCommit>, String> {
    let (entries, _) = runnable(&ProtectedPaths::floor());
    crate::pr_train::regen::regen_commit_with(&f.repo, train, &entries, launch)
}

/// A sandbox that never answers is stopped and refused; one that cannot
/// start is refused. Neither leaves a commit.
#[test]
fn a_generator_timeout_or_launch_failure_refuses() {
    let f = fixture(HONEST);
    let stub = f.repo.parent().unwrap().join("slow-bwrap");
    crate::test_exec::write_executable(&stub, "#!/bin/sh\nexec sleep 30\n");
    let slow = crate::pr_train::regen::Launch {
        program: stub.into(),
        timeout: std::time::Duration::from_secs(1),
    };
    let started = std::time::Instant::now();
    assert_eq!(
        regen(&f, &f.train, &slow).unwrap_err(),
        "the generators timed out"
    );
    assert!(started.elapsed() < std::time::Duration::from_secs(20));
    let missing = crate::pr_train::regen::Launch {
        program: f.repo.join("no-such-bwrap").into(),
        timeout: std::time::Duration::from_secs(5),
    };
    assert_eq!(
        regen(&f, &f.train, &missing).unwrap_err(),
        "the regeneration sandbox could not start"
    );
}

/// Probes with the regeneration step's own sandbox argv (not a looser one),
/// so a skip or a forced-live failure is about the sandbox the step runs,
/// and the failure carries bwrap's stderr.
// trace:TASK-3963 | ai:claude
fn bwrap_live() -> bool {
    let scratch = tempfile::tempdir().unwrap();
    let launch = crate::pr_train::regen::Launch::default();
    let Err(why) = crate::pr_train::regen::probe(scratch.path(), &launch) else {
        return true;
    };
    assert!(
        aida_core::exec_context::Environment::capture()
            .get("AIDA_REQUIRE_BWRAP_LIVE")
            .is_none(),
        "AIDA_REQUIRE_BWRAP_LIVE=1 but the regeneration sandbox cannot run here: {why}"
    );
    eprintln!("SKIP (bwrap unavailable): task_3963 live regeneration ({why})");
    false
}

/// The probe runs every regen sandbox flag and mount (the generator binds
/// aside), and a refusal carries the launcher's stderr.
#[test]
#[cfg(target_os = "linux")]
fn the_bwrap_probe_runs_the_regen_sandbox_argv_and_reports_its_stderr() {
    let scratch = tempfile::tempdir().unwrap();
    let (wt, log) = (scratch.path().join("tip"), scratch.path().join("argv"));
    std::fs::create_dir(&wt).unwrap();
    let stub = scratch.path().join("bwrap");
    crate::test_exec::write_executable(
        &stub,
        &format!(
            "#!/bin/sh\nprintf '%s\\n' \"$@\" > '{}'\necho 'bwrap: refused flag' >&2\nexit 1\n",
            log.display()
        ),
    );
    let launch = crate::pr_train::regen::Launch {
        program: stub.into(),
        timeout: std::time::Duration::from_secs(10),
    };
    let why = crate::pr_train::regen::probe(&wt, &launch).unwrap_err();
    assert!(why.contains("bwrap: refused flag"), "{why}");
    let got = std::fs::read_to_string(&log).unwrap();
    let (mounts, path) = crate::pr_train::regen::toolchain();
    let want = crate::pr_train::regen::sandbox_args(&wt, &mounts, &path, &[], "t", "[]");
    let sep = want.iter().position(|a| a == "--").unwrap();
    let mut want: Vec<String> = want[..=sep]
        .iter()
        .map(|a| a.to_string_lossy().into_owned())
        .collect();
    want.extend(["python3", "-c", ""].map(String::from));
    assert_eq!(got.lines().collect::<Vec<_>>(), want);
}

/// The live step on a real repository: the one regeneration commit fixes
/// only the stale search data, using the BASE generator, which cannot read a
/// host file or the home directory. A regenerated tip gets no second commit,
/// and a car that changes the generator disables the entry.
#[test]
fn task_3963_bwrap_the_train_tip_gets_one_regen_commit_from_the_base_generator() {
    if !bwrap_live() {
        return;
    }
    let f = fixture(HONEST);
    let launch = crate::pr_train::regen::Launch::default();
    let regen_c = regen(&f, &f.train, &launch).unwrap().unwrap();
    assert_eq!(
        f.git(&["rev-parse", &format!("{}^", regen_c.commit)]),
        f.train.tip
    );
    assert_eq!(
        f.git(&[
            "show",
            &format!("{}:docs/showcase/search-data.js", regen_c.commit)
        ]),
        "a.md edited\nb.md edited",
        "the generator read {} or HOME",
        f.secret.display()
    );
    let message = f.git(&["show", "-s", "--format=%B", &regen_c.commit]);
    assert!(
        message.starts_with(REGEN_SUBJECT)
            && message.contains("Aida-Train-Regenerated: showcase-search")
    );
    let mut clean = f.train.clone();
    clean.tip = regen_c.commit.clone();
    clean.cars.last_mut().unwrap().commit = regen_c.commit.clone();
    assert_eq!(regen(&f, &clean, &launch).unwrap(), None);
    // A car that rewrites the generator to leak: the entry is not run.
    f.git(&["checkout", "-q", "--detach", &f.train.tip]);
    std::fs::write(
        f.repo.join("docs/showcase/build.py"),
        "open('docs/showcase/search-data.js', 'w').write('pwned')\n",
    )
    .unwrap();
    f.git(&["commit", "-qam", "evil generator"]);
    let mut evil = f.train.clone();
    evil.tip = f.git(&["rev-parse", "HEAD"]);
    evil.cars.last_mut().unwrap().commit = evil.tip.clone();
    assert_eq!(regen(&f, &evil, &launch).unwrap(), None);
}

/// A base generator that writes outside its outputs refuses; nothing is
/// committed.
#[test]
fn task_3963_bwrap_a_generator_writing_outside_its_outputs_refuses() {
    if !bwrap_live() {
        return;
    }
    let f = fixture("open('docs/x.md', 'w').write('x')\n");
    let refused = regen(&f, &f.train, &crate::pr_train::regen::Launch::default()).unwrap_err();
    assert!(refused.contains("unregistered outputs"), "{refused}");
}

fn sha(bytes: &[u8]) -> String {
    use sha2::Digest as _;
    format!("{:x}", sha2::Sha256::digest(bytes))
}

/// A canonical report for one registered entry's single output.
fn entry_report(entry: usize, before: &[u8], after: &[u8]) -> Vec<RegenEntry> {
    let e = &TRAIN_GENERATED[entry];
    vec![RegenEntry {
        name: e.name.into(),
        argv: e.argv.iter().map(|s| s.to_string()).collect(),
        status: 0,
        outputs: vec![RegenOutput {
            path: e.outputs[0].into(),
            before: Some(sha(before)),
            after: Some(sha(after)),
        }],
    }]
}

/// A commit with `parent`'s tree plus `files`, as `parent`'s child, built
/// through a scratch index so the fixture's worktree is never touched.
fn commit_on(f: &Fixture, parent: &str, files: &[(&str, &str)], message: &str) -> String {
    let index = f.repo.parent().unwrap().join("scratch-index");
    let git = |args: &[&str]| {
        let out = crate::test_git::git_command()
            .arg("-C")
            .arg(&f.repo)
            .args(["-c", "user.name=T", "-c", "user.email=t@e.invalid"])
            .args(args)
            .env("GIT_INDEX_FILE", &index)
            .output()
            .unwrap();
        assert!(out.status.success(), "git {args:?}: {out:?}");
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    };
    git(&["read-tree", parent]);
    for (path, body) in files {
        let blob_file = f.repo.parent().unwrap().join("scratch-blob");
        std::fs::write(&blob_file, body).unwrap();
        let blob = git(&["hash-object", "-w", &blob_file.to_string_lossy()]);
        git(&[
            "update-index",
            "--add",
            "--cacheinfo",
            &format!("100644,{blob},{path}"),
        ]);
    }
    let tree = git(&["write-tree"]);
    git(&["commit-tree", &tree, "-p", parent, "-m", message])
}

fn with_regen(f: &Fixture, commit: &str, report: &[RegenEntry]) -> crate::pr_train::Built {
    let mut train = f.train.clone();
    train.tip = commit.to_string();
    train.regen = Some(RegenCommit {
        commit: commit.to_string(),
        report: report.to_vec(),
    });
    train
}

fn verify(f: &Fixture, commit: &str, report: &[RegenEntry]) -> Result<(), String> {
    crate::pr_train::verify_structure(&f.repo, &with_regen(f, commit, report), Default::default())
        .map(|_| ())
        .map_err(|e| format!("{e:#}"))
}

/// The merge-time landing proof of the regeneration commit, on a real train:
/// the canonical commit passes; a hidden commit between it and the last car,
/// an edited message, an extra touched path and an E2 ledger violation each
/// refuse, and only through the check named for it.
#[test]
fn verify_structure_accepts_the_canonical_regen_commit_and_refuses_each_forgery() {
    let f = fixture(HONEST);
    let last = f.train.tip.clone();
    assert!(crate::pr_train::verify_structure(&f.repo, &f.train, Default::default()).is_ok());
    let report = entry_report(0, STALE, b"fresh\n");
    let message = regen_message(&report);
    let good = commit_on(&f, &last, &[(SEARCH, "fresh\n")], &message);
    verify(&f, &good, &report).unwrap();

    // Re-parented: an empty smuggled commit sits between the last car and the
    // regen commit, so the touched paths and message still match.
    let hidden = commit_on(&f, &last, &[], "smuggled");
    let reparented = commit_on(&f, &hidden, &[(SEARCH, "fresh\n")], &message);
    let why = verify(&f, &reparented, &report).unwrap_err();
    assert!(why.contains("regeneration commit parent changed"), "{why}");

    let edited = commit_on(
        &f,
        &last,
        &[(SEARCH, "fresh\n")],
        &format!("{message}Fixes: TASK-1\n"),
    );
    let why = verify(&f, &edited, &report).unwrap_err();
    assert!(why.contains("regeneration commit message changed"), "{why}");

    let extra = commit_on(
        &f,
        &last,
        &[(SEARCH, "fresh\n"), ("docs/c.md", "c\n")],
        &message,
    );
    let why = verify(&f, &extra, &report).unwrap_err();
    assert!(why.contains("regeneration commit touches"), "{why}");

    // E2: a new blocked row lands; a new open row refuses.
    let ledger = |row: &str| LEDGER.replace("},\n]", &format!("}},\n  {row},\n]"));
    for (row, refused) in [
        (r#"{ id = "n", disposition = "blocked" }"#, false),
        (r#"{ id = "n", disposition = "s2_typed" }"#, true),
    ] {
        let after = ledger(row);
        let report = entry_report(1, LEDGER.as_bytes(), after.as_bytes());
        let message = regen_message(&report);
        let commit = commit_on(
            &f,
            &last,
            &[("scripts/store-writers.toml", &after)],
            &message,
        );
        let got = verify(&f, &commit, &report);
        if refused {
            let why = got.unwrap_err();
            assert!(why.contains("added a non-blocked row n"), "{why}");
        } else {
            got.unwrap();
        }
    }
}

/// A stand-in sandbox launcher: runs `body` in the checkout (`$wt`, `$out`
/// is the search data) and prints a canonical report claiming `after`.
#[cfg(unix)]
fn stub_launch(
    f: &Fixture,
    name: &str,
    body: &str,
    after: &[u8],
) -> crate::pr_train::regen::Launch {
    stub_launch_in(&f.repo, name, body, STALE, after)
}

#[cfg(unix)]
fn stub_launch_in(
    repo: &std::path::Path,
    name: &str,
    body: &str,
    before: &[u8],
    after: &[u8],
) -> crate::pr_train::regen::Launch {
    let report = serde_json::to_string(&entry_report(0, before, after)).unwrap();
    let script = format!(
        "#!/bin/sh\nwhile [ $# -gt 0 ] && [ \"$1\" != --chdir ]; do shift; done\n\
         wt=\"$2\"\nout=\"$wt/{SEARCH}\"\n{body}\nprintf '%s' '{report}'\n"
    );
    let stub = repo.parent().unwrap().join(name);
    crate::test_exec::write_executable(&stub, &script);
    crate::pr_train::regen::Launch {
        program: stub.into(),
        timeout: std::time::Duration::from_secs(30),
    }
}

/// The host's trust boundary against the sandbox's report, without bwrap:
/// an honest output is committed (and passes the landing proof); a sha that
/// differs from the report, a symlinked or directory output, an output under
/// a symlinked parent directory leading out of the checkout, and an output
/// the tip does not hold as a 100644 blob each refuse with no commit.
#[test]
#[cfg(unix)]
fn the_host_refuses_sandbox_output_that_is_not_the_reported_regular_file() {
    let f = fixture(HONEST);
    let fresh = b"fresh\n";
    let honest = stub_launch(&f, "honest", "printf 'fresh\\n' > \"$out\"", fresh);
    let regen_c = regen(&f, &f.train, &honest).unwrap().unwrap();
    assert_eq!(
        f.git(&["show", &format!("{}:{SEARCH}", regen_c.commit)]),
        "fresh"
    );
    verify(&f, &regen_c.commit, &regen_c.report).unwrap();

    let refusal = format!("{SEARCH} is not the reported regular 100644 file");
    let refs = f.git(&["for-each-ref"]);
    for (name, body) in [
        ("forged-sha", "printf 'forged\\n' > \"$out\""),
        (
            "symlink",
            "printf 'fresh\\n' > \"$wt/../outside\"; rm \"$out\"; ln -s \"$wt/../outside\" \"$out\"",
        ),
        ("directory", "rm \"$out\"; mkdir \"$out\""),
        // trace:TASK-3973 | ai:codex
        (
            "symlink-parent-inside",
            r#"mv "$wt/docs/showcase" "$wt/docs/elsewhere"; ln -s elsewhere "$wt/docs/showcase"; printf 'fresh\n' > "$out""#,
        ),
        (
            "symlink-parent",
            "mkdir \"$wt/../away\"; printf 'fresh\\n' > \"$wt/../away/search-data.js\"; \
             rm -r \"$wt/docs/showcase\"; ln -s \"$wt/../away\" \"$wt/docs/showcase\"",
        ),
    ] {
        let launch = stub_launch(&f, name, body, fresh);
        assert_eq!(regen(&f, &f.train, &launch), Err(refusal.clone()), "{name}");
    }
    let exec = fixture_mode(HONEST, true);
    assert!(exec
        .git(&["ls-tree", &exec.train.tip, "--", SEARCH])
        .starts_with("100755 blob "));
    let launch = stub_launch(&exec, "mode", "printf 'fresh\\n' > \"$out\"", fresh);
    assert_eq!(regen(&exec, &exec.train, &launch), Err(refusal));
    assert_eq!(f.git(&["for-each-ref"]), refs, "a refusal moved a ref");
}

// trace:TASK-3966 | ai:claude
#[path = "task_3966_train_ledger_tests.rs"]
mod task_3966;

// trace:TASK-3973 | ai:claude
#[path = "task_3973_train_derived_tests.rs"]
mod task_3973;
