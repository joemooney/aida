#![cfg(target_os = "linux")]
//! Regression coverage for BUG-1921: `faq` (and the other types added after
//! the original block-allocation list — `doc`, change requests) got
//! node-aware ids (`FAQ-1-001`) because no block was ever allocated for
//! them, and acquire-time allocation never re-runs on an existing clone.
//!
//! The fixture is an already-acquired per-type node whose block registry
//! predates the type (no FAQ/DOC/CR block). `aida add --type faq` must
//! yield an agreed short `FAQ-N` id directly — no `aida db merge-gate`.
// trace:BUG-1921 | ai:claude

#[path = "support/test_git.rs"]
mod test_git;

use std::path::Path;
use std::process::{Command, Output};

mod support;

struct Fixture {
    _tmp: tempfile::TempDir,
    repo: std::path::PathBuf,
    home: std::path::PathBuf,
}

fn git(dir: &Path, args: &[&str]) -> Output {
    test_git::git_command()
        .current_dir(dir)
        .args(args)
        .output()
        .expect("run git")
}

fn aida(fixture: &Fixture, args: &[&str]) -> Output {
    aida_env(fixture, args, &[])
}

fn aida_env(fixture: &Fixture, args: &[&str], envs: &[(&str, &str)]) -> Output {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_aida"));
    cmd.envs(envs.iter().copied());
    cmd.current_dir(&fixture.repo)
        .env("HOME", &fixture.home)
        .env("AIDA_TELEMETRY", "0")
        .env("AIDA_SESSION_ROLE", "advisor")
        .env("NO_COLOR", "1")
        .args(args);
    if let Some(grant) = support::ensure_seat(&fixture.home, &fixture.repo, "advisor", &[]) {
        cmd.env("AIDA_SESSION_GRANT", grant);
    }
    cmd.output().expect("run aida")
}

fn ok(label: &str, out: Output) -> String {
    assert!(
        out.status.success(),
        "{label} failed:\nstdout={}\nstderr={}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).to_string()
}

/// An initialised, acquired node switched to per-type counters with an
/// empty block registry — the shape of a clone acquired before FAQ, DOC
/// and CR joined the block-allocated set.
fn legacy_per_type_node() -> Fixture {
    node_with(true, "blocks: []\n")
}

/// An initialised node whose block registry is replaced by `blocks_yaml`,
/// with per-type counters when `per_type` (else init's global scope).
fn node_with(per_type: bool, blocks_yaml: &str) -> Fixture {
    let tmp = tempfile::tempdir().expect("tempdir");
    let base = tmp.path().canonicalize().expect("canonical tempdir");
    let repo = base.join("repo");
    let home = base.join("home");
    std::fs::create_dir_all(&repo).unwrap();
    std::fs::create_dir_all(&home).unwrap();
    assert!(git(&repo, &["init", "-q", "-b", "main"]).status.success());
    // trace:BUG-2017 | ai:codex — explicit positive global-ID fixture.
    test_git::enroll_synthetic_home(&repo);
    assert!(git(&repo, &["config", "user.email", "test@example.com"])
        .status
        .success());
    assert!(git(&repo, &["config", "user.name", "Faq Ids Test"])
        .status
        .success());
    assert!(git(&repo, &["commit", "-q", "--allow-empty", "-m", "init"])
        .status
        .success());
    let fixture = Fixture {
        _tmp: tmp,
        repo,
        home,
    };
    ok(
        "aida init",
        aida(
            &fixture,
            &[
                "init",
                "--force",
                "--no-skills",
                "--no-hooks",
                "--no-agent-config",
                "--no-roles",
            ],
        ),
    );

    let config_path = fixture.repo.join(".aida").join("config.toml");
    let config = std::fs::read_to_string(&config_path).expect("read config.toml");
    assert!(
        config.contains("counter_scope = \"global\""),
        "fixture expects init to write a global counter scope:\n{config}"
    );
    if per_type {
        std::fs::write(
            &config_path,
            config.replace("counter_scope = \"global\"", "counter_scope = \"per-type\""),
        )
        .expect("write config.toml");
    }

    let store = fixture.repo.join(".aida-store");
    std::fs::write(store.join("registry").join("blocks.yaml"), blocks_yaml)
        .expect("reset blocks.yaml");
    assert!(
        git(&store, &["commit", "-q", "-am", "test: pre-FAQ registry"])
            .status
            .success()
    );
    fixture
}

fn added_id(stdout: &str) -> String {
    let line = stdout
        .lines()
        .find(|l| l.starts_with("Added: "))
        .unwrap_or_else(|| panic!("no `Added:` line in {stdout}"));
    line["Added: ".len()..]
        .split_whitespace()
        .next()
        .expect("id after Added:")
        .to_string()
}

fn is_short(id: &str, prefix: &str) -> bool {
    id.strip_prefix(prefix)
        .and_then(|rest| rest.strip_prefix('-'))
        .is_some_and(|n| !n.is_empty() && n.chars().all(|c| c.is_ascii_digit()))
}

#[test]
fn faq_on_an_existing_node_gets_a_short_id_without_merge_gate() {
    let fixture = legacy_per_type_node();

    let first = added_id(&ok(
        "aida add --type faq",
        aida(
            &fixture,
            &["add", "--type", "faq", "--title", "How do I x?"],
        ),
    ));
    let second = added_id(&ok(
        "aida add --type faq",
        aida(
            &fixture,
            &["add", "--type", "faq", "--title", "How do I y?"],
        ),
    ));
    assert_eq!(first, "FAQ-1", "first FAQ must get a short agreed id");
    assert_eq!(second, "FAQ-2", "second FAQ dispenses from the same block");

    // DOC and CR had the same gap.
    for (ty, prefix) in [("doc", "DOC"), ("change-request", "CR")] {
        let id = added_id(&ok(
            "aida add",
            aida(&fixture, &["add", "--type", ty, "--title", "gap check"]),
        ));
        assert!(is_short(&id, prefix), "{ty} got non-short id {id}");
    }

    // The lazily-claimed block is recorded for this node in the registry.
    let blocks = std::fs::read_to_string(
        fixture
            .repo
            .join(".aida-store")
            .join("registry")
            .join("blocks.yaml"),
    )
    .expect("read blocks.yaml");
    assert!(
        blocks.contains("type_prefix: FAQ"),
        "FAQ block not recorded:\n{blocks}"
    );
}

fn is_node_aware(id: &str, prefix: &str) -> bool {
    let Some(rest) = id.strip_prefix(prefix).and_then(|r| r.strip_prefix('-')) else {
        return false;
    };
    let parts: Vec<&str> = rest.split('-').collect();
    parts.len() == 2
        && parts
            .iter()
            .all(|p| !p.is_empty() && p.chars().all(|c| c.is_ascii_digit()))
}

fn blocks_yaml(fixture: &Fixture) -> String {
    std::fs::read_to_string(
        fixture
            .repo
            .join(".aida-store")
            .join("registry")
            .join("blocks.yaml"),
    )
    .expect("read blocks.yaml")
}

fn store_log(fixture: &Fixture) -> String {
    String::from_utf8_lossy(
        &git(
            &fixture.repo.join(".aida-store"),
            &["log", "--format=%s", "-20"],
        )
        .stdout,
    )
    .to_string()
}

/// A first-block claim is best-effort: when it cannot reach the remote (or
/// remote sync is switched off) the add still succeeds with a node-aware
/// id, and no unpushed claim commit is left behind to collide later.
fn assert_offline_add_falls_back(envs: &[(&str, &str)]) {
    let fixture = legacy_per_type_node();
    let store = fixture.repo.join(".aida-store");
    let nowhere = fixture.repo.parent().unwrap().join("nowhere.git");
    assert!(git(
        &store,
        &["remote", "add", "origin", nowhere.to_str().unwrap()]
    )
    .status
    .success());

    let out = aida_env(
        &fixture,
        &["add", "--type", "faq", "--title", "Offline question?"],
        envs,
    );
    let stdout = ok("offline aida add --type faq", out);
    let id = added_id(&stdout);
    assert!(
        is_node_aware(&id, "FAQ"),
        "expected node-aware id, got {id}"
    );

    let blocks = blocks_yaml(&fixture);
    assert!(
        !blocks.contains("type_prefix: FAQ"),
        "unpushed FAQ claim left in blocks.yaml:\n{blocks}"
    );
    let log = store_log(&fixture);
    assert!(
        !log.contains("claim first"),
        "unpushed claim commit left in the store:\n{log}"
    );
}

#[test]
fn unreachable_remote_falls_back_to_node_aware_id() {
    assert_offline_add_falls_back(&[]);
}

#[test]
fn remote_sync_disabled_skips_first_block_claim() {
    assert_offline_add_falls_back(&[("AIDA_ADD_NO_REMOTE_SYNC", "1")]);
}

#[test]
fn excluded_type_keeps_node_aware_id_and_claims_nothing() {
    let fixture = legacy_per_type_node();
    let id = added_id(&ok(
        "aida add --type non-functional",
        aida(
            &fixture,
            &["add", "--type", "non-functional", "--title", "Fast enough"],
        ),
    ));
    assert!(
        is_node_aware(&id, "NFR"),
        "expected node-aware NFR id, got {id}"
    );
    let blocks = blocks_yaml(&fixture);
    assert!(
        !blocks.contains("type_prefix: NFR"),
        "excluded type claimed a block:\n{blocks}"
    );
}

#[test]
fn custom_prefix_claims_nothing() {
    let fixture = legacy_per_type_node();
    let id = added_id(&ok(
        "aida add --prefix SEC",
        aida(
            &fixture,
            &[
                "add",
                "--type",
                "task",
                "--prefix",
                "SEC",
                "--title",
                "Harden it",
            ],
        ),
    ));
    assert!(
        is_node_aware(&id, "SEC"),
        "expected node-aware SEC id, got {id}"
    );
    let blocks = blocks_yaml(&fixture);
    assert!(
        !blocks.contains("type_prefix: SEC"),
        "custom prefix claimed a block:\n{blocks}"
    );
}

// trace:STORY-4648 | ai:codex
fn seed_remote(fixture: &Fixture) -> (std::path::PathBuf, String) {
    let store = fixture.repo.join(".aida-store");
    let bare = fixture.repo.parent().unwrap().join("remote.git");
    assert!(git(
        fixture.repo.parent().unwrap(),
        &["init", "-q", "--bare", bare.to_str().unwrap()]
    )
    .status
    .success());
    let branch =
        String::from_utf8_lossy(&git(&store, &["rev-parse", "--abbrev-ref", "HEAD"]).stdout)
            .trim()
            .to_string();
    assert!(
        git(&store, &["remote", "add", "origin", bare.to_str().unwrap()])
            .status
            .success()
    );
    let pushed = git(&store, &["push", "-q", "-u", "origin", &branch]);
    assert!(
        pushed.status.success(),
        "seed push failed: {}",
        String::from_utf8_lossy(&pushed.stderr)
    );

    (bare, branch)
}

fn spent(next: u32, config: &str) -> Fixture {
    let f = node_with(true, &format!(
        "blocks:\n- node_id: '1'\n  owner: o\n  hostname: h\n  type_prefix: FAQ\n  range_start: 1\n  range_end: 2\n  next: {next}\n  allocated_at: 2026-01-01T00:00:00Z\n"
    ));
    let path = f.repo.join(".aida/config.toml");
    let original = std::fs::read_to_string(&path).unwrap();
    std::fs::write(path, format!("{original}\n{config}")).unwrap();
    f
}

fn add_faq(f: &Fixture, title: &str) -> Output {
    aida(f, &["add", "--type", "faq", "--title", title])
}

#[test]
fn story_4648_refill_backfill_pending_type() {
    let f = node_with(true, "blocks:\n- node_id: '1'\n  owner: o\n  hostname: h\n  type_prefix: '*'\n  range_start: 1\n  range_end: 3000\n  next: 11\n  allocated_at: 2026-01-01T00:00:00Z\n");
    let store = f.repo.join(".aida-store");
    let objects = store.join("objects");
    let id = "STORY-b6b1278890774ef993d2ebc327862470-7";
    let mut req = aida_core::Requirement::new("pending".into(), String::new());
    req.req_type = aida_core::RequirementType::Story;
    req.spec_id = Some(id.into());
    aida_core::object_store::write_object(&objects, &req).unwrap();
    ok("seed", git(&store, &["add", "objects"]));
    ok("commit", git(&store, &["commit", "-qm", "pending"]));
    ok(
        "backfill",
        aida(&f, &["doctor", "--fix", "agreed-ids", "--yes"]),
    );
    let req = aida_core::object_store::read_object(&objects, id).unwrap();
    assert_eq!(req.agreed_id.as_deref(), Some("STORY-3001"));
}

#[test]
fn story_4648_refill_skips_occupied_and_respects_ceiling() {
    for end in [2, aida_core::node::MAX_AGREED_NUMBER] {
        let f = spent(3, "");
        let store = f.repo.join(".aida-store");
        let path = store.join("registry/blocks.yaml");
        let mut registry = aida_core::BlockRegistry::load(&path).unwrap();
        registry.blocks[0].range_end = end;
        registry.blocks[0].next = end + 1;
        registry.save(&path).unwrap();
        let mut old = aida_core::Requirement::new("old".into(), String::new());
        old.spec_id = Some("FAQ-3".into());
        aida_core::object_store::write_object(&store.join("objects"), &old).unwrap();
        ok(
            "seed",
            git(&store, &["add", "objects", "registry/blocks.yaml"]),
        );
        ok("commit", git(&store, &["commit", "-qm", "occupied"]));
        let out = add_faq(&f, "Next?");
        let notice = String::from_utf8_lossy(&out.stderr);
        if end == 2 {
            assert!(notice.contains("skipped 1 already-taken"), "{out:?}");
            assert_eq!(added_id(&ok("skip", out)), "FAQ-4");
        } else {
            assert_eq!(notice.matches("Could not claim a FAQ id block").count(), 1);
            assert!(is_node_aware(&added_id(&ok("ceiling", out)), "FAQ"));
            assert_eq!(blocks_yaml(&f).matches("type_prefix: FAQ").count(), 1);
        }
    }
}

#[test]
fn story_4648_refill_exhausted_block() {
    let f = spent(3, "[block_allocation.faq]\nauto_claim_size = 50");
    let (bare, branch) = seed_remote(&f);
    let out = add_faq(&f, "After roll-off?");
    let notice = String::from_utf8_lossy(&out.stderr);
    assert!(
        notice.contains("Auto-claimed FAQ-3..52 (block used up)"),
        "{out:?}"
    );
    assert_eq!(added_id(&ok("refill", out)), "FAQ-3");
    let remote = ok(
        "hub",
        git(&bare, &["show", &format!("{branch}:registry/blocks.yaml")]),
    );
    assert!(remote.contains("range_end: 52"), "{remote}");
    let out = add_faq(&f, "Again?");
    assert!(!String::from_utf8_lossy(&out.stderr).contains("Auto-claimed"));
    assert_eq!(added_id(&ok("second", out)), "FAQ-4");
    assert_eq!(blocks_yaml(&f).matches("type_prefix: FAQ").count(), 2);
}

#[test]
fn story_4648_refill_one_clone() {
    let f = spent(3, "");
    std::thread::scope(|scope| {
        let first = scope.spawn(|| add_faq(&f, "one"));
        let second = add_faq(&f, "two");
        let mut ids = [
            added_id(&ok("one", first.join().unwrap())),
            added_id(&ok("two", second)),
        ];
        ids.sort();
        assert_eq!(ids, ["FAQ-3", "FAQ-4"]);
    });
    assert_eq!(blocks_yaml(&f).matches("type_prefix: FAQ").count(), 2);
}

#[test]
fn story_4648_refill_competing_claims() {
    use std::os::unix::fs::PermissionsExt;
    for same_node in [true, false] {
        let a = spent(3, "");
        let b = spent(3, "");
        let store = a.repo.join(".aida-store");
        let mut ledger =
            aida_core::BlockRegistry::load(&store.join("registry/blocks.yaml")).unwrap();
        let mut second = ledger.blocks[0].clone();
        if !same_node {
            second.node_id = "2".into();
        }
        second.range_start = 3;
        second.range_end = 4;
        second.next = 5;
        ledger.blocks.push(second);
        ledger.save(&store.join("registry/blocks.yaml")).unwrap();
        ok("seed", git(&store, &["commit", "-qam", "both exhausted"]));
        let (bare, branch) = seed_remote(&a);
        let other = b.repo.join(".aida-store");
        ok(
            "clone",
            git(&other, &["remote", "add", "origin", bare.to_str().unwrap()]),
        );
        ok("fetch", git(&other, &["fetch", "origin", &branch]));
        ok("checkout", git(&other, &["reset", "--hard", "FETCH_HEAD"]));
        if !same_node {
            std::fs::create_dir_all(other.join(".aida")).unwrap();
            std::fs::write(
                other.join(".aida/node.toml"),
                "node_id='2'\nuser_id=0\nhostname='test'\nregistered_at='2026-01-01T00:00:00Z'\n",
            )
            .unwrap();
        }
        // Hold b's first proposal until a has published. The rejected push
        // must refresh the ledger before deciding whether to claim again.
        let hook = bare.join("hooks/pre-receive");
        std::fs::write(
            &hook,
            r#"#!/bin/sh
mkdir waiting || exit 0
for i in $(seq 300); do
    test -f published && exit 1
    sleep .05
done
exit 1
"#,
        )
        .unwrap();
        std::fs::set_permissions(&hook, std::fs::Permissions::from_mode(0o700)).unwrap();
        let (one, two) = std::thread::scope(|scope| {
            let second = scope.spawn(|| add_faq(&b, "two"));
            for _ in 0..200 {
                if bare.join("waiting").exists() {
                    break;
                }
                std::thread::sleep(std::time::Duration::from_millis(25));
            }
            assert!(bare.join("waiting").exists());
            let first = if same_node {
                aida(
                    &a,
                    &["db", "block", "claim", "--type", "FAQ", "--size", "100"],
                )
            } else {
                add_faq(&a, "one")
            };
            std::fs::write(bare.join("published"), "").unwrap();
            (first, second.join().unwrap())
        });
        assert!(
            one.status.success() && two.status.success(),
            "same_node={same_node}: {one:?} {two:?}"
        );
        if same_node {
            ok("peer claim", one);
            assert_eq!(added_id(&ok("two", two)), "FAQ-5");
        } else {
            let mut ids = [added_id(&ok("one", one)), added_id(&ok("two", two))];
            ids.sort();
            assert_eq!(ids, ["FAQ-105", "FAQ-5"]);
        }
        let remote = ok(
            "hub",
            git(&bare, &["show", &format!("{branch}:registry/blocks.yaml")]),
        );
        assert_eq!(
            remote.matches("type_prefix: FAQ").count(),
            if same_node { 3 } else { 4 }
        );
    }
}

#[test]
fn story_4648_refill_offline_and_disabled() {
    for config in [
        "",
        "[block_allocation]\nauto_claim = false",
        "[block_allocation.faq]\nauto_claim = false",
    ] {
        let f = spent(3, config);
        let store = f.repo.join(".aida-store");
        ok(
            "remote",
            git(&store, &["remote", "add", "origin", "./missing.git"]),
        );
        let before = blocks_yaml(&f);
        let out = add_faq(&f, "Offline?");
        let notice = String::from_utf8_lossy(&out.stderr);
        assert_eq!(
            notice.matches("Could not claim a FAQ id block").count(),
            usize::from(config.is_empty()),
            "{out:?}"
        );
        assert_eq!(
            notice.matches("agreed-id block exhausted").count(),
            usize::from(!config.is_empty()),
            "{out:?}"
        );
        assert!(is_node_aware(&added_id(&ok("fallback", out)), "FAQ"));
        assert_eq!(blocks_yaml(&f), before);
        assert!(!store_log(&f).contains("claim replacement"));
    }
}

#[test]
fn story_4648_refill_blocks_only() {
    for next in [3, 2] {
        let config = if next == 2 {
            "[block_allocation]\nauto_claim = false"
        } else {
            ""
        };
        let f = spent(next, config);
        let path = f.repo.join(".aida/config.toml");
        let original = std::fs::read_to_string(&path).unwrap();
        std::fs::write(
            path,
            original.replace("blocks-then-fallback", "blocks-only"),
        )
        .unwrap();
        let store = f.repo.join(".aida-store");
        let objects = store.join("objects");
        if next == 2 {
            let mut old = aida_core::Requirement::new("old".into(), String::new());
            old.spec_id = Some("FAQ-2".into());
            aida_core::object_store::write_object(&objects, &old).unwrap();
            ok("seed", git(&store, &["add", "objects"]));
            ok("commit", git(&store, &["commit", "-qm", "occupied"]));
        } else {
            ok(
                "remote",
                git(&store, &["remote", "add", "origin", "./missing.git"]),
            );
        }
        let before = aida_core::object_store::list_objects(&objects).unwrap();
        for title in ["First?", "Second?"] {
            let out = add_faq(&f, title);
            assert!(
                !out.status.success()
                    && String::from_utf8_lossy(&out.stderr).contains("blocks-only"),
                "{out:?}"
            );
            assert_eq!(
                aida_core::object_store::list_objects(&objects).unwrap(),
                before
            );
            let committed = ok(
                "pointer",
                git(&store, &["show", "HEAD:registry/blocks.yaml"]),
            );
            assert!(committed.contains("next: 3"), "{committed}");
            assert_eq!(blocks_yaml(&f), committed);
        }
    }
}

#[test]
fn global_scope_without_shared_block_claims_nothing() {
    let fixture = node_with(false, "blocks: []\n");
    let id = added_id(&ok(
        "aida add --type faq",
        aida(&fixture, &["add", "--type", "faq", "--title", "Global?"]),
    ));
    assert!(
        is_node_aware(&id, "FAQ"),
        "expected node-aware id, got {id}"
    );
    let blocks = blocks_yaml(&fixture);
    assert!(
        !blocks.contains("type_prefix"),
        "global scope claimed a block on add:\n{blocks}"
    );
}

/// The allocator writes blocks.yaml before committing it. When the commit
/// itself fails (here: a store commit-msg hook rejects the claim commit),
/// the claim must not survive on disk to be dispensed from.
#[test]
fn failed_claim_commit_leaves_no_block_behind() {
    let fixture = legacy_per_type_node();
    let store = fixture.repo.join(".aida-store");
    // Fault injection belongs to a test-owned git executable, since project
    // hooks intentionally never run on host store commits. Forward the verified
    // hook pin unchanged and fail exactly the first-block claim commit.
    // trace:BUG-1929 | ai:codex
    let bin = fixture.repo.parent().unwrap().join("claim-git");
    std::fs::create_dir_all(&bin).unwrap();
    let marker = bin.join("claim-refused");
    let shim = bin.join("git");
    std::fs::write(&shim, format!(
        "#!/bin/bash\nis_commit=0\nfor arg in \"$@\"; do [ \"$arg\" = commit ] && is_commit=1; done\nif [ \"$is_commit\" = 1 ]; then\n  for arg in \"$@\"; do\n    case \"$arg\" in *'claim first'*) printf refused > '{}'; echo 'rejected claim' >&2; exit 1;; esac\n  done\nfi\nexec /usr/bin/git \"$@\"\n", marker.display()
    )).unwrap();
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&shim, std::fs::Permissions::from_mode(0o700)).unwrap();
    }
    let path = format!(
        "{}:{}",
        bin.display(),
        std::env::var("PATH").unwrap_or_default()
    );
    let stdout = ok(
        "aida add --type faq with failing claim commit",
        aida_env(
            &fixture,
            &["add", "--type", "faq", "--title", "Hook said no?"],
            &[("PATH", &path)],
        ),
    );
    assert!(
        marker.exists(),
        "claim-commit fault must actually be exercised"
    );
    let id = added_id(&stdout);
    assert!(
        is_node_aware(&id, "FAQ"),
        "expected node-aware id, got {id}"
    );
    let blocks = blocks_yaml(&fixture);
    assert!(
        !blocks.contains("type_prefix: FAQ"),
        "uncommitted FAQ claim left in blocks.yaml:\n{blocks}"
    );
    let staged = git(&store, &["diff", "--cached", "--name-only"]);
    assert!(
        !String::from_utf8_lossy(&staged.stdout).contains("blocks.yaml"),
        "claim left staged"
    );
}

/// Happy path with a real (bare) remote: the first-block claim is pushed,
/// so the remote's registry records it.
#[test]
fn first_block_claim_is_pushed_to_the_remote() {
    let fixture = legacy_per_type_node();
    let (bare, branch) = seed_remote(&fixture);
    let id = added_id(&ok(
        "aida add --type faq",
        aida(&fixture, &["add", "--type", "faq", "--title", "Online?"]),
    ));
    assert_eq!(id, "FAQ-1");

    let remote_blocks = git(&bare, &["show", &format!("{branch}:registry/blocks.yaml")]);
    let remote_blocks = String::from_utf8_lossy(&remote_blocks.stdout);
    assert!(
        remote_blocks.contains("type_prefix: FAQ"),
        "FAQ claim not on the remote:\n{remote_blocks}"
    );
}

// trace:STORY-4648 | ai:claude
const STORY_4648_DAMAGED: [&str; 4] = [
    "FAQ = [",
    "FAQ = \"many\"\n",
    "FAQ = -1\n",
    "<<<<<<< HEAD\nFAQ = 7\n=======\nFAQ = 9\n>>>>>>> theirs\n",
];

fn story_4648_pending(f: &Fixture, ids: &[&str]) {
    let store = f.repo.join(".aida-store");
    for id in ids {
        let mut req = aida_core::Requirement::new(format!("pending {id}"), String::new());
        req.req_type = aida_core::RequirementType::Task;
        req.spec_id = Some(id.to_string());
        aida_core::object_store::write_object(&store.join("objects"), &req).unwrap();
    }
    ok("seed", git(&store, &["add", "objects"]));
    ok("commit", git(&store, &["commit", "-qm", "pending"]));
}

fn story_4648_counters(f: &Fixture, text: &str) {
    let store = f.repo.join(".aida-store");
    std::fs::write(store.join("registry/agreed_counters.toml"), text).unwrap();
    ok("stage", git(&store, &["add", "registry"]));
    ok("commit", git(&store, &["commit", "-qm", "counters"]));
}

fn story_4648_agreed(f: &Fixture, id: &str) -> Option<String> {
    let objects = f.repo.join(".aida-store/objects");
    aida_core::object_store::read_object(&objects, id)
        .unwrap()
        .agreed_id
}

/// The backfill numbers a task with a custom local prefix (`SEC-<node>-N`)
/// above a shared block in use, through the real `aida doctor` command.
#[test]
fn story_4648_floor_backfill_reserves_the_custom_prefix() {
    let f = node_with(true, "blocks:\n- node_id: '1'\n  owner: o\n  hostname: h\n  type_prefix: '*'\n  range_start: 1\n  range_end: 3000\n  next: 11\n  allocated_at: 2026-01-01T00:00:00Z\n");
    let ids = [
        "SEC-b6b1278890774ef993d2ebc327862470-7",
        "SEC-b6b1278890774ef993d2ebc327862470-8",
    ];
    story_4648_pending(&f, &ids);
    ok(
        "backfill",
        aida(&f, &["doctor", "--fix", "agreed-ids", "--yes"]),
    );
    assert_eq!(story_4648_agreed(&f, ids[0]).as_deref(), Some("SEC-3001"));
    assert_eq!(story_4648_agreed(&f, ids[1]).as_deref(), Some("SEC-3002"));
}

/// A damaged counters file refuses a claim and the backfill, naming the way
/// out and never deleting; nothing is written. After the repair both run,
/// and the claim starts above the higher of two keys in different case.
#[test]
fn story_4648_floor_damaged_counters_refuse_claim_and_backfill() {
    // A ledger block of the backfill opens the claim gate, so the claim
    // reads the counters only through its own floor.
    let f = node_with(true, "blocks:\n- node_id: '1'\n  owner: aida-backfill-agreed-ids\n  hostname: h\n  type_prefix: BUG\n  range_start: 1\n  range_end: 10\n  next: 1\n  allocated_at: 2026-01-01T00:00:00Z\n");
    seed_remote(&f);
    let local = "TASK-b6b1278890774ef993d2ebc327862470-7";
    story_4648_pending(&f, &[local]);
    let store = f.repo.join(".aida-store");
    let read = |rel: &str| std::fs::read(store.join(rel)).unwrap();
    for damaged in STORY_4648_DAMAGED {
        story_4648_counters(&f, damaged);
        let blocks = read("registry/blocks.yaml");
        for args in [
            &["db", "block", "claim", "--type", "FAQ", "--size", "10"][..],
            &["doctor", "--fix", "agreed-ids", "--yes"],
        ] {
            let out = aida(&f, args);
            let said = format!(
                "{}{}",
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&out.stderr)
            );
            assert!(!out.status.success(), "{args:?} {damaged:?}: {said}");
            assert!(said.contains("agreed_counters.toml"), "{said}");
            assert!(said.contains("history"), "{said}");
            assert!(!said.contains("delete"), "{said}");
            assert_eq!(read("registry/agreed_counters.toml"), damaged.as_bytes());
            assert_eq!(read("registry/blocks.yaml"), blocks);
            assert_eq!(story_4648_agreed(&f, local), None);
        }
    }
    story_4648_counters(&f, "faq = 500\nFAQ = 400\n");
    ok(
        "claim",
        aida(
            &f,
            &["db", "block", "claim", "--type", "FAQ", "--size", "10"],
        ),
    );
    assert!(
        blocks_yaml(&f).contains("range_start: 501"),
        "{}",
        blocks_yaml(&f)
    );
    ok(
        "backfill",
        aida(&f, &["doctor", "--fix", "agreed-ids", "--yes"]),
    );
    assert!(story_4648_agreed(&f, local).is_some());
}

/// `aida add` with numbers left in its block does not read the counters:
/// a damaged file does not stop it, and the spec gets its block number.
#[test]
fn story_4648_floor_add_with_numbers_left_ignores_damaged_counters() {
    let f = node_with(true, "blocks:\n- node_id: '1'\n  owner: o\n  hostname: h\n  type_prefix: FAQ\n  range_start: 1\n  range_end: 100\n  next: 1\n  allocated_at: 2026-01-01T00:00:00Z\n");
    for (n, damaged) in STORY_4648_DAMAGED.iter().enumerate() {
        story_4648_counters(&f, damaged);
        let id = added_id(&ok("add", add_faq(&f, &format!("q{n}"))));
        assert_eq!(id, format!("FAQ-{}", n + 1));
    }
}

/// A clone without a work binding numbers a review entry as before: its
/// dispenser counts plain numbers, so the entry keeps the block.
// trace:STORY-4655 | ai:claude
#[test]
fn story_4655_unbound_clone_numbers_a_review_entry_as_before() {
    let fixture = legacy_per_type_node();
    let store = fixture.repo.join(".aida-store");
    assert!(aida_core::work_binding::load(&store).unwrap().is_none());
    let id = added_id(&ok(
        "aida add review entry",
        aida(
            &fixture,
            &[
                "add",
                "--type",
                "story",
                "--title",
                "Review PR-7: x",
                "--tags",
                "review-entry",
            ],
        ),
    ));
    assert!(is_short(&id, "STORY"), "{id}");
}
