// BUG-1520: `aida list --fields` behaved three different ways across the three
// output formats — applied+validated on human and TOON, silently ignored with
// exit code 0 on json, which is the one surface machine consumers read. And the
// json projection spelled the type key `req_type` while `--fields`, the human
// header and the TOON header all spell it `type`, so a consumer asking for the
// documented field and reading the documented key missed twice over.
//
// The test drives all THREE formats for both a bogus field and a valid
// narrowing, so a future format cannot be added that skips the check —
// criterion 4 exists because the defect was a format branch that forgot one.
// Binary-driving e2e, sharing the Linux-only gate the sibling real-CLI suites
// use (see bug_1289_format_json.rs, the same family on different verbs).
// trace:BUG-1520 | ai:claude
#![cfg(target_os = "linux")]

#[path = "support/test_git.rs"]
mod test_git;

use std::path::Path;
use std::process::{Command, Output};

const FORMATS: [&str; 3] = ["human", "toon", "json"];

fn aida(repo: &Path, home: &Path, args: &[&str]) -> Output {
    aida_with(repo, home, args, &[])
}

fn aida_with(repo: &Path, home: &Path, args: &[&str], envs: &[(&str, &str)]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_aida"))
        .current_dir(repo)
        .envs(envs.iter().copied())
        .env("HOME", home)
        .env("AIDA_TELEMETRY", "0")
        .env("AIDA_SESSION_ROLE", "advisor")
        .env_remove("AIDA_AGENT_OUTPUT")
        .env_remove("AIDA_OUTPUT_FORMAT")
        .args(args)
        .output()
        .expect("run aida")
}

fn git(repo: &Path, args: &[&str]) {
    assert!(test_git::git_command()
        .current_dir(repo)
        .args(args)
        .status()
        .expect("run git")
        .success());
}

fn init_repo() -> (tempfile::TempDir, std::path::PathBuf, std::path::PathBuf) {
    let tmp = tempfile::tempdir().expect("tempdir");
    let base = tmp.path().canonicalize().expect("canonical tempdir");
    let repo = base.join("repo");
    let home = base.join("home");
    std::fs::create_dir_all(&repo).unwrap();
    std::fs::create_dir_all(&home).unwrap();
    git(&repo, &["init", "-q", "-b", "main"]);
    // trace:BUG-2017 | ai:codex — explicit positive global-ID fixture.
    test_git::enroll_synthetic_home(&repo);
    git(&repo, &["config", "user.email", "test@example.com"]);
    git(&repo, &["config", "user.name", "BUG-1520 Test"]);
    git(&repo, &["commit", "-q", "--allow-empty", "-m", "init"]);
    let init = aida(
        &repo,
        &home,
        &[
            "init",
            "--no-skills",
            "--no-hooks",
            "--no-agent-config",
            "--no-roles",
        ],
    );
    assert!(
        init.status.success(),
        "init: {}",
        String::from_utf8_lossy(&init.stderr)
    );
    let add = aida(
        &repo,
        &home,
        &[
            "add",
            "--title",
            "BUG-1520 fixture",
            "--type",
            "task",
            "--status",
            "approved",
        ],
    );
    assert!(
        add.status.success(),
        "add: {}",
        String::from_utf8_lossy(&add.stderr)
    );
    (tmp, repo, home)
}

/// Criterion 1: a bogus `--fields` entry is refused on EVERY format. Before the
/// fix, json returned full rows with exit code 0 — the silent case.
// trace:BUG-1520 | ai:claude
#[test]
fn bogus_field_is_refused_on_every_format() {
    let (_tmp, repo, home) = init_repo();
    for format in FORMATS {
        let out = aida(
            &repo,
            &home,
            &["list", "--fields", "id,zzz", "--format", format],
        );
        assert!(
            !out.status.success(),
            "`--format {format}` accepted a bogus --fields entry (exit {:?})\n\
             --- stdout ---\n{}\n--- stderr ---\n{}",
            out.status.code(),
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr),
        );
        // The message must NAME the offending entry and the valid set, on
        // whichever channel that format uses (human: stderr, agent: stdout).
        let combined = format!(
            "{}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(
            combined.contains("zzz") && combined.contains("valid fields"),
            "`--format {format}` refused without naming the entry and the valid set: {combined}"
        );
    }
}

/// Criterion 2: a valid `--fields` NARROWS every format, json included.
// trace:BUG-1520 | ai:claude
#[test]
fn valid_fields_narrow_every_format() {
    let (_tmp, repo, home) = init_repo();
    for format in FORMATS {
        let out = aida(
            &repo,
            &home,
            &["list", "--fields", "id,status", "--format", format],
        );
        assert!(
            out.status.success(),
            "`--format {format}` rejected a valid --fields: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        let stdout = String::from_utf8_lossy(&out.stdout);
        // `title` is in every format's default projection and in none of the
        // narrowed ones, so its ABSENCE is what proves narrowing happened.
        // Asserting only that id/status are present would pass on an ignored
        // flag, which is exactly the bug.
        assert!(
            !stdout.contains("BUG-1520 fixture"),
            "`--format {format}` ignored --fields — the title is still present:\n{stdout}"
        );
    }
}

/// Criterion 3: the json rows carry BOTH `req_type` and `type`, with the same
/// value. A rename would silently break any consumer written against
/// `req_type`, which is the failure STORY-1352's monitor contract exists to
/// prevent — so this asserts retention, not replacement.
// trace:BUG-1520 | ai:claude
#[test]
fn json_rows_carry_both_type_spellings() {
    let (_tmp, repo, home) = init_repo();

    let full = aida(&repo, &home, &["list", "--format", "json"]);
    assert!(full.status.success());
    let rows: serde_json::Value = serde_json::from_slice(&full.stdout).expect("parseable json");
    let row = rows
        .as_array()
        .and_then(|a| a.first())
        .expect("at least one row");
    let full_req_type = row
        .get("req_type")
        .and_then(|v| v.as_str())
        .unwrap_or_else(|| panic!("req_type must be RETAINED, not renamed: {row}"))
        .to_string();
    assert_eq!(
        row.get("type").and_then(|v| v.as_str()),
        Some(full_req_type.as_str()),
        "`type` — the name --fields and both other headers use — must be present \
         and carry the SAME value as req_type: {row}"
    );

    // And the narrowed projection keeps both, so a narrowed row's keys stay a
    // subset of the full row's rather than a different vocabulary.
    let narrowed = aida(
        &repo,
        &home,
        &["list", "--fields", "id,type", "--format", "json"],
    );
    assert!(narrowed.status.success());
    let rows: serde_json::Value =
        serde_json::from_slice(&narrowed.stdout).expect("parseable narrowed json");
    let row = rows
        .as_array()
        .and_then(|a| a.first())
        .expect("at least one narrowed row");
    // The load-bearing assertion: a narrowed row reuses the FULL row's values.
    // Rendering through TOON's display tokens would lowercase this only when
    // narrowed, so `--fields` would silently change data — a sharper version of
    // the defect being fixed.
    assert_eq!(
        row.get("req_type").and_then(|v| v.as_str()),
        Some(full_req_type.as_str()),
        "narrowing must not change the value: {row}"
    );
    assert_eq!(
        row.get("type").and_then(|v| v.as_str()),
        Some(full_req_type.as_str()),
        "both spellings survive narrowing: {row}"
    );
    assert!(
        row.get("title").is_none(),
        "the narrowed row must not carry unrequested keys: {row}"
    );
}

/// TASK-2239 (swept in TASK-2238): the full JSON row has no `opened` key, so a
/// narrowed `--fields opened` (or its `created_at` alias) is emitted only
/// through the shared cell fallback. Pin it so a change to that fallback
/// cannot silently drop the field.
// trace:TASK-2238 | ai:claude
#[test]
fn narrowed_json_emits_opened_for_the_field_and_its_alias() {
    let (_tmp, repo, home) = init_repo();
    for fields in ["id,opened", "id created_at"] {
        let out = aida(
            &repo,
            &home,
            &["list", "--fields", fields, "--format", "json"],
        );
        assert!(
            out.status.success(),
            "{fields}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        let rows: serde_json::Value =
            serde_json::from_slice(&out.stdout).expect("parseable narrowed json");
        let row = rows
            .as_array()
            .and_then(|a| a.first())
            .expect("at least one narrowed row");
        let opened = row
            .get("opened")
            .and_then(|v| v.as_str())
            .unwrap_or_else(|| panic!("{fields}: no `opened` key: {row}"));
        assert!(!opened.trim().is_empty(), "{fields}: empty opened: {row}");
        assert!(row.get("spec_id").is_some(), "{fields}: {row}");
        assert!(
            row.get("created_at").is_none(),
            "{fields}: alias leaked: {row}"
        );
    }
}

/// Both edge directions count, including an edge stored on both endpoints.
// trace:STORY-3962 | ai:codex
#[test]
fn parent_field_lists_every_parent_in_every_format() {
    let (_tmp, repo, home) = init_repo();
    let run = |args: &[&str]| {
        let out = aida(&repo, &home, args);
        let err = String::from_utf8_lossy(&out.stderr);
        assert!(out.status.success(), "{args:?}: {err}");
        String::from_utf8(out.stdout).unwrap()
    };
    let rows = |verb: &[&str]| -> Vec<serde_json::Value> {
        let args = [verb, &["--fields", "id,title,parent", "--format", "json"]].concat();
        serde_json::from_str(&run(&args)).expect("parseable JSON")
    };
    let id_of = |title: &str| {
        let row = rows(&["list"])
            .into_iter()
            .find(|r| r["title"] == title)
            .unwrap();
        row["spec_id"].as_str().unwrap().to_string()
    };
    for title in ["parent one fixture", "parent two fixture"] {
        run(&["add", "--title", title, "--type", "epic"]);
    }
    let (one, two, child) = (
        id_of("parent one fixture"),
        id_of("parent two fixture"),
        id_of("BUG-1520 fixture"),
    );
    run(&["rel", "add", &child, &one, "--type", "child", "-b"]);
    run(&["rel", "add", &two, &child, "--type", "parent"]);

    // Search JSON ignores a list without `parent`, also one it does not know.
    let plain = ["search", "fixture", "--format", "json"];
    let other = [&plain[..], &["--fields", "id,unknown_column"]].concat();
    assert_eq!(run(&other), run(&plain));

    let mut want = vec![one.clone(), two.clone()];
    want.sort();
    let cell = want.join(" ");
    for verb in [&["list"][..], &["search", "fixture"]] {
        let args = [verb, &["--format", "json"]].concat();
        let default: Vec<serde_json::Value> = serde_json::from_str(&run(&args)).unwrap();
        assert!(default.iter().all(|row| row.get("parent").is_none()));
        let json = rows(verb);
        assert_eq!(json.len(), 3, "{verb:?}: {json:?}");
        for row in json {
            let expected = if row["spec_id"] == child.as_str() {
                serde_json::json!(want)
            } else {
                serde_json::json!([])
            };
            assert_eq!(row["parent"], expected, "{verb:?}: {row}");
        }
        for format in ["human", "toon"] {
            let args = [verb, &["--fields", "id,parent", "--format", format]].concat();
            let text = run(&args);
            assert!(text.contains(&cell), "{args:?}: {text}");
        }
    }

    // Both epics claim one agreed ID: two parents still, named as their rows are.
    let store = repo.join(".aida-store");
    let path = store.join(format!("objects/EPIC/000/{two}.yaml"));
    let body = std::fs::read_to_string(&path).unwrap();
    let (old, new) = (format!("agreed_id: {two}"), format!("agreed_id: {one}"));
    assert!(body.contains(&old), "{body}");
    std::fs::write(&path, body.replace(&old, &new)).unwrap();
    git(&store, &["commit", "-qam", "collide"]);
    run(&["cache", "rebuild"]);
    let same = format!("\"spec_id\": \"{one}\"");
    assert_eq!(run(&plain).matches(&same).count(), 2, "search as before");
    for verb in [&["list"][..], &["search", "fixture"]] {
        let json = rows(verb);
        let named = |id: &str| json.iter().find(|row| row["spec_id"] == id);
        assert_eq!(named(&child).unwrap()["parent"], serde_json::json!(want));
        assert!(
            want.iter().all(|id| named(id).is_some()),
            "{verb:?}: {json:?}"
        );
    }
}

// trace:BUG-3063 | ai:codex
#[test]
fn bug_3063_list_warns_once_and_recovers() {
    let (_tmp, repo, home) = init_repo();
    let store = repo.join(".aida-store");
    let backend = aida_core::CachedGitBackend::open(
        &store,
        &aida_core::CachedGitBackend::default_cache_path(&store),
    )
    .unwrap();
    let files = aida_core::object_store::list_objects(&store.join("objects")).unwrap();
    // The store also holds META specs, which `aida list` does not show.
    let task = files.iter().find(|(id, _)| id.starts_with("TASK-"));
    let (id, path) = task.unwrap();
    let saved = std::fs::read(path).unwrap();
    // A repair at the same HEAD refreshes like a redo change: a non-terminal
    // reader hands it to the detached worker unless spawning is off.
    let list = || {
        let args = ["list", "--format", "json"];
        aida_with(&repo, &home, &args, &[("AIDA_CACHE_NO_DETACH", "1")])
    };
    let before = list();
    std::fs::write(path, b"[").unwrap();
    backend.rebuild_cache().unwrap();
    let missing = list();
    assert!(missing.status.success());
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(&missing.stdout).unwrap(),
        serde_json::json!([])
    );
    let warning = format!("Warning: 1 spec file can not be read and is missing here: {id}");
    let stderr = String::from_utf8_lossy(&missing.stderr);
    assert_eq!(stderr.matches(&warning).count(), 1, "{stderr}");
    std::fs::write(path, saved).unwrap();
    let repaired = list();
    assert!(repaired.status.success());
    assert_eq!(repaired.stdout, before.stdout);
    assert!(!String::from_utf8_lossy(&repaired.stderr).contains(&warning));

    for name in ["BUG-1", "BUG-2", "BUG-3", "BUG-4"] {
        let file = aida_core::object_store::object_path(&store.join("objects"), name).unwrap();
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::write(file, b"[").unwrap();
    }
    backend.rebuild_cache().unwrap();
    let plural = list();
    assert_eq!(plural.stdout, before.stdout);
    let stderr = String::from_utf8_lossy(&plural.stderr);
    let line = stderr
        .lines()
        .find(|s| s.starts_with("Warning: 4 spec files can not be read and are missing here: "))
        .unwrap();
    assert_eq!(line.matches("BUG-").count(), 3);
    assert!(line.ends_with(" and 1 more"));
}

/// A stored file name reaches the warning escaped: no terminal control byte.
// trace:BUG-3063 | ai:claude
#[test]
fn bug_3063_warning_escapes_control_characters() {
    let (_tmp, repo, home) = init_repo();
    let store = repo.join(".aida-store");
    let backend = aida_core::CachedGitBackend::open(
        &store,
        &aida_core::CachedGitBackend::default_cache_path(&store),
    )
    .unwrap();
    let file = store.join("objects/BUG/000/BUG-\u{1b}[2J.yaml");
    std::fs::create_dir_all(file.parent().unwrap()).unwrap();
    std::fs::write(&file, b"[").unwrap();
    backend.rebuild_cache().unwrap();
    // Only the warm list's own stderr is inspected, not the rebuild's notes.
    let warm = aida(&repo, &home, &["list", "--format", "json"]);
    assert!(warm.status.success());
    assert!(!warm.stderr.contains(&0x1b), "{:?}", warm.stderr);
    let stderr = String::from_utf8_lossy(&warm.stderr);
    assert!(
        stderr.contains("can not be read and is missing here: BUG-\\u{1b}[2J"),
        "{stderr}"
    );
}
