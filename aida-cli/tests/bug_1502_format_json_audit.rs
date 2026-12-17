// End-to-end conformance for the global JSON pin and its checked-in command
// audit. These tests drive the real binary, because dispatch gaps are the
// defect class unit render tests repeatedly missed.
// trace:BUG-1502 | ai:codex
#![cfg(target_os = "linux")]

#[path = "support/test_git.rs"]
mod test_git;

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::process::{Command, Output};

// STORY-1473 / ADR-66: env roles confer no authority; the builder rides a
// validated advisor seat grant for the advisor-gated setup steps.
mod support;

/// Build a real-binary command that is incapable of escaping its fixture.
///
/// Review reproductions often run with live AIDA coordination variables in
/// the parent shell. Cwd isolation alone is too easy to omit when translating
/// this helper into an ad-hoc command, so after init every child is also pinned
/// to the fixture's canonical store. Root/drive and git overrides are removed
/// before either resolver can observe them.
// trace:BUG-1588 | ai:codex
fn aida_command(repo: &Path, home: &Path) -> Command {
    aida_command_with_inherited(repo, home, &[])
}

fn aida_command_with_inherited(repo: &Path, home: &Path, inherited: &[(&str, &Path)]) -> Command {
    assert!(
        repo.join(".git").exists(),
        "fixture repo must be a git checkout"
    );
    let mut command = Command::new(env!("CARGO_BIN_EXE_aida"));
    // Restrict only the child, including its independent intake Git repository.
    // trace:STORY-2493 | ai:codex
    use std::os::unix::process::CommandExt;
    unsafe {
        command.pre_exec(|| {
            libc::umask(0o077);
            Ok(())
        });
    }
    command
        .current_dir(repo)
        .env("HOME", home)
        .env("AIDA_TELEMETRY", "0")
        .env("AIDA_SESSION_ROLE", "advisor");
    // ADR-66: the role env is only a hint; advisor-gated setup writes ride a
    // validated seat grant. trace:STORY-1473 | ai:claude
    if let Some(grant) = support::ensure_seat(home, repo, "advisor", &[]) {
        command.env("AIDA_SESSION_GRANT", grant);
    }
    for (name, value) in inherited {
        command.env(name, value);
    }
    for name in [
        "AIDA_STORE",
        "AIDA_PROJECT_ROOT",
        "AIDA_DRIVE_ROOT",
        "GIT_DIR",
        "GIT_WORK_TREE",
    ] {
        command.env_remove(name);
    }
    let fixture_store = repo.join(".aida-store");
    if fixture_store.join("objects").is_dir() {
        command.env("AIDA_STORE", fixture_store);
    }
    command
}

fn aida(repo: &Path, home: &Path, args: &[&str]) -> Output {
    aida_command(repo, home)
        .args(args)
        .output()
        .expect("run aida")
}

fn git(repo: &Path, args: &[&str]) {
    let status = test_git::git_command()
        .current_dir(repo)
        .args(args)
        .status()
        .expect("run git");
    assert!(status.success(), "git {args:?}");
}

fn fixture() -> (
    tempfile::TempDir,
    std::path::PathBuf,
    std::path::PathBuf,
    String,
) {
    let tmp = tempfile::tempdir().unwrap();
    let repo = tmp.path().join("repo");
    let home = tmp.path().join("home");
    std::fs::create_dir_all(&repo).unwrap();
    std::fs::create_dir_all(&home).unwrap();
    git(&repo, &["init", "-q", "-b", "main"]);
    // trace:BUG-2017 | ai:codex — explicit positive global-ID fixture.
    test_git::enroll_synthetic_home(&repo);
    git(&repo, &["config", "user.email", "test@example.com"]);
    git(&repo, &["config", "user.name", "BUG-1502 Test"]);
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
        "fixture init status={}\nstdout:\n{}\nstderr:\n{}",
        init.status,
        String::from_utf8_lossy(&init.stdout),
        String::from_utf8_lossy(&init.stderr)
    );
    std::fs::write(
        tmp.path().join(".aida-workspace"),
        "name = \"fixture\"\nstore_path = \"repo/.aida-store\"\n\n[[repos]]\npath = \"repo\"\nname = \"fixture-repo\"\n",
    )
    .unwrap();

    let description =
        "quote: \"hello\"\nbackslash: C:\\\\tmp\\file\nblank follows\n\nUnicode: café 東京 🧭";
    let description_path = tmp.path().join("description.txt");
    std::fs::write(&description_path, description).unwrap();
    let add = aida(
        &repo,
        &home,
        &[
            "add",
            "--title",
            "format json fixture",
            "--type",
            "task",
            "--status",
            "approved",
            "--description-from-file",
            description_path.to_str().unwrap(),
            "--queue",
        ],
    );
    assert!(
        add.status.success(),
        "{}",
        String::from_utf8_lossy(&add.stderr)
    );
    let stdout = String::from_utf8_lossy(&add.stdout);
    let spec = stdout
        .split(|c: char| !c.is_ascii_alphanumeric() && c != '-')
        .find(|token| token.starts_with("TASK-") && token[5..].chars().all(|c| c.is_ascii_digit()))
        .unwrap()
        .to_string();

    let edit = aida(
        &repo,
        &home,
        &[
            "edit",
            &spec,
            "--implementation-summary",
            "implemented fixture",
            "--risk-notes",
            "residual fixture risk",
            "--test-coverage-notes",
            "fixture coverage",
            "--mode",
            "drive",
            "--origin",
            "fixture-repo/component",
            "--add-ref",
            "github:owner/repo#42",
        ],
    );
    assert!(
        edit.status.success(),
        "stdout={}\nstderr={}",
        String::from_utf8_lossy(&edit.stdout),
        String::from_utf8_lossy(&edit.stderr)
    );
    let assign = aida(&repo, &home, &["assign", &spec, "--to", "review-fixture"]);
    assert!(
        assign.status.success(),
        "{}",
        String::from_utf8_lossy(&assign.stderr)
    );
    let done = aida(
        &repo,
        &home,
        &[
            "queue",
            "done",
            &spec,
            "--interface-cli",
            "fixture command changed",
        ],
    );
    assert!(
        done.status.success(),
        "{}",
        String::from_utf8_lossy(&done.stderr)
    );
    (tmp, repo, home, spec)
}

fn json(out: &Output, label: &str) -> serde_json::Value {
    assert!(
        out.status.success(),
        "{label}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    serde_json::from_slice(&out.stdout).unwrap_or_else(|error| {
        panic!("{label}: {error}\n{}", String::from_utf8_lossy(&out.stdout))
    })
}

// trace:TASK-2705 | ai:codex
fn audit_json(out: &Output, path: &str) -> serde_json::Value {
    // trace:BUG-2967 | ai:codex
    if path == "aida vendor check" {
        assert_eq!(out.status.code(), Some(10));
        let answer: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
        assert_eq!(answer["can_run"], false);
        assert!(answer["reason"].is_string());
        return answer;
    }
    if path != "aida config permissions probe" {
        return json(out, path);
    }
    assert!(!out.status.success(), "unsupported vendor must refuse");
    let value: serde_json::Value =
        serde_json::from_slice(&out.stdout).expect("closed probe refusal must emit a JSON report");
    assert_eq!(value["status"], "unsupported");
    assert_eq!(value["ordinary_launch_supported"], false);
    assert_eq!(value["aida_containment_applied"], false);
    value
}

fn normalize_volatile(mut value: serde_json::Value) -> serde_json::Value {
    // Separate process invocations can cross a one-second boundary while
    // reporting the same session. The contract is the field/schema and all
    // stable values, not equality of a live elapsed-time sample.
    // trace:BUG-1692 | ai:codex
    // History can switch from a git walk to its warmed cache between these
    // invocations; source and index_tip describe that provenance, not the
    // history answer, so keep comparing count and every event field below.
    if let Some(object) = value.as_object_mut() {
        object.remove("idle_secs");
        object.remove("source");
        object.remove("index_tip");
    }
    value
}

#[test]
fn history_json_comparison_ignores_cache_provenance_only() {
    let walked = serde_json::json!({
        "source": "git-walk",
        "index_tip": null,
        "count": 1,
        "events": [{"id": "event-1", "kind": "spec.created"}],
    });
    let cached = serde_json::json!({
        "source": "history-cache",
        "index_tip": "abc123",
        "count": 1,
        "events": [{"id": "event-1", "kind": "spec.created"}],
    });

    assert_eq!(
        normalize_volatile(walked.clone()),
        normalize_volatile(cached.clone())
    );

    let mut different_count = cached.clone();
    different_count["count"] = serde_json::json!(2);
    assert_ne!(
        normalize_volatile(walked.clone()),
        normalize_volatile(different_count)
    );

    let mut different_event = cached;
    different_event["events"][0]["kind"] = serde_json::json!("spec.updated");
    assert_ne!(
        normalize_volatile(walked),
        normalize_volatile(different_event)
    );
}

#[test]
fn real_binary_fixture_cannot_write_an_inherited_caller_store() {
    let (_tmp, repo, home, _spec) = fixture();
    let decoy = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(decoy.path().join("objects")).unwrap();

    // Model a reviewer shell carrying live-store/root anchors. The helper's
    // boundary must replace/remove them before the child starts.
    let output = aida_command_with_inherited(
        &repo,
        &home,
        &[
            ("AIDA_STORE", decoy.path()),
            ("AIDA_PROJECT_ROOT", decoy.path()),
            ("AIDA_DRIVE_ROOT", decoy.path()),
        ],
    )
    .args([
        "add",
        "--title",
        "BUG-1588 isolation sentinel",
        "--type",
        "task",
        "--status",
        "approved",
    ])
    .output()
    .expect("run isolated aida add");
    assert!(
        output.status.success(),
        "stdout={}\nstderr={}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );

    let fixture_objects = repo.join(".aida-store/objects");
    assert!(tree_contains(
        &fixture_objects,
        "BUG-1588 isolation sentinel"
    ));
    assert!(
        !tree_contains(&decoy.path().join("objects"), "BUG-1588 isolation sentinel"),
        "fixture command escaped into the caller store"
    );
}

fn tree_contains(root: &Path, needle: &str) -> bool {
    let Ok(entries) = std::fs::read_dir(root) else {
        return false;
    };
    entries.flatten().any(|entry| {
        let path = entry.path();
        if path.is_dir() {
            tree_contains(&path, needle)
        } else {
            std::fs::read_to_string(path).is_ok_and(|body| body.contains(needle))
        }
    })
}

#[test]
fn show_format_json_round_trips_description_and_matches_json_flag() {
    let (_tmp, repo, home, spec) = fixture();
    let via_format = aida(
        &repo,
        &home,
        &["show", &spec, "--no-git", "--format", "json"],
    );
    let via_flag = aida(&repo, &home, &["show", &spec, "--no-git", "--json"]);
    let format_value = json(&via_format, "show --format json");
    let flag_value = json(&via_flag, "show --json");
    assert_eq!(format_value, flag_value);
    assert_eq!(
        format_value["description"],
        "quote: \"hello\"\nbackslash: C:\\\\tmp\\file\nblank follows\n\nUnicode: café 東京 🧭"
    );
    assert!(format_value["git_linkage"].is_null());
    assert!(format_value["opened"].is_string());
    assert!(format_value["modified"].is_string());
    assert_eq!(format_value["assignee"], "review-fixture");
    assert_eq!(format_value["origin"]["repo"], "fixture-repo");
    assert_eq!(format_value["origin"]["component"], "component");
    assert_eq!(format_value["external_refs"][0], "github:owner/repo#42");
    assert_eq!(
        format_value["implementation_summary"],
        "implemented fixture"
    );
    assert_eq!(format_value["risk_notes"], "residual fixture risk");
    assert_eq!(format_value["test_coverage_notes"], "fixture coverage");
    assert_eq!(format_value["execution_mode"], "drive");
    assert_eq!(
        format_value["interface_changes"]["cli"][0],
        "fixture command changed"
    );
    assert_eq!(format_value["queue_membership"][0]["role"], "general");
    assert_eq!(format_value["queue_membership"][0]["position"], 1);
}

#[test]
fn show_json_uses_type_aware_status_display_and_preserves_stored_status() {
    let (_tmp, repo, home, _task_spec) = fixture();
    let add = aida(
        &repo,
        &home,
        &[
            "add",
            "--title",
            "status display fixture",
            "--type",
            "decision",
            "--status",
            "approved",
        ],
    );
    assert!(
        add.status.success(),
        "stdout={}\nstderr={}",
        String::from_utf8_lossy(&add.stdout),
        String::from_utf8_lossy(&add.stderr)
    );
    let spec = String::from_utf8_lossy(&add.stdout)
        .split(|c: char| !c.is_ascii_alphanumeric() && c != '-')
        .find(|token| token.starts_with("ADR-") && token[4..].chars().all(|c| c.is_ascii_digit()))
        .unwrap()
        .to_string();
    let value = json(
        &aida(
            &repo,
            &home,
            &["show", &spec, "--no-git", "--format", "json"],
        ),
        "decision show --format json",
    );
    assert_eq!(value["status"], "Accepted");
    assert_eq!(value["stored_status"], "Approved");
}

#[test]
fn show_json_includes_git_linkage_unless_suppressed() {
    let (_tmp, repo, home, spec) = fixture();
    std::fs::write(
        repo.join("trace.rs"),
        format!("// trace:{spec} | ai:test\nfn linked() {{}}\n"),
    )
    .unwrap();
    git(&repo, &["add", "trace.rs"]);
    git(
        &repo,
        &[
            "commit",
            "-q",
            "-m",
            &format!("test: link fixture ({spec})"),
        ],
    );
    let value = json(
        &aida(&repo, &home, &["show", &spec, "--format", "json"]),
        "show linkage",
    );
    assert!(value["git_linkage"]["commits"]
        .as_array()
        .is_some_and(|v| !v.is_empty()));
    assert!(value["git_linkage"]["files"]
        .as_array()
        .is_some_and(|v| !v.is_empty()));
    assert_eq!(value["git_linkage"]["shipped"], true);
}

#[test]
fn unsupported_global_json_pin_errors_before_human_fallback() {
    let (_tmp, repo, home, _spec) = fixture();
    let out = aida(&repo, &home, &["focus", "show", "--format", "json"]);
    assert!(!out.status.success());
    let combined = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(combined.contains("has no JSON projection"), "{combined}");
    assert!(
        !combined.contains("No focus set"),
        "unsupported JSON fell through to the human renderer: {combined}"
    );
}

// Exercise the exhaustive inventory independently of allocation, intake and
// other stateful probes, so setup refusals cannot hide catalog drift.
// trace:STORY-2640 | ai:codex
#[test]
fn checked_in_audit_catalog_matches_without_store_setup() {
    let tmp = tempfile::tempdir().unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_aida"))
        .args(["help", "commands", "--json", "--hidden"])
        .env_clear()
        .env("HOME", tmp.path())
        .current_dir(tmp.path())
        .output()
        .unwrap();
    assert_audit_catalog(&json(&output, "command catalog without store"));
}

fn assert_audit_catalog(catalog: &serde_json::Value) -> &'static str {
    let catalog_paths: BTreeSet<String> = catalog
        .as_array()
        .unwrap()
        .iter()
        .map(|entry| {
            entry["path"]
                .as_array()
                .unwrap()
                .iter()
                .map(|part| part.as_str().unwrap())
                .collect::<Vec<_>>()
                .join(" ")
        })
        .collect();
    let audit = include_str!("../../docs/internal/cli-format-json-audit.md");
    let audit_paths: BTreeSet<String> = audit
        .lines()
        .filter_map(|line| line.strip_prefix("| `"))
        .filter_map(|line| line.split_once('`').map(|(path, _)| path.to_string()))
        .collect();
    assert_eq!(catalog_paths, audit_paths, "regenerate the BUG-1502 audit");

    audit
}

#[test]
fn checked_in_audit_is_exhaustive_and_every_honoured_probe_parses() {
    // trace:TASK-1959 | ai:claude
    let _checkout = support::CheckoutGuard::new();
    let (_tmp, repo, home, spec) = fixture();
    let catalog = json(
        &aida(&repo, &home, &["help", "commands", "--json", "--hidden"]),
        "command catalog",
    );
    let audit = assert_audit_catalog(&catalog);

    let audit_outcomes: BTreeMap<String, String> = audit
        .lines()
        .filter_map(|line| line.strip_prefix("| `"))
        .filter_map(|line| {
            let (path, rest) = line.split_once('`')?;
            let outcome = rest.split('|').nth(1)?.trim();
            Some((path.to_string(), outcome.to_string()))
        })
        .collect();

    // Local envelope commands bypass shared dispatch; attachments are always
    // JSON, while validation supports both format spellings.
    // trace:STORY-2479 | ai:codex
    std::fs::write(repo.join("note.md"), "body").unwrap();
    let note_args = [
        "intent",
        "note",
        "--category",
        "observation",
        "--title",
        "title",
        "--file",
        "note.md",
    ];
    let attachment = aida(&repo, &home, &note_args);
    let note_value = json(&attachment, "observation attachment");
    std::fs::write(repo.join("observation.json"), &attachment.stdout).unwrap();
    // trace:STORY-2493 | ai:codex
    std::fs::write(
        repo.join("review-input.json"),
        serde_json::to_vec(&serde_json::json!({
            "version": 1, "kind": "finding", "payload": {
                "severity": "major", "blocking": true, "title": "Finding",
                "body": "Data", "file": "src/lib.rs", "line": 1
            }, "checksum": ""
        }))
        .unwrap(),
    )
    .unwrap();
    let review_args = ["intent", "review-return", "--file", "review-input.json"];
    let review_value = json(&aida(&repo, &home, &review_args), "review attachment");
    let attachment_probes: &[(&str, &[&str])] = &[
        ("aida intent review-return", &review_args),
        ("aida intent note", &note_args),
        (
            "aida intent export",
            &["intent", "export", "--file", "observation.json"],
        ),
    ];
    for (path, args) in attachment_probes {
        let mut via_format = args.to_vec();
        via_format.extend(["--format", "json"]);
        assert_eq!(
            audit_json(&aida(&repo, &home, &via_format), path),
            if *path == "aida intent review-return" {
                review_value.clone()
            } else {
                note_value.clone()
            }
        );
        assert!(audit.contains(&format!("| `{path}` | JSON honoured |")));
    }

    // trace:TASK-3096 | ai:codex — all enrolled command JSON flags are real projections.
    let intake_remote = repo.parent().unwrap().join("intake.git");
    git(
        &repo,
        &["init", "--bare", "-q", intake_remote.to_str().unwrap()],
    );
    let remote_path = intake_remote.to_str().unwrap();
    json(
        &aida(
            &repo,
            &home,
            &[
                "intent",
                "enroll",
                "--remote",
                remote_path,
                "--reviewed",
                "--json",
            ],
        ),
        "intake enrollment",
    );
    json(
        &aida(
            &repo,
            &home,
            &[
                "intent",
                "publish",
                "--file",
                "observation.json",
                "--reviewed",
                "--json",
            ],
        ),
        "intake publication",
    );
    let checksum = note_value["checksum"].as_str().unwrap();
    let probes: &[(&str, &[&str])] = &[
        // trace:BUG-2967 | ai:codex
        ("aida vendor list", &["vendor", "list"]),
        (
            "aida vendor check",
            &["vendor", "check", "unknown-discovery-fixture"],
        ),
        (
            "aida intent enroll",
            &["intent", "enroll", "--remote", remote_path, "--reviewed"],
        ),
        (
            "aida intent publish",
            &[
                "intent",
                "publish",
                "--file",
                "observation.json",
                "--reviewed",
            ],
        ),
        ("aida intent pull", &["intent", "pull"]),
        ("aida intent list", &["intent", "list"]),
        (
            "aida intent process",
            &["intent", "process", checksum, "--action", "pending"],
        ),
        (
            "aida intent validate",
            &["intent", "validate", "--file", "observation.json"],
        ),
        // Closed unsupported-vendor report exercises JSON without OS prerequisites.
        // A named refusal exits nonzero while preserving the structured report.
        // trace:TASK-2705 | ai:codex
        (
            "aida config permissions probe",
            &[
                "config",
                "permissions",
                "probe",
                "--vendor",
                "unregistered-audit-fixture",
            ],
        ),
        // trace:TASK-2347 | ai:codex
        (
            "aida mailbox wake-snapshot",
            &["mailbox", "wake-snapshot", "--recipient", "advisor"],
        ),
        // trace:STORY-2402 | ai:codex
        (
            "aida condition check",
            &["condition", "check", "manual:joe"],
        ),
        // trace:STORY-2571 | ai:codex
        ("aida advisor loops status", &["advisor", "loops", "status"]),
        // trace:STORY-2691 | ai:codex
        (
            "aida advisor loops train-status",
            &["advisor", "loops", "train-status"],
        ),
        ("aida fasttrack status", &["fasttrack", "status"]),
        ("aida show", &["show", &spec, "--no-git"]),
        ("aida list", &["list", "--limit", "1"]),
        ("aida status", &["status", &spec]),
        ("aida ps", &["ps"]),
        ("aida queue", &["queue"]),
        ("aida queue list", &["queue", "list"]),
        ("aida queue progress", &["queue", "progress"]),
        ("aida findings list", &["findings", "list"]),
        // trace:BUG-1631 | ai:claude
        ("aida history", &["history", "--full"]),
        ("aida history events", &["history", "events"]),
        // trace:STORY-1673 | ai:claude
        ("aida verify constraints", &["verify", "constraints"]),
        // trace:STORY-1700 | ai:claude
        ("aida fleet drive", &["fleet", "drive"]),
        // trace:STORY-B6B1278890774EF993D2EBC327862470-098 | ai:claude
        ("aida whoami", &["whoami"]),
        // trace:STORY-2243 | ai:claude
        ("aida goal advisor show", &["goal", "advisor", "show"]),
        ("aida goal advisor history", &["goal", "advisor", "history"]),
    ];
    for (path, args) in probes {
        let mut via_format = args.to_vec();
        via_format.extend(["--format", "json"]);
        let format_value = audit_json(&aida(&repo, &home, &via_format), path);
        let mut via_flag = args.to_vec();
        via_flag.push("--json");
        let flag_value = audit_json(&aida(&repo, &home, &via_flag), path);
        assert_eq!(
            normalize_volatile(format_value),
            normalize_volatile(flag_value),
            "{path} spellings diverged"
        );
        assert!(audit.contains(&format!("| `{path}` | JSON honoured |")));
    }

    // trace:TASK-3813 | ai:codex — metrics honours the global pin directly.
    let metrics = audit_json(
        &aida(
            &repo,
            &home,
            &["land", "metrics", "--since", "1h", "--format", "json"],
        ),
        "aida land metrics",
    );
    // A rolling hour intersects one or two UTC hour buckets.
    assert!((1..=2).contains(&metrics["hours"].as_array().unwrap().len()));
    assert!(metrics["hours"]
        .as_array()
        .unwrap()
        .iter()
        .all(|hour| hour["merges"] == 0 && hour["source"] == "main git history"));
    assert_eq!(metrics["review_rounds_source"], "verdict history");
    let local_metrics = audit_json(
        &aida(
            &repo,
            &home,
            &["land", "metrics", "--since", "1h", "--json"],
        ),
        "aida land metrics --json",
    );
    for field in [
        "review_rounds",
        "review_rounds_source",
        "ready_waits",
        "recording_began",
    ] {
        assert_eq!(metrics[field], local_metrics[field], "{field}");
    }

    let verified: BTreeSet<&str> = probes
        .iter()
        .chain(attachment_probes.iter())
        .map(|(path, _)| *path)
        .chain(std::iter::once("aida land metrics"))
        .collect();
    let mut unsupported: Vec<String> = Vec::new();
    for entry in catalog.as_array().unwrap() {
        let path = entry["path"]
            .as_array()
            .unwrap()
            .iter()
            .map(|part| part.as_str().unwrap())
            .collect::<Vec<_>>()
            .join(" ");
        let has_local_json = entry["flags"]
            .as_array()
            .is_some_and(|flags| flags.iter().any(|flag| flag["name"] == "json"));
        let expected = if verified.contains(path.as_str()) {
            "JSON honoured"
        } else if has_local_json {
            "COULD NOT VERIFY"
        } else {
            "JSON not honoured"
        };
        assert_eq!(
            audit_outcomes.get(&path).map(String::as_str),
            Some(expected),
            "audit outcome drifted for {path}; regenerate the BUG-1502 audit"
        );

        // Every unsupported catalog path is driven through the real binary.
        // Missing required operands may make clap reject first; either way the
        // global JSON pin can never reach a successful human/TOON fallback.
        if expected == "JSON not honoured" {
            unsupported.push(path);
        }
    }
    // ~500 independent short-lived refusals: drive them from a few worker
    // threads instead of one after another. Each worker owns its own fixture
    // repo and HOME, so no two refusals share a store, cache or lock and
    // contention cannot turn a silent success into a refusal. Each worker
    // panics on the first path that succeeds, and the join re-raises it.
    // trace:TASK-1959 | ai:claude
    let workers = std::thread::available_parallelism().map_or(4, |n| n.get().min(8));
    let next = std::sync::atomic::AtomicUsize::new(0);
    std::thread::scope(|scope| {
        let handles: Vec<_> = (0..workers)
            .map(|_| {
                scope.spawn(|| {
                    let (_tmp, repo, home, _) = fixture();
                    loop {
                        let i = next.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                        let Some(path) = unsupported.get(i) else {
                            break;
                        };
                        let mut args: Vec<&str> = path.split_whitespace().skip(1).collect();
                        args.extend(["--format", "json"]);
                        let out = aida(&repo, &home, &args);
                        assert!(
                            !out.status.success(),
                            "unsupported catalog path silently succeeded: {path}\n{}",
                            String::from_utf8_lossy(&out.stdout)
                        );
                        // The failure must be the refusal itself, not some
                        // other error: the unsupported-pin message (or a
                        // renamed local --format's), or a clap usage error
                        // for missing operands. trace:TASK-1954 trace:TASK-1969 | ai:claude
                        // A JSON pin may route the error envelope to stdout.
                        let combined = format!(
                            "{}{}",
                            String::from_utf8_lossy(&out.stdout),
                            String::from_utf8_lossy(&out.stderr)
                        );
                        let pin_refused = combined.contains("has no JSON projection")
                            || combined.contains("sets the CLI output format");
                        let usage_error =
                            out.status.code() == Some(2) && combined.contains("Usage:");
                        let retired_ui = path == "aida review ui"
                            && out.status.code() == Some(2)
                            && out.stdout.is_empty()
                            && combined == "The review UI is now a separate program. Run `aida review workbench`.\n";
                        assert!(
                            pin_refused || usage_error || retired_ui,
                            "unsupported catalog path failed without the JSON refusal: {path}\nexit {:?}\n{combined}",
                            out.status.code()
                        );
                    }
                })
            })
            .collect();
        for handle in handles {
            if let Err(panic) = handle.join() {
                std::panic::resume_unwind(panic);
            }
        }
    });
}

// BUG-1631: `aida history --json` stdout is pure JSON even where the human
// `Window: …` line would otherwise print (human mode forced with
// AIDA_AGENT_OUTPUT=0, or `--format human --json`).
// trace:BUG-1631 | ai:claude
#[test]
fn bug_1631_history_json_stdout_is_pure_json_outside_agent_mode() {
    let (_tmp, repo, home, _spec) = fixture();
    let cases: &[(&[&str], Option<&str>)] = &[
        (&["history", "--json", "--since", "7d"], Some("0")),
        (&["history", "events", "--json", "--since", "7d"], Some("0")),
        (
            &["history", "--format", "human", "--json", "--since", "7d"],
            None,
        ),
    ];
    for (args, agent_env) in cases {
        let mut command = aida_command(&repo, &home);
        command.args(*args);
        if let Some(v) = agent_env {
            command.env("AIDA_AGENT_OUTPUT", v);
        }
        let out = command.output().expect("run aida");
        let stdout = String::from_utf8_lossy(&out.stdout);
        assert!(
            out.status.success(),
            "{args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(!stdout.contains("Window:"), "{args:?} leaked: {stdout}");
        let value: serde_json::Value = serde_json::from_str(&stdout)
            .unwrap_or_else(|e| panic!("{args:?} stdout is not JSON ({e}): {stdout}"));
        // trace:STORY-1650 | ai:claude
        // Bare `history --json` is the status flow (or, when the history
        // index can't answer, the digest); `events --json` is the feed.
        if args.contains(&"events") {
            assert!(value["events"].is_array(), "{args:?}: {value}");
        } else {
            assert!(
                value["transitions"].is_array() || value["history"].is_array(),
                "{args:?}: {value}"
            );
        }
    }
}

// BUG-1635: the real binary renders the same history rows in human, TOON
// and JSON for `--status-changes`, a single SPEC-ID, and `--comments`, and
// neither the per-event flags nor a piped SPEC-ID fall back to the digest.
// trace:BUG-1635 | ai:claude
#[test]
fn bug_1635_history_formats_agree_on_event_count() {
    let (_tmp, repo, home, spec) = fixture();
    let run_ok = |args: &[&str]| {
        let out = aida(&repo, &home, args);
        assert!(
            out.status.success(),
            "{args:?}: stdout={}\nstderr={}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).to_string()
    };
    run_ok(&["edit", &spec, "--status", "in-progress", "--force"]);
    run_ok(&["comment", "add", &spec, "first note"]);

    // Lines that start with two spaces: human event/progression lines and
    // TOON table rows.
    let rows = |text: &str| text.lines().filter(|l| l.starts_with("  ")).count();
    let toon_count = |text: &str| -> usize {
        text.lines()
            .find_map(|l| l.strip_prefix("count: "))
            .unwrap_or_else(|| panic!("no count line: {text}"))
            .trim()
            .parse()
            .unwrap()
    };

    let cases: Vec<(&str, Vec<&str>)> = vec![
        (
            "--status-changes",
            vec!["history", "--status-changes", "--all"],
        ),
        ("--comments", vec!["history", "--comments", "--all"]),
        ("<SPEC-ID>", vec!["history", spec.as_str()]),
        (
            "<SPEC-ID> --comments",
            vec!["history", spec.as_str(), "--comments"],
        ),
    ];
    for (label, args) in cases {
        let with = |fmt: &str| {
            let mut a = args.clone();
            a.extend(["--format", fmt]);
            run_ok(&a)
        };
        let human = with("human");
        let toon = with("toon");
        let json: serde_json::Value =
            serde_json::from_str(&with("json")).unwrap_or_else(|e| panic!("[{label}] JSON: {e}"));
        let n = json["count"].as_u64().unwrap() as usize;
        assert!(n >= 1, "[{label}] expected events: {json}");
        assert_eq!(rows(&human), n, "[{label}] human:\n{human}");
        // trace:TASK-1526 | ai:codex
        // Only the event table's rows count; the separate cache object also
        // has indented fields and must not masquerade as another event.
        let toon_rows = toon
            .lines()
            .skip_while(|line| !line.starts_with("events["))
            .skip(1)
            .take_while(|line| line.starts_with("  "))
            .count();
        assert_eq!(toon_rows, n, "[{label}] toon:\n{toon}");
        assert_eq!(json["cache"]["stale"], false);
        assert!(toon.contains("cache:\n  stale: false"), "{toon}");
        assert_eq!(toon_count(&toon), n, "[{label}] toon:\n{toon}");
        assert!(
            !toon.lines().any(|l| l == "view: history"),
            "[{label}] fell back to the digest:\n{toon}"
        );
        for row in json["events"].as_array().unwrap() {
            for key in ["id", "ts", "author", "kind", "from", "to", "summary"] {
                assert!(row.get(key).is_some(), "[{label}] missing {key}: {row}");
            }
        }
    }

    // The single-spec progression names the transition in TOON too.
    let toon = run_ok(&["history", &spec, "--format", "toon"]);
    assert!(toon.starts_with("view: history-progression"), "{toon}");
    assert!(toon.contains("status_change"), "{toon}");
}

// trace:STORY-2402 | ai:codex
#[test]
fn story2402_s3_migration_global_json_matches_dedicated_json() {
    let (_tmp, repo, home, _spec) = fixture();
    let dedicated = json(
        &aida(&repo, &home, &["db", "migrate-defer-conditions", "--json"]),
        "migration --json",
    );
    let global = json(
        &aida(
            &repo,
            &home,
            &["db", "migrate-defer-conditions", "--format", "json"],
        ),
        "migration --format json",
    );
    assert_eq!(global, dedicated);
    assert_eq!(global["dry_run"], true);
    assert_eq!(global["specs_written"], 0);
    assert!(global["specs"].is_array());
}

// Real CLI dispatch: exercise the default-new rewrite as well as log safety.
// trace:TASK-3219 | ai:codex
#[test]
fn task_3219_background_logs_and_attach_commands() {
    use std::io::Write;
    use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
    let (_tmp, repo, home, _) = fixture();
    let id = "12345678-1234-4234-8234-123456789abc";
    let base = repo.join(".aida/claude-background");
    std::fs::DirBuilder::new()
        .mode(0o700)
        .create(&base)
        .unwrap();
    let dir = base.join(id);
    std::fs::DirBuilder::new().mode(0o700).create(&dir).unwrap();
    let write = |name: &str, body: &[u8]| {
        std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(dir.join(name))
            .unwrap()
            .write_all(body)
            .unwrap();
    };
    write("output.log", b"first line\n");
    write("ended", b"done");
    for verb in ["logs", "attach"] {
        let out = aida(&repo, &home, &["agent", verb, id]);
        assert!(out.status.success(), "{out:?}");
        assert_eq!(out.stdout, b"first line\n");
        for bad in [
            "../escape",
            "12345678-1234-4234-8234-123456789ABC",
            "00000000-0000-4000-8000-000000000000",
        ] {
            assert!(!aida(&repo, &home, &["agent", verb, bad]).status.success());
        }
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o750)).unwrap();
        let out = aida(&repo, &home, &["agent", verb, id]);
        assert!(!out.status.success());
        // Non-TTY agent-mode errors are emitted on stdout; human errors
        // use stderr. Assert the refusal independently of the output format.
        let diagnostic = format!(
            "{}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(
            diagnostic.contains("unsafe background directory"),
            "{out:?}"
        );
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).unwrap();
        let saved = base.join("saved");
        std::fs::rename(&dir, &saved).unwrap();
        std::os::unix::fs::symlink(&saved, &dir).unwrap();
        assert!(!aida(&repo, &home, &["agent", verb, id]).status.success());
        std::fs::remove_file(&dir).unwrap();
        std::fs::rename(saved, &dir).unwrap();
    }
    std::fs::remove_file(dir.join("ended")).unwrap();
    let me = serde_json::json!({"pid": std::process::id(),
        "start": aida_core::liveness::process_start_identity(std::process::id()).unwrap()});
    write(
        "supervisor.json",
        &serde_json::to_vec(&[me.clone(), me]).unwrap(),
    );
    let mut child = aida_command(&repo, &home)
        .args(["agent", "attach", id])
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    // Seeing the initial line proves attach opened the log before the append.
    use std::io::{BufRead, BufReader, Read};
    let mut stdout = BufReader::new(child.stdout.take().unwrap());
    let mut first = String::new();
    stdout.read_line(&mut first).unwrap();
    assert_eq!(first, "first line\n");
    std::fs::OpenOptions::new()
        .append(true)
        .open(dir.join("output.log"))
        .unwrap()
        .write_all(b"final result\n")
        .unwrap();
    write("ended", b"done");
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    while child.try_wait().unwrap().is_none() {
        if std::time::Instant::now() >= deadline {
            child.kill().unwrap();
            panic!("attach did not terminate");
        }
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    let mut tail = String::new();
    stdout.read_to_string(&mut tail).unwrap();
    assert_eq!(tail, "final result\n");
    assert!(child.wait().unwrap().success());
    // Both commands preserve bytes through pipes but neutralize terminal
    // commands (including OSC 52 clipboard writes) at an actual PTY.
    let payload = "first line — ✓ 日本語\n".as_bytes();
    let payload = [payload, b"\x1b]52;c;clipboard\x07\x1b[2J\r\x9b"].concat();
    std::fs::write(dir.join("output.log"), &payload).unwrap();
    for verb in ["logs", "attach"] {
        let piped = aida(&repo, &home, &["agent", verb, id]);
        assert!(piped.status.success(), "{piped:?}");
        assert_eq!(piped.stdout, payload);
        use std::os::fd::FromRawFd;
        let (mut master, mut slave) = (-1, -1);
        // SAFETY: openpty initializes two owned descriptors; each is wrapped
        // exactly once. The default termios and window size are sufficient.
        assert_eq!(
            unsafe {
                libc::openpty(
                    &mut master,
                    &mut slave,
                    std::ptr::null_mut(),
                    std::ptr::null(),
                    std::ptr::null(),
                )
            },
            0
        );
        let mut master = unsafe { std::fs::File::from_raw_fd(master) };
        let slave = unsafe { std::fs::File::from_raw_fd(slave) };
        let out = aida_command(&repo, &home)
            .args(["agent", verb, id])
            .stdout(slave)
            .output()
            .unwrap();
        assert!(out.status.success(), "{out:?}");
        let mut terminal = Vec::new();
        let mut buf = [0; 4096];
        loop {
            match master.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => terminal.extend_from_slice(&buf[..n]),
                Err(error) if error.raw_os_error() == Some(libc::EIO) => break,
                Err(error) => panic!("reading terminal: {error}"),
            }
        }
        // PTY output processing converts the allowed newline to CRLF.
        assert_eq!(
            terminal,
            "first line — ✓ 日本語\r\n\\x1b]52;c;clipboard\\x07\\x1b[2J\\x0d\\x9b".as_bytes()
        );
    }
    std::fs::write(dir.join("output.log"), b"first line\nfinal result\n").unwrap();
    std::fs::remove_file(dir.join("ended")).unwrap();
    std::fs::remove_file(dir.join("supervisor.json")).unwrap();
    let dead = serde_json::json!({"pid": 4294967295u32, "start": "gone"});
    write(
        "supervisor.json",
        &serde_json::to_vec(&[dead.clone(), dead]).unwrap(),
    );
    let out = aida(&repo, &home, &["agent", "attach", id]);
    assert!(!out.status.success());
    let diagnostic = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(diagnostic.contains("supervisor exited"), "{out:?}");
    assert!(
        out.stdout.starts_with(b"first line\nfinal result\n"),
        "{out:?}"
    );
}

// Exercise agent_new_claude's actual composition scope and --bg guard with
// the trusted wrapper opt-in absent, rather than supplying prebuilt argv.
// trace:TASK-3219 | ai:codex
#[test]
fn task_3219_native_background_entry_keeps_bg_without_wrapper_opt_in() {
    use std::os::unix::fs::PermissionsExt;
    let (_tmp, repo, home, _) = fixture();
    let bin = home.join("bin");
    std::fs::create_dir(&bin).unwrap();
    let claude = bin.join("claude");
    std::fs::write(&claude, "#!/bin/sh\nexit 97\n").unwrap();
    std::fs::set_permissions(&claude, std::fs::Permissions::from_mode(0o700)).unwrap();
    // Explicit fixture inputs; do not add an ambient PATH reader.
    let path = std::env::join_paths([bin, "/usr/bin".into(), "/bin".into()]).unwrap();
    for sandbox in [false, true] {
        let mut command = aida_command(&repo, &home);
        command
            .env("PATH", &path)
            .env_remove("AIDA_CONTAINED")
            .env("AIDA_OS_WRAP", "0")
            .args([
                "agent",
                "new",
                "claude",
                "--bg",
                "--no-exec",
                "--no-default-flags",
                "--role",
                "implementer",
                "--prompt",
                "native prompt with spaces",
            ]);
        if sandbox {
            command.arg("--sandbox");
        }
        let out = command.output().unwrap();
        assert!(out.status.success(), "sandbox={sandbox}: {out:?}");
        let preview = String::from_utf8(out.stdout).unwrap();
        let command = preview
            .lines()
            .find(|line| line.starts_with("command: "))
            .expect(&preview);
        assert!(
            command.split_whitespace().any(|arg| arg == "--bg"),
            "sandbox={sandbox}: {preview}"
        );
        assert!(preview.contains("native prompt with spaces"), "{preview}");
        assert!(!preview.contains("claude-bg-supervise"), "{preview}");
    }
}

// trace:STORY-2704 | ai:codex
#[test]
fn flow_data_audit_uses_substrate_spelling_for_parent_and_report() {
    let audit = include_str!("../../docs/internal/cli-format-json-audit.md");
    assert!(audit.contains("| `aida flow-data` | JSON not honoured |"));
    assert!(audit.contains("| `aida flow-data report` | COULD NOT VERIFY |"));
    assert!(!audit.contains("| `aida flow` |"));
    assert!(!audit.contains("| `aida flow report` |"));
}
