//! Candidate-binary coverage of clone-local allocation, without real HOME writes.
// trace:BUG-2017 | ai:codex
#[allow(dead_code)]
#[path = "../../aida-testkit/src/test_exec.rs"]
mod test_exec;
#[path = "support/test_git.rs"]
mod test_git;
use std::{
    fs,
    io::Write,
    path::PathBuf,
    process::{Command, Output, Stdio},
};

struct Fixture {
    _dir: tempfile::TempDir,
    root: PathBuf,
    home: PathBuf,
    store: PathBuf,
}
impl Fixture {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("project");
        let home = dir.path().join("home");
        fs::create_dir_all(&root).unwrap();
        fs::create_dir_all(&home).unwrap();
        let f = Self {
            store: root.join(".aida-store"),
            root,
            home,
            _dir: dir,
        };
        f.git(&["init", "-q", "-b", "main"]);
        f.git(&["commit", "--allow-empty", "-qm", "project"]);
        f.git(&["checkout", "-q", "--orphan", "aida-store"]);
        f.git(&["commit", "--allow-empty", "-qm", "store"]);
        f.git(&["checkout", "-q", "main"]);
        f.git(&[
            "worktree",
            "add",
            "-q",
            f.store.to_str().unwrap(),
            "aida-store",
        ]);
        fs::create_dir_all(f.root.join(".aida")).unwrap();
        fs::write(
            f.root.join(".aida/config.toml"),
            "[store]\nmode='distributed'\nstore_path='.aida-store'\n",
        )
        .unwrap();
        fs::create_dir_all(f.store.join(".aida")).unwrap();
        fs::write(
            f.store.join(".aida/node.toml"),
            "node_id='7'\nuser_id=0\nhostname=''\nregistered_at='2026-01-01T00:00:00Z'\n",
        )
        .unwrap();
        f
    }
    fn command(&self, git: bool, args: &[&str]) -> Command {
        let mut cmd = if git {
            test_git::git_command()
        } else {
            Command::new(env!("CARGO_BIN_EXE_aida"))
        };
        cmd.args(args);
        self.configure(cmd)
    }
    fn configure(&self, mut cmd: Command) -> Command {
        for (key, _) in std::env::vars_os() {
            if key.to_string_lossy().starts_with("AIDA_")
                || key.to_string_lossy().starts_with("GIT_")
            {
                cmd.env_remove(key);
            }
        }
        cmd.current_dir(&self.root)
            .env("HOME", &self.home)
            .env("XDG_CONFIG_HOME", self.home.join("config"))
            .env("XDG_CACHE_HOME", self.home.join("cache"))
            .env("XDG_STATE_HOME", self.home.join("state"))
            .env("AIDA_TELEMETRY", "0")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", self.home.join("gitconfig"))
            .env("GIT_AUTHOR_NAME", "Fixture")
            .env("GIT_COMMITTER_NAME", "Fixture")
            .env("GIT_AUTHOR_EMAIL", "fixture@example.invalid")
            .env("GIT_COMMITTER_EMAIL", "fixture@example.invalid");
        cmd
    }
    fn git(&self, args: &[&str]) -> String {
        let out = self.command(true, args).output().unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8(out.stdout).unwrap().trim().into()
    }
    fn aida(&self, args: &[&str]) -> Output {
        self.command(false, args).output().unwrap()
    }
    fn objects(&self) -> Vec<aida_core::Requirement> {
        aida_core::object_store::list_objects(&self.store.join("objects"))
            .unwrap()
            .into_iter()
            .map(|(sid, _)| {
                aida_core::object_store::read_object(&self.store.join("objects"), &sid).unwrap()
            })
            .collect()
    }
}
#[test]
fn bug_2017_cli_local_and_global_refusals() {
    let f = Fixture::new();
    // Positive migration requires a complete original node/provider pair.
    fs::write(
        f.store.join(".aida/dispenser.toml"),
        "[mode.Distributed]\nnode_id='7'\n[sequences]\n",
    )
    .unwrap();
    // Simulate a cached/imported global block: WORK must ignore it, and an
    // explicit claim refusal must not advance or rewrite its consumption.
    let blocks_path = f.store.join("registry/blocks.yaml");
    fs::create_dir_all(blocks_path.parent().unwrap()).unwrap();
    let mut blocks = aida_core::BlockRegistry::default();
    blocks.blocks.push(aida_core::AgreedIdBlock {
        node_id: "7".into(),
        owner: "fixture".into(),
        hostname: "fixture".into(),
        type_prefix: "BUG".into(),
        range_start: 500,
        range_end: 599,
        next: 500,
        allocated_at: chrono::Utc::now(),
        pool_id: None,
    });
    let incoming = f._dir.path().join("incoming-blocks.yaml");
    blocks.save(&incoming).unwrap();
    let cached = fs::read_to_string(incoming).unwrap();
    fs::write(&blocks_path, &cached).unwrap();
    f.git(&[
        "-C",
        f.store.to_str().unwrap(),
        "add",
        "registry/blocks.yaml",
    ]);
    f.git(&[
        "-C",
        f.store.to_str().unwrap(),
        "commit",
        "-qm",
        "imported cached block",
    ]);
    let status = f.aida(&["node", "team", "--format", "json"]);
    assert!(
        status.status.success(),
        "{}",
        format!(
            "{}{}",
            String::from_utf8_lossy(&status.stdout),
            String::from_utf8_lossy(&status.stderr)
        )
    );
    let json: serde_json::Value = serde_json::from_slice(&status.stdout).unwrap();
    assert_eq!(json["allocation"]["authoritative"], false);
    let add = f.aida(&["add", "--title", "generic fixture defect", "--type", "bug"]);
    assert!(
        add.status.success(),
        "{}{}",
        String::from_utf8_lossy(&add.stdout),
        String::from_utf8_lossy(&add.stderr)
    );
    let reqs = f.objects();
    assert_eq!(reqs.len(), 1);
    // trace:BUG-2017 | ai:codex — registered legacy CLI state migrates once.
    let binding = aida_core::work_binding::load(&f.store).unwrap().unwrap();
    assert_eq!(binding.node_id.len(), 32);
    assert_eq!(
        reqs[0].spec_id.as_deref(),
        Some(format!("BUG-{}-001", binding.node_id).as_str())
    );
    assert!(reqs[0].agreed_id.is_none());
    let counter_path = aida_core::work_binding::counter_path(&f.store).unwrap();
    let counter = fs::read(&counter_path).unwrap();
    let head = f.git(&["rev-parse", "aida-store"]);
    let block = f.aida(&["db", "block", "claim", "--type", "BUG", "--size", "10"]);
    assert!(!block.status.success());
    assert_eq!(fs::read(&counter_path).unwrap(), counter);
    assert_eq!(f.git(&["rev-parse", "aida-store"]), head);
    assert_eq!(fs::read_to_string(blocks_path).unwrap(), cached);
}
#[test]
fn bug_2017_cli_blocks_only_refuses_before_counter_or_object_write() {
    let f = Fixture::new();
    fs::write(f.root.join(".aida/config.toml"), "[store]\nmode='distributed'\nstore_path='.aida-store'\n[id_format]\npolicy='blocks-only'\n").unwrap();
    let out = f.aida(&["add", "--title", "must refuse", "--type", "bug"]);
    assert!(!out.status.success());
    assert!(f.objects().is_empty());
    assert!(!f.store.join(".aida/dispenser.toml").exists());
    assert!(aida_core::work_binding::load(&f.store).unwrap().is_none());
    assert!(!aida_core::work_binding::counter_path(&f.store)
        .unwrap()
        .exists());
}
#[test]
fn bug_2017_mcp_uses_same_node_local_writer() {
    let f = Fixture::new();
    fs::write(
        f.store.join(".aida/dispenser.toml"),
        "[mode.Distributed]\nnode_id='7'\n[sequences]\n",
    )
    .unwrap();
    let mut child = f
        .command(false, &["mcp-serve"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    for request in [
        serde_json::json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2024-11-05","capabilities":{},"clientInfo":{"name":"fixture","version":"0"}}}),
        serde_json::json!({"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"add_requirement","arguments":{"title":"generic MCP fixture defect","description":"fixture","type":"bug","status":"draft"}}}),
        serde_json::json!({"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"add_requirement","arguments":{"title":"MCP generic requirement","description":"fixture","type":"functional","status":"draft"}}}),
    ] {
        writeln!(stdin, "{request}").unwrap();
    }
    drop(stdin);
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
    loop {
        if child.try_wait().unwrap().is_some() {
            break;
        }
        if std::time::Instant::now() >= deadline {
            child.kill().unwrap();
            let output = child.wait_with_output().unwrap();
            panic!(
                "MCP fixture timed out: {}",
                String::from_utf8_lossy(&output.stderr)
            );
        }
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    let out = child.wait_with_output().unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let reqs = f.objects();
    assert_eq!(reqs.len(), 2, "{}", String::from_utf8_lossy(&out.stdout));
    let binding = aida_core::work_binding::load(&f.store).unwrap().unwrap();
    assert_eq!(binding.node_id.len(), 32);
    let ids: std::collections::HashSet<_> =
        reqs.iter().map(|r| r.spec_id.clone().unwrap()).collect();
    assert_eq!(
        ids,
        std::collections::HashSet::from([
            format!("BUG-{}-001", binding.node_id),
            format!("FR-{}-001", binding.node_id),
        ])
    );
    assert!(reqs.iter().all(|r| r.agreed_id.is_none()));
}

#[test]
fn bug_2017_authority_is_shared_only_by_linked_worktrees_not_ordinary_clones() {
    let f = Fixture::new();
    fs::write(
        f.root.join(".git/aida-allocation.toml"),
        "version=1\nauthoritative=true\n",
    )
    .unwrap();
    let linked = f._dir.path().join("linked");
    f.git(&[
        "worktree",
        "add",
        "-q",
        "--detach",
        linked.to_str().unwrap(),
        "HEAD",
    ]);
    assert!(
        aida_core::allocation_authority::resolve(&linked)
            .unwrap()
            .authoritative
    );
    let cloned = f._dir.path().join("ordinary");
    f.git(&[
        "clone",
        "-q",
        "--no-local",
        f.root.to_str().unwrap(),
        cloned.to_str().unwrap(),
    ]);
    assert!(
        !aida_core::allocation_authority::resolve(&cloned)
            .unwrap()
            .authoritative
    );
}

// trace:BUG-3085 | ai:codex
#[test]
fn bug_3085_block_claim_preserves_pending_edit() {
    bug_3085_block_claim(false, false);
}

#[test]
fn bug_3085_block_claim_refuses_edited_registry() {
    bug_3085_block_claim(true, false);
}

#[test]
fn bug_3085_r2_checks_block_publication_on_hub() {
    bug_3085_block_claim(true, true);
    bug_3085_block_claim(true, false);
}

fn bug_3085_block_claim(edit_registry: bool, publish_claim: bool) {
    bug_3085_claim_fixture(edit_registry, publish_claim, false);
}

#[test]
fn bug_3085_own_block_claim_keeps_foreign_files() {
    bug_3085_claim_fixture(false, false, true);
}

#[test]
fn bug_3085_own_clean_refusal_falls_back() {
    use std::os::unix::fs::PermissionsExt;
    for replacement in [false, true] {
        let f = bug_3085_hub(false, false, Some(replacement));
        // Origin refuses every block claim and takes everything else.
        let hooks = f._dir.path().join("hub.git/hooks");
        fs::remove_file(hooks.join("update")).unwrap();
        let hook = hooks.join("pre-receive");
        fs::write(&hook, "#!/bin/sh\nwhile read old new ref; do\n  if git log -1 --format=%s \"$new\" | grep -q claim; then echo refused >> refused; exit 1; fi\ndone\n").unwrap();
        fs::set_permissions(&hook, fs::Permissions::from_mode(0o700)).unwrap();
        let store = f.store.to_str().unwrap();
        let before = f.git(&["-C", store, "rev-parse", "HEAD"]);
        let blocks = f.store.join("registry/blocks.yaml");
        let bytes = fs::read(&blocks).unwrap();
        let out = f.aida(&["add", "--type", "faq", "--title", "Clean refusal"]);
        let error = String::from_utf8_lossy(&out.stderr);
        assert!(out.status.success(), "{error}");
        assert!(f._dir.path().join("hub.git/refused").exists(), "{error}");
        let objects = f.objects();
        assert_eq!(objects.len(), 1);
        assert!(objects[0].spec_id.as_deref().unwrap().starts_with("FAQ-7-"));
        assert!(objects[0].agreed_id.is_none());
        let range = format!("{before}..HEAD");
        let subjects = f.git(&["-C", store, "log", "--format=%s", &range]);
        assert!(!subjects.contains("claim"), "{subjects}");
        assert_eq!(fs::read(&blocks).unwrap(), bytes);
        assert!(f
            .git(&[
                "-C",
                store,
                "status",
                "--porcelain",
                "--",
                "registry/blocks.yaml"
            ])
            .is_empty());
    }
}

fn bug_3085_hub(edit_registry: bool, publish_claim: bool, spent: Option<bool>) -> Fixture {
    use std::os::unix::fs::PermissionsExt;
    let f = Fixture::new();
    test_git::enroll_synthetic_home(&f.store);
    let hub = f._dir.path().join("hub.git");
    let peer = f._dir.path().join("peer");
    let hub_path = hub.to_str().unwrap();
    let peer_path = peer.to_str().unwrap();
    let store = f.store.to_str().unwrap();
    f.git(&["init", "--bare", "-q", "-b", "aida-store", hub_path]);
    f.git(&["remote", "add", "origin", hub_path]);
    let file = f.store.join("seed.txt");
    fs::write(&file, "seed\n").unwrap();
    f.git(&["-C", store, "add", "seed.txt"]);
    if let Some(replacement) = spent {
        let config = f.root.join(".aida/config.toml");
        let original = fs::read_to_string(&config).unwrap();
        fs::write(config, format!("{original}\n[id_format]\ncounter_scope='per-type'\npolicy='blocks-then-fallback'\n[block_allocation.faq]\nauto_claim_size=50\n")).unwrap();
        let mut registry = aida_core::BlockRegistry::default();
        if replacement {
            registry.claim_block("7".into(), "owner".into(), "host".into(), "FAQ".into(), 2);
            registry.blocks[0].next = 3;
        }
        registry
            .save(&f.store.join("registry/blocks.yaml"))
            .unwrap();
        f.git(&["-C", store, "add", "registry/blocks.yaml"]);
    }
    f.git(&["-C", store, "commit", "-qm", "seed"]);
    f.git(&["push", "-q", "origin", "aida-store"]);
    f.git(&["clone", "-q", "--no-local", hub_path, peer_path]);
    if !publish_claim {
        f.git(&["-C", peer_path, "commit", "--allow-empty", "-qm", "peer"]);
        f.git(&[
            "-C",
            peer_path,
            "push",
            "-q",
            "origin",
            "HEAD:refs/heads/peer",
        ]);
    }
    let hook = hub.join("hooks/update");
    let publish = if publish_claim {
        r#"(
  unset $(git rev-parse --local-env-vars)
  cd ../peer
  git -c maintenance.auto=false -c gc.auto=0 fetch -q ../project/.aida-store HEAD
  git checkout -q --detach FETCH_HEAD
  git -c maintenance.auto=false -c gc.auto=0 commit --allow-empty -qm 'peer on top of claim'
  git -c maintenance.auto=false -c gc.auto=0 push -q origin HEAD:refs/heads/peer
)"#
    } else {
        ""
    };
    let on_push = if edit_registry {
        "echo '# pending edit' >> ../project/.aida-store/registry/blocks.yaml"
    } else {
        ""
    };
    fs::write(&hook, format!(
        "#!/bin/sh\nset -eu\nif test \"$1\" = refs/heads/peer; then exit 0; fi\necho push >> pushes\nif test ! -f moved; then\n  touch moved\n  {on_push}\n  {publish}\n  git update-ref \"$1\" refs/heads/peer \"$2\"\nfi\n"
    )).unwrap();
    fs::set_permissions(&hook, fs::Permissions::from_mode(0o700)).unwrap();
    f
}

fn bug_3085_claim_fixture(edit_registry: bool, publish_claim: bool, stage_foreign: bool) {
    let f = bug_3085_hub(edit_registry, publish_claim, None);
    let hub = f._dir.path().join("hub.git");
    let peer = f._dir.path().join("peer");
    let hub_path = hub.to_str().unwrap();
    let peer_path = peer.to_str().unwrap();
    let store = f.store.to_str().unwrap();
    let file = f.store.join("seed.txt");
    let before = f.git(&["-C", store, "rev-parse", "HEAD"]);
    let edit = b"my pending edit\n\x00\xff";
    fs::write(&file, edit).unwrap();
    if stage_foreign {
        fs::write(f.store.join("new.txt"), b"new file\n").unwrap();
        f.git(&["-C", store, "add", "seed.txt", "new.txt"]);
    }
    let out = f.aida(&["db", "block", "claim", "--type", "FR", "--size", "50"]);
    let after = f.git(&["-C", store, "rev-parse", "HEAD"]);
    let bytes = fs::read(&file).unwrap();
    let output = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    eprintln!("aida db block claim --type FR --size 50\nBefore: {edit:?}\n{output}Exit: {:?}\nAfter: {bytes:?}\nHEAD: {before} -> {after}", out.status.code());
    assert_eq!(bytes, edit);
    if stage_foreign {
        assert_eq!(fs::read(f.store.join("new.txt")).unwrap(), b"new file\n");
        assert_eq!(
            f.git(&["--git-dir", hub_path, "ls-tree", "--name-only", "HEAD"]),
            "seed.txt"
        );
        assert_eq!(
            f.git(&["--git-dir", hub_path, "show", "HEAD:seed.txt"]),
            "seed"
        );
        assert!(!output.contains("staged"), "{output}");
    }
    assert!(out.status.code().is_some_and(|code| code != 0));
    if edit_registry {
        assert!(!output.contains("block is not published"), "{output}");
        assert!(
            output.contains("unknown whether the block is published"),
            "{output}"
        );
        let commands: Vec<_> = output
            .split('`')
            .filter(|part| part.starts_with("git -C ") && !part.ends_with(" status"))
            .collect();
        assert_eq!(commands.len(), 2, "{output}");
        assert!(commands[0].ends_with("fetch origin aida-store"), "{output}");
        assert!(
            commands[1].ends_with(&format!("merge-base --is-ancestor {after} FETCH_HEAD")),
            "{output}"
        );
        let run = |command: &str| {
            let mut words = command.split(' ');
            let program = words.next().unwrap();
            assert_eq!(program, "git", "{command}");
            let out = f
                .configure(Command::new(program))
                .args(words)
                .output()
                .unwrap();
            out.status.code().unwrap()
        };
        assert!(
            output.contains("this exact commit is published there")
                && output.contains("does not prove that the block is unpublished"),
            "{output}"
        );
        assert_eq!(run(commands[0]), 0);
        assert_eq!(run(commands[1]), if publish_claim { 0 } else { 1 });
        assert!(output.contains("registry/blocks.yaml"), "{output}");
        assert!(output.contains(&after[..10]), "{output}");
        assert!(!output.contains("retrying"), "{output}");
        assert_eq!(f.git(&["-C", store, "rev-parse", "HEAD~1"]), before);
        assert!(fs::read_to_string(f.store.join("registry/blocks.yaml"))
            .unwrap()
            .ends_with("# pending edit\n"));
    } else {
        assert!(output.contains("pending store changes"), "{output}");
        assert_eq!(after, before);
    }
    assert_eq!(fs::read_to_string(hub.join("pushes")).unwrap(), "push\n");
    assert_eq!(
        f.git(&["--git-dir", hub_path, "rev-parse", "aida-store"]),
        f.git(&["-C", peer_path, "rev-parse", "HEAD"])
    );
}

// trace:BUG-3085 | ai:claude
fn bug_3085_add_outcome(f: &Fixture, title: &str) -> (bool, String) {
    let out = f.aida(&["add", "--type", "faq", "--title", title]);
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let store = f.store.to_str().unwrap();
    let log = f.git(&["-C", store, "log", "--format=%h %s", "-6"]);
    let status = f.git(&["-C", store, "status", "--short"]);
    eprintln!(
        "aida add {title}: {:?}\n{text}\nLOG:\n{log}\nSTATUS:\n{status}",
        out.status.code()
    );
    (out.status.success(), text)
}

fn bug_3085_last_next(f: &Fixture) -> u32 {
    let blocks = f.store.join("registry/blocks.yaml");
    let registry = aida_core::BlockRegistry::load(&blocks).unwrap();
    registry.blocks.last().map_or(0, |b| b.next)
}

fn bug_3085_node_aware(f: &Fixture, count: usize) {
    let objects = f.objects();
    assert_eq!(objects.len(), count);
    let last = objects.iter().find(|r| r.agreed_id.is_none()).unwrap();
    assert!(last.spec_id.as_deref().unwrap().starts_with("FAQ-7-"));
}

/// (a) A refused claim push whose rollback is refused over an edit of
/// registry/blocks.yaml: `aida add` stops, keeps edit and claim commit, files
/// nothing; the next add does not spend the unpublished block. Once the claim
/// is on the hub, the same block is spent.
#[cfg(target_os = "linux")]
#[test]
fn bug_3085_add_stops_when_rollback_refused() {
    for replacement in [false, true] {
        let f = bug_3085_hub(true, false, Some(replacement));
        let store = f.store.to_str().unwrap();
        let blocks = f.store.join("registry/blocks.yaml");
        let before = f.git(&["-C", store, "rev-parse", "HEAD"]);
        let (ok, text) = bug_3085_add_outcome(&f, "First attempt");
        assert!(!ok, "{text}");
        assert!(text.contains("registry/blocks.yaml"), "{text}");
        assert!(f.objects().is_empty(), "{text}");
        let ancestor = f
            .command(
                true,
                &[
                    "-C",
                    store,
                    "merge-base",
                    "--is-ancestor",
                    &before,
                    "HEAD~1",
                ],
            )
            .status()
            .unwrap();
        assert!(ancestor.success(), "{text}");
        let subject = f.git(&["-C", store, "log", "-1", "--format=%s"]);
        let kind = if replacement { "replacement" } else { "first" };
        assert!(subject.contains(&format!("claim {kind} FAQ-")), "{subject}");
        let saved = f.git(&["-C", store, "show", "HEAD:registry/blocks.yaml"]);
        assert_eq!(
            fs::read_to_string(&blocks).unwrap(),
            format!("{saved}\n# pending edit\n")
        );
        let record = f.git(&["for-each-ref", "refs/aida/refused-claim/"]);
        assert_eq!(record.lines().count(), 1, "{record}");
        let head = f.git(&["-C", store, "rev-parse", "HEAD"]);
        assert!(record.starts_with(&head), "{record}");
        // The edit is saved elsewhere; the claim commit stays unpublished.
        fs::write(&blocks, format!("{saved}\n")).unwrap();
        let next = bug_3085_last_next(&f);
        let (ok, text) = bug_3085_add_outcome(&f, "Second attempt");
        assert!(ok, "{text}");
        assert!(text.contains("`origin`"), "{text}");
        bug_3085_node_aware(&f, 1);
        assert_eq!(bug_3085_last_next(&f), next);
        f.git(&["-C", store, "add", "-A"]);
        f.git(&[
            "-C",
            store,
            "commit",
            "-q",
            "--allow-empty",
            "-m",
            "settled",
        ]);
        f.git(&[
            "-C",
            store,
            "pull",
            "-q",
            "--rebase",
            "origin",
            "aida-store",
        ]);
        f.git(&["-C", store, "push", "-q", "origin", "aida-store"]);
        let (ok, text) = bug_3085_add_outcome(&f, "Third attempt");
        assert!(ok, "{text}");
        let objects = f.objects();
        let short = objects.iter().filter(|r| r.agreed_id.is_some()).count();
        assert_eq!((objects.len(), short), (2, 1), "{text}");
        assert_eq!(bug_3085_last_next(&f), next + 1);
    }
}

/// A refill is stopped while an older block of the same type, which is not
/// pushed either, has one number left: that number is still spent, although
/// the claim commit has the older block too. The refill's own block is not.
/// `*` is the block of the counter all types share.
#[cfg(target_os = "linux")]
#[test]
fn bug_3085_add_spends_only_an_older_block_after_a_stop() {
    for (typ, scope) in [("FAQ", "per-type"), ("*", "global")] {
        let f = bug_3085_hub(true, false, Some(false));
        let store = f.store.to_str().unwrap();
        let config = f.root.join(".aida/config.toml");
        let text = fs::read_to_string(&config)
            .unwrap()
            .replace("'per-type'", &format!("'{scope}'"))
            .replace(
                "[block_allocation.faq]",
                &format!("[block_allocation.\"{typ}\"]"),
            );
        fs::write(
            &config,
            format!("{text}auto_claim=true\nauto_claim_threshold=20\n"),
        )
        .unwrap();
        let blocks = f.store.join("registry/blocks.yaml");
        let mut registry = aida_core::BlockRegistry::load(&blocks).unwrap();
        registry.claim_block("7".into(), "owner".into(), "host".into(), typ.into(), 5);
        registry.blocks[0].next = registry.blocks[0].range_end;
        registry.save(&blocks).unwrap();
        f.git(&["-C", store, "commit", "-qam", "older block, not pushed"]);
        let (ok, text) = bug_3085_add_outcome(&f, "Refill refused");
        assert!(!ok, "{typ}: {text}");
        assert!(!text.contains("could not be recorded"), "{typ}: {text}");
        assert!(f.objects().is_empty(), "{typ}: {text}");
        let record = f.git(&["for-each-ref", "refs/aida/refused-claim/"]);
        assert_eq!(record.lines().count(), 1, "{typ}: {record}");
        let saved = f.git(&["-C", store, "show", "HEAD:registry/blocks.yaml"]);
        fs::write(&blocks, format!("{saved}\n")).unwrap();
        // Without sync, so that the claim stays unpublished for both adds.
        for (n, title) in ["Older block", "Refused block"].into_iter().enumerate() {
            let out = f
                .command(false, &["add", "--type", "faq", "--title", title])
                .env("AIDA_ADD_NO_REMOTE_SYNC", "1")
                .output()
                .unwrap();
            assert!(out.status.success(), "{typ}: {out:?}");
            let objects = f.objects();
            let short = objects.iter().filter(|r| r.agreed_id.is_some()).count();
            assert_eq!((objects.len(), short), (n + 1, 1), "{typ}: {out:?}");
        }
        let registry = aida_core::BlockRegistry::load(&blocks).unwrap();
        let [older, refused] = &registry.blocks[..] else {
            panic!("{registry:?}");
        };
        assert_eq!(
            (older.next, refused.next),
            (older.range_end + 1, refused.range_start)
        );
    }
}

#[cfg(target_os = "linux")]
fn bug_3085_with_new_block(blocks: &std::path::Path, pending: &std::path::Path) {
    let mut registry = aida_core::BlockRegistry::load(blocks).unwrap();
    registry.claim_block("7".into(), "owner".into(), "host".into(), "FAQ".into(), 50);
    registry.save(pending).unwrap();
}

/// Somebody replaces registry/blocks.yaml by `pending` while the store asks
/// origin, once, after the refused claim push; with `staged` also in the index.
#[cfg(target_os = "linux")]
fn bug_3085_edit_on_fetch(f: &Fixture, pending: &std::path::Path, staged: bool) {
    let stage = if staged {
        format!(
            "(unset $(git rev-parse --local-env-vars); git -C '{}' add registry/blocks.yaml)",
            f.store.display()
        )
    } else {
        String::new()
    };
    let wrapper = f._dir.path().join("upload-pack");
    fs::write(&wrapper, format!(
        "#!/bin/sh\nif test -e '{hub}/refused' && test ! -f '{hub}/edited'; then\n  touch '{hub}/edited'\n  cat '{pending}' > '{blocks}'\n  {stage}\nfi\nexec git upload-pack \"$@\"\n",
        hub = f._dir.path().join("hub.git").display(),
        pending = pending.display(),
        blocks = f.store.join("registry/blocks.yaml").display()
    ))
    .unwrap();
    test_exec::mark_executable(&wrapper);
    let wrapper = wrapper.to_str().unwrap();
    f.git(&["config", "remote.origin.uploadpack", wrapper]);
}

/// (b) The claim commit was taken back and the next pull is refused over
/// another edit: filed with a node-aware ID, the edit kept byte for byte, and
/// no claim of ours left. `late` edits registry/blocks.yaml after the
/// take-back (during the retry's fetch) instead of seed.txt before the add:
/// with a comment, or with a whole new block, which is not ours to spend.
/// `staged` late edits would go out with the new item's commit: nothing is
/// filed then, and file and index stay as they are.
/// Origin refuses the claim push only, so the spec's own push still lands:
/// a moved origin would refuse that publication retry over the kept edit.
#[cfg(target_os = "linux")]
fn bug_3085_add_after_take_back(replacement: bool, late: Option<bool>, staged: bool, policy: &str) {
    let f = bug_3085_hub(false, false, Some(replacement));
    let config = f.root.join(".aida/config.toml");
    let text = fs::read_to_string(&config).unwrap();
    fs::write(&config, text.replace("blocks-then-fallback", policy)).unwrap();
    let store = f.store.to_str().unwrap();
    let hub = f._dir.path().join("hub.git");
    fs::remove_file(hub.join("hooks/update")).unwrap();
    let hook = hub.join("hooks/pre-receive");
    // The first refusal edits seed.txt unless `late`: after the sync commit
    // `aida add` makes of pending changes, during the refused claim push.
    let on_refuse = if late.is_some() {
        ""
    } else {
        "test -f refused || cp ../edit.bin ../project/.aida-store/seed.txt; "
    };
    fs::write(&hook, format!("#!/bin/sh\nwhile read old new ref; do\n  if git log -1 --format=%s \"$new\" | grep -q claim; then {on_refuse}echo refused >> refused; exit 1; fi\ndone\n")).unwrap();
    test_exec::mark_executable(&hook);
    let blocks = f.store.join("registry/blocks.yaml");
    let seed = f.store.join("seed.txt");
    let before = f.git(&["-C", store, "rev-parse", "HEAD"]);
    let original = fs::read(&blocks).unwrap();
    let edit = b"my pending edit\n\x00\xff";
    let pending = f._dir.path().join("pending.yaml");
    if let Some(new_block) = late {
        if new_block {
            bug_3085_with_new_block(&blocks, &pending);
        } else {
            fs::write(&pending, [&original[..], b"# pending edit\n"].concat()).unwrap();
        }
        bug_3085_edit_on_fetch(&f, &pending, staged);
        if new_block {
            // Another hub's tracking ref records that block, so only the
            // take-back itself keeps it from being spent.
            let peer = f._dir.path().join("peer");
            let peer_path = peer.to_str().unwrap();
            fs::copy(&pending, peer.join("registry/blocks.yaml")).unwrap();
            f.git(&["-C", peer_path, "commit", "-qam", "their block"]);
            let refspec = "HEAD:refs/remotes/other/aida-store";
            f.git(&["fetch", "-q", peer_path, refspec]);
        }
    } else {
        fs::write(f._dir.path().join("edit.bin"), edit).unwrap();
    }
    let (ok, text) = bug_3085_add_outcome(&f, "After take-back");
    assert_eq!(ok, policy != "blocks-only" && !staged, "{text}");
    assert!(hub.join("refused").exists(), "{text}");
    if ok {
        bug_3085_node_aware(&f, 1);
    } else {
        assert!(f.objects().is_empty(), "{text}");
    }
    if late.is_some() {
        assert!(hub.join("edited").exists(), "{text}");
        assert_eq!(fs::read(&blocks).unwrap(), fs::read(&pending).unwrap());
        let committed = f.git(&["-C", store, "show", "HEAD:registry/blocks.yaml"]);
        assert_eq!(committed, String::from_utf8_lossy(&original).trim());
        let index = f.git(&["-C", store, "show", ":registry/blocks.yaml"]);
        if staged {
            assert!(text.contains("registry/blocks.yaml"), "{text}");
            assert!(text.contains("ommit or unstage them"), "{text}");
            assert_eq!(index, fs::read_to_string(&pending).unwrap().trim());
        } else {
            assert_eq!(index, committed);
        }
        let hub_tree = f.git(&[
            "--git-dir",
            hub.to_str().unwrap(),
            "show",
            "aida-store:registry/blocks.yaml",
        ]);
        assert_eq!(hub_tree, committed);
    } else {
        assert_eq!(fs::read(&seed).unwrap(), edit);
        assert_eq!(fs::read(&blocks).unwrap(), original);
    }
    let range = format!("{before}..HEAD");
    let subjects = f.git(&["-C", store, "log", "--format=%s", &range]);
    assert!(!subjects.contains("claim"), "{subjects}");
}

#[cfg(target_os = "linux")]
#[test]
fn bug_3085_add_keeps_foreign_edit_after_take_back() {
    for replacement in [false, true] {
        bug_3085_add_after_take_back(replacement, None, false, "blocks-then-fallback");
    }
}

#[cfg(target_os = "linux")]
#[test]
fn bug_3085_add_keeps_late_registry_edit_without_clean_up() {
    for replacement in [false, true] {
        bug_3085_add_after_take_back(replacement, Some(false), false, "blocks-then-fallback");
    }
}

#[cfg(target_os = "linux")]
#[test]
fn bug_3085_add_does_not_spend_a_late_foreign_block() {
    for replacement in [false, true] {
        bug_3085_add_after_take_back(replacement, Some(true), false, "blocks-then-fallback");
        bug_3085_add_after_take_back(replacement, Some(true), false, "blocks-only");
    }
}

#[cfg(target_os = "linux")]
#[test]
fn bug_3085_add_stops_when_a_late_edit_is_staged() {
    for replacement in [false, true] {
        for new_block in [false, true] {
            bug_3085_add_after_take_back(
                replacement,
                Some(new_block),
                true,
                "blocks-then-fallback",
            );
        }
    }
}

/// (c) A clone that pushes the store to another hub than origin: its claim
/// is on that hub's tracking ref, not on origin's (which exists, stale).
#[cfg(target_os = "linux")]
fn bug_3085_add_via_push_hub(replacement: bool, policy: &str, push_hub: &str) {
    let f = Fixture::new();
    test_git::enroll_synthetic_home(&f.store);
    let store = f.store.to_str().unwrap();
    let origin = f._dir.path().join("hub.git");
    let gitlab = f._dir.path().join("gitlab.git");
    for (name, hub) in [("origin", &origin), (push_hub, &gitlab)] {
        let hub = hub.to_str().unwrap();
        f.git(&["init", "--bare", "-q", "-b", "aida-store", hub]);
        f.git(&["remote", "add", name, hub]);
    }
    let config = f.root.join(".aida/config.toml");
    let original = fs::read_to_string(&config).unwrap();
    fs::write(&config, format!("{original}\n[id_format]\ncounter_scope='per-type'\npolicy='{policy}'\n[block_allocation.faq]\nauto_claim_size=50\n")).unwrap();
    let mut registry = aida_core::BlockRegistry::default();
    if replacement {
        registry.claim_block("7".into(), "owner".into(), "host".into(), "FAQ".into(), 2);
        registry.blocks[0].next = 3;
    }
    registry
        .save(&f.store.join("registry/blocks.yaml"))
        .unwrap();
    f.git(&["-C", store, "add", "registry/blocks.yaml"]);
    f.git(&["-C", store, "commit", "-qm", "seed"]);
    f.git(&["push", "-q", "origin", "aida-store"]);
    f.git(&["push", "-q", push_hub, "aida-store"]);
    let key = f.root.canonicalize().unwrap();
    fs::create_dir_all(f.home.join(".aida")).unwrap();
    fs::write(
        f.home.join(".aida/store-local.toml"),
        format!(
            "[repo.\"{}\"]\npush_hubs = [\"{push_hub}\"]\n",
            key.display()
        ),
    )
    .unwrap();
    let stale = f.git(&["rev-parse", "refs/remotes/origin/aida-store"]);
    for n in 1..=2 {
        let (ok, text) = bug_3085_add_outcome(&f, &format!("Via hub {n}"));
        assert!(ok, "{text}");
        let objects = f.objects();
        assert_eq!(objects.len(), n, "{text}");
        assert!(objects.iter().all(|r| r.agreed_id.is_some()), "{text}");
        // As after a stop whose claim reached the push hub later.
        let blocks = f.store.join("registry/blocks.yaml");
        let registry = aida_core::BlockRegistry::load(&blocks).unwrap();
        let last = registry.blocks.last().unwrap();
        let record = format!(
            "refs/aida/refused-claim/FAQ-{}-{}",
            last.range_start, last.range_end
        );
        f.git(&["-C", store, "update-ref", &record, "HEAD"]);
    }
    assert_eq!(
        f.git(&["rev-parse", "refs/remotes/origin/aida-store"]),
        stale
    );
    let on_hub = f.git(&[
        "show",
        &format!("refs/remotes/{push_hub}/aida-store:registry/blocks.yaml"),
    ]);
    assert!(on_hub.contains("range_start"), "{on_hub}");
}

#[cfg(target_os = "linux")]
#[test]
fn bug_3085_add_counts_claim_on_push_hub() {
    for replacement in [false, true] {
        bug_3085_add_via_push_hub(replacement, "blocks-then-fallback", "gitlab");
        bug_3085_add_via_push_hub(replacement, "blocks-only", "gitlab");
    }
}

/// The same with a hub whose name has a slash.
#[cfg(target_os = "linux")]
#[test]
fn bug_3085_add_counts_claim_on_nested_push_hub() {
    for replacement in [false, true] {
        bug_3085_add_via_push_hub(replacement, "blocks-then-fallback", "team/gitlab");
        bug_3085_add_via_push_hub(replacement, "blocks-only", "team/gitlab");
    }
}

/// (d) A session that can not write the store's git folder leaves its claim
/// in the working file for the host to commit. It spends that block as
/// before, also when the store has other commits that are not pushed yet, and
/// when the host has committed the block and not pushed it.
#[cfg(target_os = "linux")]
#[test]
fn bug_3085_add_spends_a_claim_left_to_the_host() {
    use std::os::unix::fs::PermissionsExt;
    for (ahead, replacement) in [(false, false), (false, true), (true, false), (true, true)] {
        let f = bug_3085_hub(false, true, Some(replacement));
        let store = f.store.to_str().unwrap();
        fs::remove_file(f._dir.path().join("hub.git/hooks/update")).unwrap();
        let config = f.root.join(".aida/config.toml");
        let text = fs::read_to_string(&config).unwrap();
        fs::write(&config, text.replace("blocks-then-fallback", "blocks-only")).unwrap();
        if ahead {
            let blocks = f.store.join("registry/blocks.yaml");
            let text = fs::read_to_string(&blocks).unwrap();
            fs::write(&blocks, format!("{text}# not pushed yet\n")).unwrap();
            f.git(&["-C", store, "commit", "-qam", "not pushed yet"]);
        }
        let head = f.git(&["-C", store, "rev-parse", "HEAD"]);
        let git_objects = f.root.join(".git/objects");
        fs::set_permissions(&git_objects, fs::Permissions::from_mode(0o555)).unwrap();
        let adds = ["one", "two"].map(|title| bug_3085_add_outcome(&f, title));
        fs::set_permissions(&git_objects, fs::Permissions::from_mode(0o755)).unwrap();
        let [(first, first_text), (second, second_text)] = adds;
        assert!(first, "ahead={ahead} {first_text}");
        assert!(second, "ahead={ahead} {second_text}");
        let objects = f.objects();
        assert_eq!(objects.len(), 2);
        assert!(
            objects.iter().all(|r| r.agreed_id.is_some()),
            "{second_text}"
        );
        assert_eq!(f.git(&["-C", store, "rev-parse", "HEAD"]), head);
        f.git(&["-C", store, "add", "-A"]);
        f.git(&["-C", store, "commit", "-qm", "by the host"]);
        fs::set_permissions(&git_objects, fs::Permissions::from_mode(0o555)).unwrap();
        let (third, third_text) = bug_3085_add_outcome(&f, "three");
        fs::set_permissions(&git_objects, fs::Permissions::from_mode(0o755)).unwrap();
        assert!(third, "ahead={ahead} {third_text}");
        let objects = f.objects();
        assert_eq!(objects.len(), 3);
        assert!(
            objects.iter().all(|r| r.agreed_id.is_some()),
            "{third_text}"
        );
    }
}

/// (d) A store without any remote claims and spends its block as before, also
/// when it gets a remote later whose store does not have the claim yet.
#[test]
fn bug_3085_add_without_remote_spends_block() {
    let f = Fixture::new();
    test_git::enroll_synthetic_home(&f.store);
    let config = f.root.join(".aida/config.toml");
    let original = fs::read_to_string(&config).unwrap();
    fs::write(&config, format!("{original}\n[id_format]\ncounter_scope='per-type'\npolicy='blocks-only'\n[block_allocation.faq]\nauto_claim_size=50\n")).unwrap();
    aida_core::BlockRegistry::default()
        .save(&f.store.join("registry/blocks.yaml"))
        .unwrap();
    let store = f.store.to_str().unwrap();
    let before = f.git(&["-C", store, "rev-parse", "HEAD"]);
    for n in 1..=2 {
        let (ok, text) = bug_3085_add_outcome(&f, &format!("Offline {n}"));
        assert!(ok, "{text}");
        assert!(f.objects().iter().all(|r| r.agreed_id.is_some()), "{text}");
    }
    let hub = f._dir.path().join("hub.git");
    let hub = hub.to_str().unwrap();
    f.git(&["init", "--bare", "-q", "-b", "aida-store", hub]);
    f.git(&["remote", "add", "origin", hub]);
    let push = format!("{before}:refs/heads/aida-store");
    f.git(&["push", "-q", "origin", &push]);
    f.git(&["fetch", "-q", "origin"]);
    let out = f
        .command(
            false,
            &["add", "--type", "faq", "--title", "Before the first push"],
        )
        .env("AIDA_ADD_NO_REMOTE_SYNC", "1")
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    let objects = f.objects();
    assert_eq!(objects.len(), 3);
    assert!(objects.iter().all(|r| r.agreed_id.is_some()), "{out:?}");
}

// trace:BUG-3086 BUG-3098 | ai:claude
/// A clone (node 7) of a bare hub, with no hub declared and no root record.
/// Its `typ` blocks (`size`, `used`) are committed and on the hub.
#[cfg(target_os = "linux")]
fn bug_3086_clone(policy: &str, typ: &str, blocks: &[(u32, u32)], auto_claim: bool) -> Fixture {
    let f = Fixture::new();
    test_git::enroll_synthetic_home(&f.store);
    let store = f.store.to_str().unwrap();
    let hub = f._dir.path().join("hub.git");
    let hub = hub.to_str().unwrap();
    f.git(&["init", "--bare", "-q", "-b", "aida-store", hub]);
    f.git(&["remote", "add", "origin", hub]);
    let scope = if typ == "*" { "global" } else { "per-type" };
    let config = f.root.join(".aida/config.toml");
    let original = fs::read_to_string(&config).unwrap();
    fs::write(&config, format!("{original}\n[id_format]\ncounter_scope='{scope}'\npolicy='{policy}'\n[block_allocation.\"{typ}\"]\nauto_claim={auto_claim}\nauto_claim_size=50\nauto_claim_threshold=20\n")).unwrap();
    let mut registry = aida_core::BlockRegistry::default();
    for &(size, used) in blocks {
        let block =
            registry.claim_block("7".into(), "owner".into(), "host".into(), typ.into(), size);
        registry.blocks.last_mut().unwrap().next = block.range_start + used;
    }
    registry
        .save(&f.store.join("registry/blocks.yaml"))
        .unwrap();
    f.git(&["-C", store, "add", "registry/blocks.yaml"]);
    f.git(&["-C", store, "commit", "-qm", "seed"]);
    f.git(&["push", "-q", "origin", "aida-store"]);
    f
}

/// Another clone (node 8) of the same hub, made before `a` adds anything.
#[cfg(target_os = "linux")]
fn bug_3086_peer(a: &Fixture) -> Fixture {
    let b = Fixture::new();
    test_git::enroll_synthetic_home(&b.store);
    fs::copy(
        a.root.join(".aida/config.toml"),
        b.root.join(".aida/config.toml"),
    )
    .unwrap();
    let hub = a._dir.path().join("hub.git");
    b.git(&["remote", "add", "origin", hub.to_str().unwrap()]);
    b.git(&["fetch", "-q", "origin"]);
    let store = b.store.to_str().unwrap();
    b.git(&["-C", store, "reset", "-q", "--hard", "origin/aida-store"]);
    fs::write(
        b.store.join(".aida/node.toml"),
        "node_id='8'\nuser_id=0\nhostname=''\nregistered_at='2026-01-01T00:00:00Z'\n",
    )
    .unwrap();
    b
}

/// The remote of `f` can be reached, or not.
#[cfg(target_os = "linux")]
fn bug_3086_reach(f: &Fixture, online: bool) {
    let name = if online {
        "hub.git"
    } else {
        "hub-unreachable.git"
    };
    let url = f._dir.path().join(name);
    f.git(&["remote", "set-url", "origin", url.to_str().unwrap()]);
}

/// The last block of `f` as `TYPE-first..last`, and its cursor.
#[cfg(target_os = "linux")]
fn bug_3086_last_block(f: &Fixture) -> (String, u32, u32) {
    let blocks = f.store.join("registry/blocks.yaml");
    let registry = aida_core::BlockRegistry::load(&blocks).unwrap();
    let b = registry.blocks.last().unwrap();
    let label = format!("{}-{}..{}", b.type_prefix, b.range_start, b.range_end);
    (label, b.range_start, b.next)
}

#[cfg(target_os = "linux")]
fn bug_3086_agreed(f: &Fixture, title: &str) -> Option<String> {
    let objects = f.objects();
    let found = objects.iter().find(|r| r.title == title).unwrap();
    found.agreed_id.clone()
}

/// The text of an add that took no number from the unpublished block `label`.
#[cfg(target_os = "linux")]
fn bug_3086_says_unpublished(text: &str, label: &str) {
    assert!(text.contains(label), "{text}");
    assert!(text.contains("is not published yet"), "{text}");
    assert!(text.contains("`aida push`"), "{text}");
    assert!(!text.contains("db block claim"), "{text}");
}

/// A crosses the threshold offline: the push of the refill fails and its
/// commit stays. Then the old block gives its last number.
#[cfg(target_os = "linux")]
fn bug_3086_unpublished_refill(a: &Fixture) {
    bug_3086_reach(a, false);
    let (ok, text) = bug_3085_add_outcome(a, "Refill offline");
    assert!(!ok, "{text}");
    assert!(text.contains("Push failed"), "{text}");
    let (ok, text) = bug_3085_add_outcome(a, "Old block");
    assert!(ok, "{text}");
    assert!(bug_3086_agreed(a, "Old block").is_some(), "{text}");
}

/// (a) and (h): the refill's claim is not spent offline; another clone that
/// claims the same range online gets its numbers alone.
#[cfg(target_os = "linux")]
fn bug_3086_refill_offline(typ: &str) {
    let a = bug_3086_clone("blocks-then-fallback", typ, &[(1, 0)], true);
    let b = bug_3086_peer(&a);
    bug_3086_unpublished_refill(&a);
    let (label, first, next) = bug_3086_last_block(&a);
    let (ok, after) = bug_3085_add_outcome(&a, "After the old block");
    assert!(ok, "{after}");
    if typ == "*" {
        let out = b.aida(&["db", "block", "claim", "--type", "*", "--size", "50"]);
        assert!(out.status.success(), "{out:?}");
    }
    let (ok, text) = bug_3085_add_outcome(&b, "Peer online");
    assert!(ok, "{text}");
    // The peer claimed the very range A holds unpublished.
    assert_eq!(bug_3086_last_block(&b).0, label, "{text}");
    let ids: Vec<_> = a
        .objects()
        .into_iter()
        .chain(b.objects())
        .filter_map(|r| r.agreed_id)
        .collect();
    let unique: std::collections::HashSet<_> = ids.iter().collect();
    assert_eq!(unique.len(), ids.len(), "{ids:?}");
    bug_3086_says_unpublished(&after, &label);
    bug_3085_node_aware(&a, 2);
    assert_eq!(next, first);
    assert_eq!(bug_3086_last_block(&a).2, first);
}

#[cfg(target_os = "linux")]
#[test]
fn bug_3086_refill_offline_is_not_spent() {
    bug_3086_refill_offline("FAQ");
}

#[cfg(target_os = "linux")]
#[test]
fn bug_3086_refill_offline_shared_counter_is_not_spent() {
    bug_3086_refill_offline("*");
}

/// (b) The first claim of a type offline: its push fails.
#[cfg(target_os = "linux")]
#[test]
fn bug_3086_first_claim_offline_is_not_spent() {
    let a = bug_3086_clone("blocks-then-fallback", "FAQ", &[], true);
    let b = bug_3086_peer(&a);
    bug_3086_reach(&a, false);
    let (ok, text) = bug_3085_add_outcome(&a, "First offline");
    assert!(ok, "{text}");
    assert!(text.contains("Push failed"), "{text}");
    bug_3085_node_aware(&a, 1);
    let (ok, text) = bug_3085_add_outcome(&a, "Second offline");
    assert!(ok, "{text}");
    assert!(a.objects().iter().all(|r| r.agreed_id.is_none()), "{text}");
    let (ok, text) = bug_3085_add_outcome(&b, "Peer online");
    assert!(ok, "{text}");
    assert_eq!(bug_3086_agreed(&b, "Peer online").as_deref(), Some("FAQ-1"));
}

/// (c) Once the claim is published, the next add takes the block's first
/// number.
#[cfg(target_os = "linux")]
#[test]
fn bug_3086_published_refill_is_spent_without_gap() {
    let a = bug_3086_clone("blocks-then-fallback", "FAQ", &[(1, 0)], true);
    bug_3086_unpublished_refill(&a);
    let (_, first, _) = bug_3086_last_block(&a);
    let (ok, text) = bug_3085_add_outcome(&a, "Still offline");
    assert!(ok, "{text}");
    bug_3086_reach(&a, true);
    let out = a.aida(&["push"]);
    assert!(out.status.success(), "{out:?}");
    let (ok, text) = bug_3085_add_outcome(&a, "Published");
    assert!(ok, "{text}");
    let id = bug_3086_agreed(&a, "Published");
    assert_eq!(id, Some(format!("FAQ-{first}")), "{text}");
}

/// (d) `blocks-only`: a refusal that names the block and the command that
/// publishes it; nothing is written.
#[cfg(target_os = "linux")]
#[test]
fn bug_3086_blocks_only_refuses_unpublished_refill() {
    let a = bug_3086_clone("blocks-only", "FAQ", &[(1, 0)], true);
    bug_3086_unpublished_refill(&a);
    let store = a.store.to_str().unwrap();
    let head = a.git(&["-C", store, "rev-parse", "HEAD"]);
    let blocks = fs::read(a.store.join("registry/blocks.yaml")).unwrap();
    let (label, first, _) = bug_3086_last_block(&a);
    let (ok, text) = bug_3085_add_outcome(&a, "Refused");
    assert!(!ok, "{text}");
    bug_3086_says_unpublished(&text, &label);
    assert!(!text.contains("has no"), "{text}");
    assert_eq!(a.objects().len(), 1, "{text}");
    assert_eq!(a.git(&["-C", store, "rev-parse", "HEAD"]), head);
    assert_eq!(
        fs::read(a.store.join("registry/blocks.yaml")).unwrap(),
        blocks
    );
    assert_eq!(bug_3086_last_block(&a).2, first);
}

/// (e, f, h) The last number of a published block, FAQ-5, is filed already
/// (as by an import), and the block's cursor still offers it. The block after
/// it is `refused` (its claim recorded as refused, not on the hub) or
/// published.
#[cfg(target_os = "linux")]
fn bug_3098_skip(typ: &str, policy: &str, refused: bool) -> (Fixture, bool, String) {
    let f = bug_3086_clone(policy, typ, &[(5, 4)], false);
    let (ok, text) = bug_3085_add_outcome(&f, "Filed before");
    assert!(ok, "{text}");
    assert_eq!(
        bug_3086_agreed(&f, "Filed before").as_deref(),
        Some("FAQ-5")
    );
    let store = f.store.to_str().unwrap();
    let path = f.store.join("registry/blocks.yaml");
    let mut registry = aida_core::BlockRegistry::load(&path).unwrap();
    registry.blocks[0].next = 5;
    registry.claim_block("7".into(), "owner".into(), "host".into(), typ.into(), 50);
    registry.save(&path).unwrap();
    f.git(&["-C", store, "commit", "-qam", "chore: claim the next block"]);
    if refused {
        let record = format!(
            "refs/aida/refused-claim/{}-6-55",
            typ.replace('*', "_GLOBAL")
        );
        f.git(&["-C", store, "update-ref", &record, "HEAD"]);
    } else {
        f.git(&["push", "-q", "origin", "aida-store"]);
    }
    let (ok, text) = bug_3085_add_outcome(&f, "After the skip");
    assert!(text.contains("FAQ-5"), "{text}");
    (f, ok, text)
}

#[cfg(target_os = "linux")]
fn bug_3098_skip_into_refused(typ: &str, policy: &str) {
    let (f, ok, text) = bug_3098_skip(typ, policy, true);
    assert_eq!(ok, policy != "blocks-only", "{text}");
    bug_3086_says_unpublished(&text, &format!("{typ}-6..55"));
    let objects = f.objects();
    assert!(objects
        .iter()
        .all(|r| r.title != "After the skip" || r.agreed_id.is_none()));
    assert_eq!(objects.len(), if ok { 2 } else { 1 }, "{text}");
    assert_eq!(bug_3086_last_block(&f).2, 6, "{text}");
}

#[cfg(target_os = "linux")]
#[test]
fn bug_3098_skip_into_refused_block_gives_node_local_id() {
    bug_3098_skip_into_refused("FAQ", "blocks-then-fallback");
}

#[cfg(target_os = "linux")]
#[test]
fn bug_3098_skip_into_refused_block_refuses_blocks_only() {
    bug_3098_skip_into_refused("FAQ", "blocks-only");
}

#[cfg(target_os = "linux")]
#[test]
fn bug_3098_skip_into_refused_shared_counter_block() {
    bug_3098_skip_into_refused("*", "blocks-then-fallback");
}

/// (f) The same skip into a published block: its first number.
#[cfg(target_os = "linux")]
#[test]
fn bug_3098_skip_into_published_block_gives_short_id() {
    let (f, ok, text) = bug_3098_skip("FAQ", "blocks-only", false);
    assert!(ok, "{text}");
    let id = bug_3086_agreed(&f, "After the skip");
    assert_eq!(id.as_deref(), Some("FAQ-6"), "{text}");
}

/// (g) A refused block first and a block that may be spent after it (claimed
/// offline, never refused): the number comes from the later one.
#[cfg(target_os = "linux")]
#[test]
fn bug_3098_refused_block_is_passed_over() {
    let f = bug_3086_clone("blocks-only", "FAQ", &[], false);
    let store = f.store.to_str().unwrap();
    let path = f.store.join("registry/blocks.yaml");
    let mut registry = aida_core::BlockRegistry::load(&path).unwrap();
    for _ in 0..2 {
        registry.claim_block("7".into(), "owner".into(), "host".into(), "FAQ".into(), 50);
    }
    registry.save(&path).unwrap();
    f.git(&["-C", store, "commit", "-qam", "chore: claim two blocks"]);
    f.git(&[
        "-C",
        store,
        "update-ref",
        "refs/aida/refused-claim/FAQ-1-50",
        "HEAD",
    ]);
    let out = f
        .command(false, &["add", "--type", "faq", "--title", "Passed over"])
        .env("AIDA_ADD_NO_REMOTE_SYNC", "1")
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    let id = bug_3086_agreed(&f, "Passed over");
    assert_eq!(id.as_deref(), Some("FAQ-51"), "{out:?}");
    let registry = aida_core::BlockRegistry::load(&path).unwrap();
    assert_eq!(registry.blocks[0].next, 1);
}

/// (i) `aida db block claim` while the remote can not be reached.
#[cfg(target_os = "linux")]
#[test]
fn bug_3086_explicit_claim_offline_is_not_spent() {
    let f = bug_3086_clone("blocks-then-fallback", "FAQ", &[], false);
    bug_3086_reach(&f, false);
    let out = f.aida(&["db", "block", "claim", "--type", "FAQ", "--size", "50"]);
    let text = format!("{out:?}");
    assert!(!out.status.success(), "{text}");
    assert!(text.contains("Push failed"), "{text}");
    let (label, first, _) = bug_3086_last_block(&f);
    let (ok, text) = bug_3085_add_outcome(&f, "Offline");
    assert!(ok, "{text}");
    bug_3086_says_unpublished(&text, &label);
    bug_3085_node_aware(&f, 1);
    bug_3086_reach(&f, true);
    let out = f.aida(&["push"]);
    assert!(out.status.success(), "{out:?}");
    let (ok, text) = bug_3085_add_outcome(&f, "Published");
    assert!(ok, "{text}");
    let id = bug_3086_agreed(&f, "Published");
    assert_eq!(id, Some(format!("FAQ-{first}")), "{text}");
}

/// (i) `aida db block claim` whose refused push can not be taken back
/// (somebody edits registry/blocks.yaml during the push).
#[cfg(target_os = "linux")]
#[test]
fn bug_3086_explicit_claim_refused_rollback_is_not_spent() {
    let f = bug_3085_hub(true, false, Some(false));
    let store = f.store.to_str().unwrap();
    let blocks = f.store.join("registry/blocks.yaml");
    let out = f.aida(&["db", "block", "claim", "--type", "FAQ", "--size", "50"]);
    let text = format!("{out:?}");
    assert!(!out.status.success(), "{text}");
    assert!(!text.contains("could not be recorded"), "{text}");
    let saved = f.git(&["-C", store, "show", "HEAD:registry/blocks.yaml"]);
    fs::write(&blocks, format!("{saved}\n")).unwrap();
    let (label, first, _) = bug_3086_last_block(&f);
    let (ok, text) = bug_3085_add_outcome(&f, "After the refusal");
    assert!(ok, "{text}");
    bug_3086_says_unpublished(&text, &label);
    bug_3085_node_aware(&f, 1);
    let out = f.aida(&["push"]);
    assert!(out.status.success(), "{out:?}");
    let (ok, text) = bug_3085_add_outcome(&f, "Published");
    assert!(ok, "{text}");
    let id = bug_3086_agreed(&f, "Published");
    assert_eq!(id, Some(format!("FAQ-{first}")), "{text}");
}

/// Sequence A: the first claim's push fails and the claim is taken back;
/// without a remote the next add claims the same range and spends it.
#[cfg(target_os = "linux")]
fn bug_3086_taken_back_then_local(typ: &str) {
    let f = bug_3086_clone("blocks-then-fallback", typ, &[], true);
    bug_3086_reach(&f, false);
    let (ok, text) = bug_3085_add_outcome(&f, "Offline");
    assert!(ok, "{text}");
    bug_3085_node_aware(&f, 1);
    f.git(&["remote", "remove", "origin"]);
    let (ok, text) = bug_3085_add_outcome(&f, "Without remote");
    assert!(ok, "{text}");
    let id = bug_3086_agreed(&f, "Without remote");
    assert_eq!(id.as_deref(), Some("FAQ-1"), "{text}");
    assert_eq!(bug_3086_last_block(&f).2, 2, "{text}");
    let records = f.git(&["for-each-ref", "refs/aida/refused-claim/"]);
    assert_eq!(records, "", "{text}");
}

#[cfg(target_os = "linux")]
#[test]
fn bug_3086_taken_back_claim_leaves_no_record() {
    bug_3086_taken_back_then_local("FAQ");
}

/// (e) Sequence A with the counter all types share: an add makes no first
/// `*` claim, so nothing is taken back and nothing is recorded, as on main.
#[cfg(target_os = "linux")]
#[test]
fn bug_3086_shared_counter_makes_no_first_claim() {
    let f = bug_3086_clone("blocks-then-fallback", "*", &[], true);
    bug_3086_reach(&f, false);
    for title in ["Offline", "Without remote"] {
        if title == "Without remote" {
            f.git(&["remote", "remove", "origin"]);
        }
        let (ok, text) = bug_3085_add_outcome(&f, title);
        assert!(ok, "{text}");
        assert_eq!(bug_3086_agreed(&f, title), None, "{text}");
        let blocks = f.store.join("registry/blocks.yaml");
        let registry = aida_core::BlockRegistry::load(&blocks).unwrap();
        assert!(registry.blocks.is_empty(), "{text}");
        let records = f.git(&["for-each-ref", "refs/aida/refused-claim/"]);
        assert_eq!(records, "", "{text}");
    }
}

/// Sequence B: `aida db block claim` in a store without a remote records
/// nothing; its block is spent.
#[cfg(target_os = "linux")]
#[test]
fn bug_3086_explicit_claim_without_remote_is_spent() {
    let f = bug_3086_clone("blocks-only", "FAQ", &[], false);
    f.git(&["remote", "remove", "origin"]);
    let out = f.aida(&["db", "block", "claim", "--type", "FAQ", "--size", "50"]);
    // As main's program answers in a run: exit code 1, this text on stdout.
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert_eq!(out.status.code(), Some(1), "{out:?}");
    assert!(stdout.starts_with("error: \"Push failed: git push failed: "));
    assert!(stdout.ends_with("\"\n") && out.stderr.is_empty(), "{out:?}");
    let (ok, text) = bug_3085_add_outcome(&f, "Without remote");
    assert!(ok, "{text}");
    let id = bug_3086_agreed(&f, "Without remote");
    assert_eq!(id.as_deref(), Some("FAQ-1"), "{text}");
    assert_eq!(bug_3086_last_block(&f).2, 2, "{text}");
    let records = f.git(&["for-each-ref", "refs/aida/refused-claim/"]);
    assert_eq!(records, "", "{text}");
}

/// (c) The first claim's push fails while somebody's git holds the store's
/// index, so the claim can not be taken back: its record stays, and its
/// numbers are not spent, also after the remote was removed.
#[cfg(target_os = "linux")]
#[test]
fn bug_3086_claim_not_taken_back_keeps_its_record() {
    let f = bug_3086_clone("blocks-then-fallback", "FAQ", &[], true);
    let store = f.store.to_str().unwrap();
    let git_dir = f.git(&["-C", store, "rev-parse", "--absolute-git-dir"]);
    let lock = format!("{git_dir}/index.lock");
    let held = f._dir.path().join("held");
    let wrapper = f._dir.path().join("receive-pack");
    let script = format!(
        "#!/bin/sh\ntest -e '{held}' || touch '{held}' '{lock}'\nexit 1\n",
        held = held.display()
    );
    fs::write(&wrapper, script).unwrap();
    test_exec::mark_executable(&wrapper);
    f.git(&[
        "config",
        "remote.origin.receivepack",
        wrapper.to_str().unwrap(),
    ]);
    let out = f.aida(&["add", "--type", "faq", "--title", "Index held"]);
    assert!(held.exists(), "{out:?}");
    // The claim's commit: the last one that changed the blocks. It is HEAD, or
    // the add's own commit follows it: a store write removes a lock without a
    // live owner. In both cases the record says the claim was not taken back.
    let head = f.git(&[
        "-C",
        store,
        "log",
        "-1",
        "--format=%H",
        "--",
        "registry/blocks.yaml",
    ]);
    let listed = || {
        f.git(&[
            "for-each-ref",
            "--format=%(objectname)",
            "refs/aida/refused-claim/",
        ])
    };
    assert_eq!(listed(), head, "{out:?}");
    if let Err(e) = fs::remove_file(&lock) {
        assert_eq!(e.kind(), std::io::ErrorKind::NotFound, "{e}");
    }
    let (label, first, _) = bug_3086_last_block(&f);
    assert_eq!(label, "FAQ-1..50");
    for title in ["Unreachable", "Without remote"] {
        if title == "Without remote" {
            f.git(&["remote", "remove", "origin"]);
        }
        let (ok, text) = bug_3085_add_outcome(&f, title);
        assert!(ok, "{text}");
        assert_eq!(bug_3086_agreed(&f, title), None, "{text}");
        assert_eq!(bug_3086_last_block(&f).2, first, "{text}");
        assert_eq!(listed(), head, "{text}");
    }
}

/// A clone whose remote was never fetched from and never pushed to, and can
/// not be reached now: it knows no store ref of that remote.
// trace:BUG-3086 | ai:claude
#[cfg(target_os = "linux")]
fn bug_3086_remote_never_seen(auto_claim: bool) -> Fixture {
    let f = bug_3086_clone("blocks-only", "FAQ", &[], auto_claim);
    fs::remove_dir_all(f._dir.path().join("hub.git")).unwrap();
    f.git(&["update-ref", "-d", "refs/remotes/origin/aida-store"]);
    assert_eq!(f.git(&["for-each-ref", "refs/remotes/"]), "");
    f
}

/// Round 3: this clone's own push of the claim failed, so the claim is not
/// spent until the remote has it, also when no store ref is known.
#[cfg(target_os = "linux")]
#[test]
fn bug_3086_remote_never_seen_failed_push_is_not_spent() {
    let f = bug_3086_remote_never_seen(false);
    let out = f.aida(&["db", "block", "claim", "--type", "FAQ", "--size", "50"]);
    assert_eq!(out.status.code(), Some(1), "{out:?}");
    assert!(format!("{out:?}").contains("Push failed"), "{out:?}");
    let block = ("FAQ-1..50".to_string(), 1, 1);
    assert_eq!(bug_3086_last_block(&f), block, "{out:?}");
    let (ok, text) = bug_3085_add_outcome(&f, "Refused");
    assert!(!ok, "{text}");
    bug_3086_says_unpublished(&text, &block.0);
    assert!(f.objects().is_empty(), "{text}");
    assert_eq!(bug_3086_last_block(&f), block, "{text}");
    let hub = f._dir.path().join("hub.git");
    f.git(&[
        "init",
        "--bare",
        "-q",
        "-b",
        "aida-store",
        hub.to_str().unwrap(),
    ]);
    let out = f.aida(&["push"]);
    assert!(out.status.success(), "{out:?}");
    let (ok, text) = bug_3085_add_outcome(&f, "Published");
    assert!(ok, "{text}");
    let id = bug_3086_agreed(&f, "Published");
    assert_eq!(id.as_deref(), Some("FAQ-1"), "{text}");
}

/// The same clone, but the claim was only left to the host and no push was
/// tried: it is spent as before.
#[cfg(target_os = "linux")]
#[test]
fn bug_3086_remote_never_seen_claim_left_to_the_host_is_spent() {
    use std::os::unix::fs::PermissionsExt;
    let f = bug_3086_remote_never_seen(true);
    let git_objects = f.root.join(".git/objects");
    fs::set_permissions(&git_objects, fs::Permissions::from_mode(0o555)).unwrap();
    let (ok, text) = bug_3085_add_outcome(&f, "Left to the host");
    fs::set_permissions(&git_objects, fs::Permissions::from_mode(0o755)).unwrap();
    assert!(ok, "{text}");
    let id = bug_3086_agreed(&f, "Left to the host");
    assert_eq!(id.as_deref(), Some("FAQ-1"), "{text}");
}
