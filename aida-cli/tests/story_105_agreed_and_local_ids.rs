//! Candidate-binary coverage of STORY-HOME-105, along the documented
//! post-merge runbook with no hand-written blocks: a clone with no usable
//! block writes a local ID only and shows the agreed ID as pending (show and
//! the agent list); after `node enroll-root` a block claim is refused until
//! the agreed-ID backfill has run; the backfill assigns agreed IDs, renames
//! the legacy node's specs into the bound node and retires it (their old
//! IDs still resolve, and the bound counter sits above every renamed
//! number), and claims the root's blocks above every backfilled number; a
//! non-root clone holding a delegated block dispenses from it; `aida add` then writes
//! both IDs for that clone, and just the agreed number on the root; the merge
//! gate gives another node's pending spec its agreed ID; and a clone whose
//! local setting says root while the store records another root refuses
//! before dispensing.
// trace:STORY-B6B1278890774EF993D2EBC327862470-105 | ai:claude
mod support;
#[path = "support/test_git.rs"]
mod test_git;
use std::{
    fs,
    path::PathBuf,
    process::{Command, Output},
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
        // The store still carries an older clone's legacy node (like node 1
        // on the home store); the clone's work binding must win over it.
        fs::write(
            f.store.join(".aida/node.toml"),
            "node_id='7'\nuser_id=0\nhostname=''\nregistered_at='2026-01-01T00:00:00Z'\n",
        )
        .unwrap();
        fs::write(
            f.store.join(".aida/dispenser.toml"),
            "[mode.Distributed]\nnode_id='7'\n[sequences]\n",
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
        for (key, _) in std::env::vars_os() {
            if key.to_string_lossy().starts_with("AIDA_")
                || key.to_string_lossy().starts_with("GIT_")
            {
                cmd.env_remove(key);
            }
        }
        cmd.current_dir(&self.root)
            .args(args)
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

    fn aida_ok(&self, args: &[&str]) -> String {
        let out = self.aida(args);
        assert!(
            out.status.success(),
            "aida {args:?} failed\nstdout: {}\nstderr: {}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).into_owned()
    }

    fn objects(&self) -> Vec<aida_core::Requirement> {
        let objects = self.store.join("objects");
        aida_core::object_store::list_objects(&objects)
            .unwrap()
            .into_iter()
            .map(|(sid, _)| aida_core::object_store::read_object(&objects, &sid).unwrap())
            .collect()
    }

    fn by_title(&self, title: &str) -> aida_core::Requirement {
        self.objects()
            .into_iter()
            .find(|r| r.title == title)
            .unwrap_or_else(|| panic!("no object titled {title}"))
    }

    /// Record `blocks_yaml` as `registry/blocks.yaml` on
    /// `refs/remotes/<home_ref>`: the pool home's accepted claims, as a
    /// fetch or bundle would carry them here.
    // trace:BUG-2421 | ai:claude
    fn accept_on_home(&self, home_ref: &str, blocks_yaml: &str) {
        use std::io::Write as _;
        let git_in = |args: &[&str], input: &str| -> String {
            let mut child = self
                .command(true, args)
                .stdin(std::process::Stdio::piped())
                .stdout(std::process::Stdio::piped())
                .spawn()
                .unwrap();
            child
                .stdin
                .take()
                .unwrap()
                .write_all(input.as_bytes())
                .unwrap();
            let out = child.wait_with_output().unwrap();
            assert!(out.status.success(), "git {args:?}");
            String::from_utf8(out.stdout).unwrap().trim().to_string()
        };
        let blob = git_in(&["hash-object", "-w", "--stdin"], blocks_yaml);
        let inner = git_in(&["mktree"], &format!("100644 blob {blob}\tblocks.yaml\n"));
        let tree = git_in(&["mktree"], &format!("040000 tree {inner}\tregistry\n"));
        let commit = self.git(&["commit-tree", &tree, "-m", "accepted claims"]);
        self.git(&["update-ref", &format!("refs/remotes/{home_ref}"), &commit]);
    }

    /// Run the gate as advisor and return the grant for a follow-up claim.
    fn merge_gate(&self) -> String {
        // The merge gate is an advisor act: seat a grant the way `aida role
        // enter advisor` would at a human TTY.
        let grant = support::ensure_seat_for(&self.home, &self.root, "t105", "advisor", &[])
            .expect("the project is initialized");
        let out = self
            .command(false, &["db", "merge-gate"])
            .env("AIDA_USER", "t105")
            .env("AIDA_SESSION_GRANT", &grant)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        grant
    }

    fn add(&self, title: &str) -> Output {
        self.aida(&[
            "add",
            "--type",
            "story",
            "--title",
            title,
            "--description",
            "fixture",
        ])
    }
}

// trace:STORY-4648 | ai:codex
#[test]
fn story_4648_gate_then_add_from_own_block() {
    let f = Fixture::new();
    assert!(f.add("pending").status.success());
    f.aida_ok(&["node", "enroll-root"]);
    let node = aida_core::work_binding::load(&f.store)
        .unwrap()
        .unwrap()
        .node_id;
    let registry = f.store.join("registry");
    fs::create_dir_all(&registry).unwrap();
    fs::write(registry.join("agreed_counters.toml"), "STORY = 3300").unwrap();
    fs::write(registry.join("blocks.yaml"), format!(
        "blocks:\n- node_id: '{node}'\n  owner: o\n  hostname: h\n  type_prefix: STORY\n  range_start: 3283\n  range_end: 3382\n  next: 3350\n  allocated_at: 2026-01-01T00:00:00Z\n"
    )).unwrap();
    f.merge_gate();
    assert_eq!(
        f.by_title("pending").agreed_id.as_deref(),
        Some("STORY-3383")
    );
    let out = f.add("from block");
    assert!(out.status.success(), "{out:?}");
    assert_eq!(
        f.by_title("from block").agreed_id.as_deref(),
        Some("STORY-3350")
    );
}

/// The gate numbers above the own block; a claim that has no room above those
/// numbers is refused before the registry is written.
// trace:STORY-4648 | ai:claude
#[test]
fn story_4648_gate_then_claim_without_room() {
    let f = Fixture::new();
    for title in ["one", "two"] {
        assert!(f.add(title).status.success());
    }
    f.aida_ok(&["node", "enroll-root"]);
    let node = aida_core::work_binding::load(&f.store)
        .unwrap()
        .unwrap()
        .node_id;
    let blocks = f.store.join("registry/blocks.yaml");
    fs::create_dir_all(blocks.parent().unwrap()).unwrap();
    fs::write(&blocks, format!(
        "blocks:\n- node_id: '{node}'\n  owner: o\n  hostname: h\n  type_prefix: STORY\n  range_start: 1\n  range_end: 4294967194\n  next: 2\n  allocated_at: 2026-01-01T00:00:00Z\n"
    )).unwrap();
    let grant = f.merge_gate();
    let agreed = |title| f.by_title(title).agreed_id.unwrap();
    let mut given = [agreed("one"), agreed("two")];
    given.sort();
    assert_eq!(given, ["STORY-4294967195", "STORY-4294967196"]);
    let (bytes, head) = (fs::read(&blocks).unwrap(), store_head(&f));
    let out = f
        .command(
            false,
            &["db", "block", "claim", "--type", "STORY", "--size", "100"],
        )
        .env("AIDA_USER", "t105")
        .env("AIDA_SESSION_GRANT", grant)
        .output()
        .unwrap();
    // Without a terminal the error object goes to stdout.
    let error = String::from_utf8_lossy(&out.stdout);
    assert!(!out.status.success(), "{out:?}");
    let text = "no room for 100 STORY numbers above 4294967196";
    assert!(error.contains(text), "{out:?}");
    assert_eq!(fs::read(&blocks).unwrap(), bytes);
    assert_eq!(store_head(&f), head);
}

fn store_head(f: &Fixture) -> String {
    f.git(&["rev-parse", "aida-store"])
}

/// The flags the review hook passes to `aida add` for a "Review PR-<n>"
/// entry (pr_lookup.rs `aida_subcmd_add_review_story`).
// trace:STORY-4655 | ai:claude
fn file_review_entry(f: &Fixture, title: &str) -> Output {
    f.aida(&[
        "add",
        "--type",
        "story",
        "--status",
        "approved",
        "--priority",
        "medium",
        "--title",
        title,
        "--description",
        "Auto-filed by the review hook.",
        "--tags",
        "review-entry",
        "--canonical-ids",
    ])
}

// trace:STORY-4655 | ai:codex
#[test]
fn story_4655_shown_local_entries_and_waiting_story() {
    let f = Fixture::new();
    let titles = ["Review PR-7: release(v2)", "Review PR-8: second"];
    for title in titles {
        let out = file_review_entry(&f, title);
        assert!(out.status.success(), "{out:?}");
    }
    let ids = titles.map(|title| f.by_title(title).friendly_id());
    let id = &ids[0];
    let human = f.aida_ok(&["--format", "human", "show", id]);
    assert!(
        human
            .lines()
            .any(|line| line == format!("ID: {id} (review entry, no global number)")),
        "{human}"
    );
    let agent = f.aida_ok(&["--format", "toon", "show", id]);
    assert!(
        agent
            .lines()
            .any(|line| line == "agreed_id: none (review entry)"),
        "{agent}"
    );
    assert!(
        agent.lines().any(|line| line == format!("id: {id}")),
        "{agent}"
    );
    assert!(!agent.contains("agreed_id: pending"), "{agent}");

    let only = f.aida_ok(&["list"]);
    assert!(only.contains("specs[2]{id,title,"), "{only}");
    assert!(!only.contains("local_id"), "{only}");
    let fields = f.aida_ok(&["list", "--fields", "id,local_id"]);
    assert!(fields.contains("specs[2]{id,local_id}:"), "{fields}");
    for id in &ids {
        assert!(
            fields.lines().any(|line| line == format!("  {id},\"\"")),
            "{fields}"
        );
    }

    let out = f.add("Review PR-9: title only");
    assert!(out.status.success(), "{out:?}");
    let mixed = f.aida_ok(&["list"]);
    assert!(mixed.contains("specs[3]{id,local_id,title,"), "{mixed}");
    assert_eq!(mixed.matches("(agreed id pending)").count(), 1, "{mixed}");
    for id in &ids {
        assert!(mixed.contains(&format!("  {id},\"\",")), "{mixed}");
    }
    let ordinary = f.by_title("Review PR-9: title only").friendly_id();
    assert!(
        mixed.contains(&format!("  {ordinary},(agreed id pending),")),
        "{mixed}"
    );
    f.aida_ok(&["edit", id, "--tags", "other"]);
    for pending in [id, &ordinary] {
        let shown = f.aida_ok(&["show", pending]);
        assert!(shown.contains("agreed_id: pending"), "{shown}");
        let human = f.aida_ok(&["--format", "human", "show", pending]);
        assert!(human.contains("(agreed id pending)"), "{human}");
    }
    let edited = f.aida_ok(&["list"]);
    assert!(
        edited.contains(&format!("  {id},(agreed id pending),")),
        "{edited}"
    );
}

/// Compare the same two IDs before and after adding the mark of an older entry.
// trace:STORY-4655 | ai:codex
#[test]
fn story_4655_shown_numbered_entry_keeps_both_ids() {
    let f = Fixture::new();
    let title = "Review PR-7: release(v2)";
    let out = f.add(title);
    assert!(out.status.success(), "{out:?}");
    let pending = f.by_title(title);
    assert_eq!(pending.agreed_id, None);
    root_with_story_block(&f);
    f.merge_gate();
    let story = f.by_title(title);
    assert_eq!(story.spec_id, pending.spec_id);
    let id = story.spec_id.unwrap().to_ascii_uppercase();
    let agreed = story.agreed_id.expect("merge gate assigned an agreed ID");
    assert_ne!(agreed, id);
    let render = || {
        let human = f.aida_ok(&["--format", "human", "show", &id]);
        let agent = f.aida_ok(&["show", &id]);
        let list = f.aida_ok(&["list", "--fields", "id,local_id"]);
        let human_id = human.lines().find(|line| line.starts_with("ID: ")).unwrap();
        assert!(
            human_id.contains(&agreed) && human_id.contains(&id),
            "{human}"
        );
        assert!(agent.contains(&format!("id: {agreed}")), "{agent}");
        assert!(!agent.contains("agreed_id:"), "{agent}");
        assert!(list.contains(&format!("  {agreed},{id}")), "{list}");
        (
            human_id.to_owned(),
            agent
                .lines()
                .filter(|line| line.contains("id: "))
                .collect::<Vec<_>>()
                .join("\n"),
            list,
        )
    };
    let ordinary = render();
    f.aida_ok(&["edit", &id, "--tags", "review-entry"]);
    assert!(aida_core::models::is_review_entry(&f.by_title(title)));
    assert_eq!(render(), ordinary);
}

/// A bound root clone holding a STORY block whose next number is 3350;
/// returns the bound node.
fn root_with_story_block(f: &Fixture) -> String {
    assert!(f.add("pending").status.success());
    f.aida_ok(&["node", "enroll-root"]);
    let node = aida_core::work_binding::load(&f.store)
        .unwrap()
        .unwrap()
        .node_id;
    let registry = f.store.join("registry");
    fs::create_dir_all(&registry).unwrap();
    fs::write(registry.join("agreed_counters.toml"), "STORY = 3300").unwrap();
    fs::write(registry.join("blocks.yaml"), format!(
        "blocks:\n- node_id: '{node}'\n  owner: o\n  hostname: h\n  type_prefix: STORY\n  range_start: 3283\n  range_end: 3382\n  next: 3350\n  allocated_at: 2026-01-01T00:00:00Z\n"
    )).unwrap();
    node
}

/// On the root clone a review entry keeps its local ID and leaves the block
/// alone; the story filed right after takes the block's next number.
// trace:STORY-4655 | ai:claude
#[test]
fn story_4655_root_review_entry_keeps_its_local_id_and_the_block() {
    let f = Fixture::new();
    let node = root_with_story_block(&f);
    let blocks = f.store.join("registry/blocks.yaml");
    let before = fs::read(&blocks).unwrap();
    let out = file_review_entry(&f, "Review PR-7: release(v2)");
    assert!(out.status.success(), "{out:?}");
    let entry = f.by_title("Review PR-7: release(v2)");
    assert_eq!(entry.agreed_id, None, "{entry:?}");
    let local = entry.spec_id.unwrap().to_ascii_uppercase();
    assert!(local.contains(&node.to_ascii_uppercase()), "{local}");
    assert_eq!(fs::read(&blocks).unwrap(), before, "block untouched");
    assert!(f.add("after the entry").status.success());
    assert_eq!(
        f.by_title("after the entry").agreed_id.as_deref(),
        Some("STORY-3350")
    );
}

/// `blocks-only` on a bound clone with no block: the review entry is filed
/// with its local ID, an ordinary story is refused as before.
// trace:STORY-4655 | ai:claude
#[test]
fn story_4655_blocks_only_files_a_review_entry_and_refuses_a_story() {
    let f = Fixture::new();
    assert!(f.add("binds the clone").status.success());
    assert!(aida_core::work_binding::load(&f.store).unwrap().is_some());
    fs::write(
        f.root.join(".aida/config.toml"),
        "[store]\nmode='distributed'\nstore_path='.aida-store'\n[id_format]\npolicy='blocks-only'\n",
    )
    .unwrap();
    let out = file_review_entry(&f, "Review PR-8: two");
    assert!(out.status.success(), "{out:?}");
    assert_eq!(f.by_title("Review PR-8: two").agreed_id, None);
    let out = f.add("ordinary story");
    assert!(!out.status.success(), "{out:?}");
    let said = format!("{out:?}");
    assert!(said.contains("blocks-only"), "{said}");
    assert!(f.objects().iter().all(|r| r.title != "ordinary story"));
}

/// At the push the gate leaves a review entry out; an entry whose tags are
/// replaced by `aida edit --tags` loses the mark and is numbered.
// trace:STORY-4655 | ai:claude
#[test]
fn story_4655_gate_numbers_an_entry_only_once_its_mark_is_gone() {
    let f = Fixture::new();
    root_with_story_block(&f);
    for title in ["Review PR-9: kept", "Review PR-10: edited"] {
        let out = file_review_entry(&f, title);
        assert!(out.status.success(), "{out:?}");
    }
    let edited = f.by_title("Review PR-10: edited").spec_id.unwrap();
    f.aida_ok(&["edit", &edited, "--tags", "other"]);
    let after_edit = f.by_title("Review PR-10: edited");
    assert_eq!(
        after_edit.tags.iter().collect::<Vec<_>>(),
        ["other"],
        "{after_edit:?}"
    );
    f.merge_gate();
    assert_eq!(f.by_title("Review PR-9: kept").agreed_id, None);
    let numbered = f.by_title("Review PR-10: edited");
    assert!(numbered.agreed_id.is_some(), "{numbered:?}");
    assert_eq!(numbered.spec_id.as_deref(), Some(edited.as_str()));
}

// trace:STORY-B6B1278890774EF993D2EBC327862470-105.ac6be633 | ai:claude
// trace:STORY-B6B1278890774EF993D2EBC327862470-105.acdb02e1 | ai:claude
// trace:STORY-B6B1278890774EF993D2EBC327862470-105.ac5e9c08 | ai:claude
#[test]
fn story_105_root_writes_agreed_and_local_ids_in_one_object() {
    let f = Fixture::new();

    // A clone with no usable block: local ID only, agreed ID pending.
    let out = f.add("before root");
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let first = f.by_title("before root");
    let binding = aida_core::work_binding::load(&f.store)
        .unwrap()
        .expect("the first add binds the clone");
    let node = binding.node_id.to_ascii_uppercase();
    let local = first.spec_id.clone().unwrap();
    assert!(local.to_ascii_uppercase().contains(&node), "{local}");
    assert_eq!(first.agreed_id, None);
    let shown = f.aida_ok(&["show", &local]);
    assert!(shown.contains("pending"), "{shown}");
    // The agent list carries the pending marker in its local_id column.
    let listed = f.aida_ok(&["list"]);
    assert!(listed.contains("local_id"), "{listed}");
    assert!(listed.contains("(agreed id pending)"), "{listed}");

    // Runbook step 0: enroll as root.
    f.aida_ok(&["node", "enroll-root"]);
    // The store's legacy node 7 is registered and still names a spec, and a
    // flat STORY-40 raises the STORY floor.
    let registry = f.store.join("registry");
    fs::create_dir_all(&registry).unwrap();
    let nodes_toml = registry.join("nodes.toml");
    let mut nodes = fs::read_to_string(&nodes_toml).unwrap_or_default();
    nodes.push_str(
        "\n[[nodes]]\nid = \"7\"\nuser_id = 1\nhostname = \"\"\nregistered = \"2026-01-01T00:00:00Z\"\n",
    );
    fs::write(&nodes_toml, nodes).unwrap();
    let objects = f.store.join("objects");
    let mut legacy = aida_core::Requirement::new("legacy node spec".into(), "fixture".into());
    legacy.spec_id = Some("STORY-7-001".into());
    legacy.req_type = aida_core::RequirementType::Story;
    aida_core::object_store::write_object(&objects, &legacy).unwrap();
    // More legacy TASKs than `aida add` may skip (MAX_ALLOCATION_SKIPS):
    // after the rename the bound counter must sit above all of them.
    for n in 1..=70u32 {
        let mut t = aida_core::Requirement::new(format!("legacy task {n}"), "fixture".into());
        t.spec_id = Some(format!("TASK-7-{n:03}"));
        t.agreed_id = Some(format!("TASK-{n}"));
        t.req_type = aida_core::RequirementType::Task;
        aida_core::object_store::write_object(&objects, &t).unwrap();
    }
    let mut flat = aida_core::Requirement::new("flat spec".into(), "fixture".into());
    flat.spec_id = Some("STORY-40".into());
    flat.req_type = aida_core::RequirementType::Story;
    aida_core::object_store::write_object(&objects, &flat).unwrap();

    // A block claim before the backfill is refused, and writes nothing.
    let blocks = registry.join("blocks.yaml");
    let out = f.aida(&["db", "block", "claim", "--type", "STORY"]);
    let said = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(!out.status.success(), "{said}");
    assert!(said.contains("before the agreed-ID backfill"), "{said}");
    assert!(!blocks.exists(), "the refused claim wrote no ledger");

    // Runbook step 1: dry run lists both mappings and the claims.
    let dry = f.aida_ok(&["doctor", "--fix", "agreed-ids", "--dry-run"]);
    for needle in [
        "Local ID -> agreed ID:",
        "STORY-7-001",
        "Node 7 local ID -> node",
        "Node 7 is marked retired",
        "Blocks claimed for node",
        "STORY-43..142",
        "dry run: nothing written",
    ] {
        assert!(dry.contains(needle), "{needle}: {dry}");
    }
    assert!(!blocks.exists(), "the dry run wrote no ledger");

    // Runbook step 2: apply.
    f.aida_ok(&["doctor", "--fix", "agreed-ids", "--yes"]);
    let first = f.by_title("before root");
    let moved = f.by_title("legacy node spec");
    let mut agreed: Vec<String> = [&first, &moved]
        .iter()
        .map(|r| r.agreed_id.clone().unwrap())
        .collect();
    agreed.sort();
    assert_eq!(agreed, vec!["STORY-41", "STORY-42"]);
    assert_eq!(
        first.spec_id.as_deref(),
        Some(local.as_str()),
        "local ID kept"
    );
    let moved_local = moved.spec_id.clone().unwrap();
    assert!(
        moved_local
            .to_ascii_uppercase()
            .starts_with(&format!("STORY-{node}-")),
        "the legacy spec now has a bound-node local ID: {moved_local}"
    );
    assert_ne!(moved_local, local);
    let nodes = fs::read_to_string(registry.join("nodes.toml")).unwrap();
    assert!(nodes.contains("retired_at"), "{nodes}");
    // Runbook step 3 happened inside the backfill: the root's own STORY
    // block starts above every agreed and backfilled number.
    let ledger = aida_core::BlockRegistry::load(&blocks).unwrap();
    let own = ledger
        .blocks
        .iter()
        .find(|b| b.node_id == binding.node_id && b.type_prefix == "STORY" && !b.is_exhausted())
        .expect("the backfill claimed a STORY block for the bound node");
    assert_eq!((own.range_start, own.range_end), (43, 142));
    // A re-run is a no-op.
    let again = f.aida_ok(&["doctor", "--fix", "agreed-ids", "--dry-run"]);
    assert!(again.contains("nothing to backfill"), "{again}");

    // Runbook step 4 (verify): `aida add` mints an agreed ID, not pending.
    let out = f.add("after root");
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    let second = f.by_title("after root");
    assert_eq!(second.agreed_id.as_deref(), Some("STORY-43"), "{stdout}");
    assert_eq!(second.spec_id, second.agreed_id);
    assert!(stdout.contains("Added: STORY-43 - after root"), "{stdout}");
    // Exercise both names on the backfilled fixture, including its add-style
    // display and the origin shown for a distinct stored ID.
    let local = first.spec_id.clone().unwrap();
    let agreed = first.agreed_id.as_deref().unwrap();
    let shown = f.aida_ok(&["show", agreed]);
    assert!(shown.contains(&format!("origin_id: {local}")), "{shown}");
    assert!(
        local.to_ascii_uppercase().contains(&node),
        "the local ID is the bound node's, never the store's legacy node 7: {local}"
    );
    assert_eq!(
        aida_core::node_alias::agreed_and_local(Some(agreed), Some(&local)),
        format!("{agreed} ({})", local.to_ascii_uppercase())
    );
    // Both IDs open the same spec, and the agreed ID of the moved spec too.
    for (id, title) in [
        ("STORY-43", "after root"),
        (agreed, "before root"),
        (local.as_str(), "before root"),
        (moved.agreed_id.as_deref().unwrap(), "legacy node spec"),
        (moved_local.as_str(), "legacy node spec"),
    ] {
        let shown = f.aida_ok(&["show", id]);
        assert!(shown.contains(title), "{id}: {shown}");
    }
    // The retired node's old local IDs stay permanent aliases (AC3).
    for (old, title) in [
        ("STORY-7-001", "legacy node spec"),
        ("TASK-7-050", "legacy task 50"),
        ("task-7-70", "legacy task 70"),
    ] {
        let shown = f.aida_ok(&["show", old]);
        assert!(shown.contains(title), "{old}: {shown}");
    }
    // The 70 renamed TASKs raised the bound counter. A block add leaves
    // it alone, and a local-only add can still allocate above the renamed IDs.
    let counter = aida_core::work_binding::counter_path(&f.store).unwrap();
    let before = fs::read(&counter).unwrap();
    let out = f.aida(&[
        "add",
        "--type",
        "task",
        "--title",
        "task after rename",
        "--description",
        "fixture",
    ]);
    assert!(
        out.status.success(),
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let task = f.by_title("task after rename");
    assert_eq!(task.agreed_id.as_deref(), Some("TASK-71"));
    assert_eq!(task.spec_id, task.agreed_id);
    assert_eq!(fs::read(&counter).unwrap(), before);
    let config = f.root.join(".aida/config.toml");
    let original = fs::read_to_string(&config).unwrap();
    fs::write(
        &config,
        format!("{original}\n[id_format]\npolicy='node-aware-only'\n"),
    )
    .unwrap();
    f.aida_ok(&["add", "--type", "task", "--title", "local after rename"]);
    fs::write(&config, original).unwrap();
    let task_local = f
        .by_title("local after rename")
        .spec_id
        .unwrap()
        .to_ascii_uppercase();
    assert!(
        task_local.starts_with(&format!("TASK-{node}-")),
        "{task_local}"
    );
    let n: u32 = task_local.rsplit('-').next().unwrap().parse().unwrap();
    assert!(n > 70, "above every renamed TASK: {task_local}");
    // The agent list still shows both names on the backfilled row.
    let listed = f.aida_ok(&["list"]);
    let row = listed
        .lines()
        .find(|l| l.contains("after root"))
        .unwrap_or_else(|| panic!("{listed}"));
    assert!(row.contains("STORY-43"), "{row}");
    assert!(!row.to_ascii_uppercase().contains(&node), "{row}");
    let old = listed.lines().find(|l| l.contains("before root")).unwrap();
    assert!(
        old.contains(agreed) && old.to_ascii_uppercase().contains(&node),
        "{old}"
    );

    // AC2: a sync reaching the block holder (merge-gate promotion) gives
    // another node's pending local-only spec its agreed ID, above the
    // root's own block, and keeps its local ID.
    let other = format!("STORY-{}-001", "c".repeat(32));
    let mut pending = aida_core::Requirement::new("other node spec".into(), "fixture".into());
    pending.spec_id = Some(other.clone());
    pending.req_type = aida_core::RequirementType::Story;
    aida_core::object_store::write_object(&objects, &pending).unwrap();
    let shown = f.aida_ok(&["show", &other]);
    assert!(shown.contains("pending"), "{shown}");
    f.merge_gate();
    let gated = f.by_title("other node spec");
    assert_eq!(
        gated.spec_id.as_deref(),
        Some(other.as_str()),
        "local ID kept"
    );
    let gated_agreed = gated.agreed_id.clone().expect("merge gate assigned one");
    let n: u32 = gated_agreed.rsplit('-').next().unwrap().parse().unwrap();
    assert!(n > 142, "outside the root's own block: {gated_agreed}");
    let shown = f.aida_ok(&["show", &other]);
    assert!(
        !shown.contains("agreed_id: pending") && !shown.contains("agreed id pending"),
        "{shown}"
    );
    assert!(shown.contains(&gated_agreed), "{shown}");

    // The local setting says root but the store now records another node.
    fs::write(
        f.store.join("registry/root.yaml"),
        "holder_node: someone-else\nepoch: 2\n",
    )
    .unwrap();
    let out = f.add("refused");
    assert!(!out.status.success());
    let said = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(said.contains("records node someone-else"), "{said}");
    assert!(f.objects().iter().all(|r| r.title != "refused"));
}

/// A bound non-root clone whose upstream `gitlab` homes generic pool p-bug
/// and whose `blocks.yaml` holds its own BUG block 101-200 (next 102). With
/// `accepted`, the identical claim is also on the pool's home ref
/// (`refs/remotes/gitlab/aida-store`, as a fetch or bundle carries it).
/// Returns the fixture, the clone's node, and the `blocks.yaml` path.
// trace:BUG-2421 | ai:claude
fn delegated_bug_block(accepted: bool) -> (Fixture, String, PathBuf) {
    let f = Fixture::new();
    let out = f.add("bind the clone");
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let node = aida_core::work_binding::load(&f.store)
        .unwrap()
        .expect("the first add binds the clone")
        .node_id;
    f.git(&[
        "remote",
        "add",
        "gitlab",
        "https://example.invalid/aida.git",
    ]);
    f.aida_ok(&["node", "upstream", "gitlab"]);
    let registry = f.store.join("registry");
    fs::create_dir_all(&registry).unwrap();
    fs::write(registry.join("root.yaml"), "holder_node: R\nepoch: 1\n").unwrap();
    fs::write(
        registry.join("pools.yaml"),
        "pools:\n- pool_id: p-bug\n  type_prefix: BUG\n  range_start: 1\n  range_end: 1000\n  holder_node: R\n  home_ref: gitlab/aida-store\n",
    )
    .unwrap();
    let blocks = registry.join("blocks.yaml");
    let claim = format!(
        "blocks:\n- node_id: '{node}'\n  owner: o\n  hostname: h\n  type_prefix: BUG\n  range_start: 101\n  range_end: 200\n  next: 102\n  allocated_at: 2026-10-31T00:00:00Z\n  pool_id: p-bug\n"
    );
    fs::write(&blocks, &claim).unwrap();
    if accepted {
        f.accept_on_home("gitlab/aida-store", &claim);
    }
    (f, node, blocks)
}

/// A non-root clone holding a delegated BUG block (carved from the root's
/// pool on its upstream, and accepted on that pool's home ref) dispenses
/// `aida add` from it instead of downgrading: the object carries the
/// block's agreed ID and the clone's local ID, and `blocks.yaml` records
/// the block's advanced `next`.
// trace:STORY-B6B1278890774EF993D2EBC327862470-105.ac5e9c08 | ai:claude
#[test]
fn story_105_non_root_add_dispenses_from_a_delegated_block() {
    let (f, node, blocks) = delegated_bug_block(true);

    let out = f.aida(&[
        "add",
        "--type",
        "bug",
        "--title",
        "delegated bug",
        "--description",
        "fixture",
    ]);
    let said = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(out.status.success(), "{said}");
    let bug = f.by_title("delegated bug");
    assert_eq!(bug.agreed_id.as_deref(), Some("BUG-102"), "{said}");
    let local = bug.spec_id.clone().unwrap();
    assert!(
        local
            .to_ascii_uppercase()
            .starts_with(&format!("BUG-{}-", node.to_ascii_uppercase())),
        "the clone's own local ID beside the agreed one: {local}"
    );
    assert!(
        said.contains("BUG-102 ("),
        "agreed first, local beside: {said}"
    );
    let ledger = aida_core::BlockRegistry::load(&blocks).unwrap();
    assert_eq!(ledger.blocks[0].next, 103, "the block's next advanced");
    // Both IDs open the spec.
    for id in ["BUG-102", local.as_str()] {
        let shown = f.aida_ok(&["show", id]);
        assert!(shown.contains("delegated bug"), "{id}: {shown}");
    }
    // A type with no delegated block still downgrades to a local ID only.
    let out = f.add("story without a block");
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(f.by_title("story without a block").agreed_id, None);
}

/// The same delegated block with its claim NOT on the pool's home ref: the
/// home never accepted it, so the add downgrades to a local ID and says
/// why, and the block's `next` is untouched.
// trace:BUG-2421 | ai:claude
#[test]
fn bug_2421_unaccepted_delegated_block_downgrades_to_a_local_id() {
    let (f, _node, blocks) = delegated_bug_block(false);
    let out = f.aida(&[
        "add",
        "--type",
        "bug",
        "--title",
        "unaccepted bug",
        "--description",
        "fixture",
    ]);
    let said = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(out.status.success(), "{said}");
    assert_eq!(f.by_title("unaccepted bug").agreed_id, None, "{said}");
    assert!(
        said.contains("is not on `gitlab/aida-store`"),
        "the not-accepted note: {said}"
    );
    let ledger = aida_core::BlockRegistry::load(&blocks).unwrap();
    assert_eq!(ledger.blocks[0].next, 102, "nothing dispensed");
}

/// A delegated add whose save is refused after the block dispensed its ID
/// (here: the BUG object directory is not writable, as on a full or
/// read-only disk) returns the ID to the block: `next` is unchanged and the
/// returned-ID note is printed.
// trace:BUG-2420 | ai:claude
#[test]
fn bug_2420_refused_delegated_save_returns_the_id_to_the_block() {
    use std::os::unix::fs::PermissionsExt as _;
    if unsafe { libc::geteuid() } == 0 {
        eprintln!("skipping: root ignores directory write bits");
        return;
    }
    let (f, _node, blocks) = delegated_bug_block(true);
    let bug_objects = f.store.join("objects/BUG");
    fs::create_dir_all(&bug_objects).unwrap();
    fs::set_permissions(&bug_objects, fs::Permissions::from_mode(0o555)).unwrap();
    let out = f.aida(&[
        "add",
        "--type",
        "bug",
        "--title",
        "refused bug",
        "--description",
        "fixture",
    ]);
    let said = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    fs::set_permissions(&bug_objects, fs::Permissions::from_mode(0o755)).unwrap();
    assert!(!out.status.success(), "the save is refused: {said}");
    assert!(
        f.objects().iter().all(|r| r.title != "refused bug"),
        "{said}"
    );
    assert!(
        said.contains("BUG-102 was returned to this clone's block"),
        "the returned-ID note: {said}"
    );
    let ledger = aida_core::BlockRegistry::load(&blocks).unwrap();
    assert_eq!(ledger.blocks[0].next, 102, "next did not run ahead: {said}");
}

// trace:STORY-4648 | ai:codex
fn one_number_root() -> Fixture {
    let f = Fixture::new();
    let binding = aida_core::work_binding::bootstrap(&f.store)
        .unwrap()
        .unwrap();
    f.aida_ok(&["node", "enroll-root"]);
    let registry = f.store.join("registry");
    fs::create_dir_all(&registry).unwrap();
    fs::write(registry.join("blocks.yaml"), format!(
        "blocks:\n- node_id: '{}'\n  owner: o\n  hostname: h\n  type_prefix: STORY\n  range_start: 1\n  range_end: 100\n  next: 7\n  allocated_at: 2026-01-01T00:00:00Z\n",
        binding.node_id
    )).unwrap();
    f
}

fn one_number_gate(f: &Fixture) {
    let grant = support::ensure_seat_for(&f.home, &f.root, "t105", "advisor", &[]).unwrap();
    let out = f
        .command(false, &["db", "merge-gate"])
        .env("AIDA_USER", "t105")
        .env("AIDA_SESSION_GRANT", grant)
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
}

fn one_number_remote(f: &Fixture) -> PathBuf {
    let remote = f._dir.path().join("remote.git");
    let path = remote.to_str().unwrap();
    f.git(&["init", "-q", "--bare", path]);
    f.git(&["remote", "add", "origin", path]);
    f.git(&["-C", ".aida-store", "add", "registry"]);
    f.git(&["-C", ".aida-store", "commit", "-qm", "reserved"]);
    f.git(&["push", "-q", "origin", "main", "aida-store"]);
    remote
}

#[test]
fn story_4648_one_first_add_and_views() {
    let f = one_number_root();
    let id = "STORY-7";
    let out = f.add("release(v2)");
    assert!(out.status.success(), "{out:?}");
    let added = String::from_utf8(out.stdout).unwrap();
    assert!(added.contains("Added: STORY-7 - release(v2)"), "{added}");
    let row = f.by_title("release(v2)");
    assert_eq!(row.spec_id.as_deref(), Some(id));
    assert_eq!(row.agreed_id, row.spec_id);
    let path = aida_core::object_store::object_path(&f.store.join("objects"), id).unwrap();
    assert!(path.ends_with("STORY-7.yaml") && path.is_file());
    for format in ["human", "toon", "json"] {
        let shown = f.aida_ok(&["show", id, "--format", format, "--no-git"]);
        let list = f.aida_ok(&["list", "--format", format]);
        for view in [&shown, &list] {
            assert!(view.contains(id) && view.contains("release(v2)"), "{view}");
            assert!(
                !view.contains("origin_id") && !view.contains("local_id"),
                "{view}"
            );
            assert!(!view.contains("STORY-7 ("), "{view}");
        }
        if format == "json" {
            let json: serde_json::Value = serde_json::from_str(&shown).unwrap();
            assert_eq!(json["spec_id"], id);
            assert_eq!(json["agreed_id"], id);
            let list: serde_json::Value = serde_json::from_str(&list).unwrap();
            assert_eq!(list[0]["spec_id"], id);
        }
    }
    let fields = f.aida_ok(&["list", "--fields", "id,local_id,title", "--format", "json"]);
    let json: serde_json::Value = serde_json::from_str(&fields).unwrap();
    assert_eq!(json[0]["local_id"], "");
    let toon = f.aida_ok(&["list", "--fields", "id,local_id,title", "--format", "toon"]);
    assert!(
        toon.contains("local_id") && toon.contains(r#"STORY-7,"",release(v2)"#),
        "{toon}"
    );
}

#[test]
fn story_4648_one_claim_landing_and_pull() {
    let f = one_number_root();
    let remote = one_number_remote(&f);
    let id = "STORY-7";
    assert!(f.add("landed").status.success());
    f.aida_ok(&["queue", "add", id, "--for", "advisor"]);
    assert!(f.aida_ok(&["queue", "list"]).contains(id));
    assert!(f.aida_ok(&["claim", id]).contains(id));
    f.aida_ok(&["unclaim", id]);
    let grant = support::ensure_seat_for(&f.home, &f.root, "t105", "advisor", &[]).unwrap();
    let out = f
        .command(false, &["edit", id, "--status", "done"])
        .env("AIDA_USER", "t105")
        .env("AIDA_SESSION_GRANT", grant)
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    // As in bug_046_padded_id_cli, reconcile the trailer on main.
    f.git(&["checkout", "-qb", "story-7"]);
    f.git(&["commit", "--allow-empty", "-qm", "implement (STORY-7)"]);
    f.git(&["checkout", "-q", "main"]);
    f.git(&["merge", "-q", "--ff-only", "story-7"]);
    f.aida_ok(&["db", "reconcile-status"]);
    assert_eq!(f.by_title("landed").status.to_string(), "Completed");
    let root = f._dir.path().join("other");
    f.git(&[
        "clone",
        "-q",
        "-b",
        "main",
        remote.to_str().unwrap(),
        root.to_str().unwrap(),
    ]);
    let other = Fixture {
        store: root.join(".aida-store"),
        root,
        home: f._dir.path().join("other-home"),
        _dir: tempfile::tempdir().unwrap(),
    };
    fs::create_dir_all(&other.home).unwrap();
    fs::create_dir_all(other.root.join(".aida")).unwrap();
    fs::copy(
        f.root.join(".aida/config.toml"),
        other.root.join(".aida/config.toml"),
    )
    .unwrap();
    other.git(&["worktree", "add", "-q", ".aida-store", "aida-store"]);
    f.git(&["push", "-q", "origin", "aida-store"]);
    other.git(&[
        "-C",
        ".aida-store",
        "pull",
        "-q",
        "--ff-only",
        "origin",
        "aida-store",
    ]);
    let show = other.aida_ok(&["show", id]);
    assert!(
        show.contains(id) && show.contains("landed") && show.contains("status: completed"),
        "{show}"
    );
    assert_eq!(other.by_title("landed").spec_id.as_deref(), Some(id));
}

#[test]
fn story_4648_one_occupied_numbers() {
    let f = one_number_root();
    let objects = f.store.join("objects");
    let path = aida_core::object_store::object_path(&objects, "STORY-7").unwrap();
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    let bad = b"[broken yaml";
    fs::write(&path, bad).unwrap();
    let mut old = aida_core::Requirement::new("old pair".into(), "fixture".into());
    old.req_type = aida_core::RequirementType::Story;
    old.spec_id = Some("STORY-b6b1278890774ef993d2ebc327862470-7".into());
    old.agreed_id = Some("STORY-8".into());
    aida_core::object_store::write_object(&objects, &old).unwrap();
    let mut padded = aida_core::Requirement::new("padded".into(), "fixture".into());
    padded.req_type = aida_core::RequirementType::Story;
    padded.spec_id = Some("STORY-009".into());
    aida_core::object_store::write_object(&objects, &padded).unwrap();
    let out = f.add("after occupied");
    assert!(out.status.success(), "{out:?}");
    assert_eq!(fs::read(&path).unwrap(), bad);
    fs::remove_file(path).unwrap();
    assert_eq!(
        f.by_title("after occupied").spec_id.as_deref(),
        Some("STORY-10")
    );
    assert_eq!(f.by_title("old pair").agreed_id, old.agreed_id);
}

#[cfg(unix)]
#[test]
fn story_4648_one_vacancy_checks_entries() {
    use aida_core::object_store::{object_path, require_vacant_object};
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let path = object_path(&root.join("objects"), "STORY-7").unwrap();
    let check = || require_vacant_object(root, "STORY-7", "release(v2)");
    check().unwrap();
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(&path, b"old").unwrap();
    assert_eq!(check().unwrap_err().to_string(), "The file for STORY-7 already exists, so nothing was filed and running the same command again takes the next number. \"release(v2)\"");
    fs::remove_file(&path).unwrap();
    fs::create_dir(&path).unwrap();
    assert!(check().is_err());
    fs::remove_dir(&path).unwrap();
    std::os::unix::fs::symlink("missing", &path).unwrap();
    assert!(check().is_err());
    fs::remove_file(&path).unwrap();
    check().unwrap();
    let parent = path.parent().unwrap();
    fs::remove_dir(parent).unwrap();
    fs::write(parent, b"file").unwrap();
    assert!(check().is_err());
}

#[test]
fn story_4648_one_offline_exhaustion() {
    let f = one_number_root();
    let blocks = f.store.join("registry/blocks.yaml");
    let text = fs::read_to_string(&blocks).unwrap();
    fs::write(&blocks, text.replace("next: 7", "next: 101")).unwrap();
    f.git(&["remote", "add", "origin", "./missing.git"]);
    let out = f.add("offline");
    assert!(out.status.success(), "{out:?}");
    let pending = f.by_title("offline");
    let node = aida_core::work_binding::load(&f.store)
        .unwrap()
        .unwrap()
        .node_id;
    assert!(
        pending
            .spec_id
            .as_ref()
            .unwrap()
            .to_ascii_lowercase()
            .contains(&node),
        "{pending:?} {out:?}"
    );
    assert_eq!(pending.agreed_id, None);
    one_number_gate(&f);
    let gated = f.by_title("offline");
    assert_eq!(gated.spec_id, pending.spec_id);
    assert_eq!(gated.agreed_id.as_deref(), Some("STORY-101"));
    let config = f.root.join(".aida/config.toml");
    let text = fs::read_to_string(&config).unwrap();
    fs::write(
        config,
        format!("{text}\n[id_format]\npolicy='blocks-only'\n"),
    )
    .unwrap();
    let out = f.add("refused");
    assert!(
        !out.status.success() && format!("{out:?}").contains("blocks-only"),
        "{out:?}"
    );
    assert_eq!(f.objects().len(), 1);
}

#[test]
fn story_4648_one_ten_adds_and_gate() {
    let f = one_number_root();
    let remote = one_number_remote(&f);
    for i in 0..8 {
        let out = f.add(&format!("serial {i}"));
        assert!(out.status.success(), "{out:?}");
    }
    let start = |title: &str| {
        f.command(false, &["add", "--type", "story", "--title", title])
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .unwrap()
    };
    let a = start("parallel a");
    let b = start("parallel b");
    for child in [a, b] {
        let out = child.wait_with_output().unwrap();
        assert!(out.status.success(), "{out:?}");
    }
    let numbers = || {
        let mut ids: Vec<_> = f
            .objects()
            .into_iter()
            .map(|row| {
                assert_eq!(row.spec_id, row.agreed_id);
                (row.id, row.spec_id.unwrap())
            })
            .collect();
        ids.sort();
        ids
    };
    let before = numbers();
    let distinct: std::collections::HashSet<_> = before.iter().map(|(_, id)| id).collect();
    assert_eq!((before.len(), distinct.len()), (10, 10));
    one_number_gate(&f);
    assert_eq!(numbers(), before);
    f.git(&["push", "-q", "origin", "aida-store"]);
    assert_eq!(
        f.git(&[
            "--git-dir",
            remote.to_str().unwrap(),
            "rev-parse",
            "aida-store"
        ]),
        store_head(&f)
    );
}

#[test]
fn story_4648_one_shared_and_first_type_claim() {
    let f = one_number_root();
    let blocks = f.store.join("registry/blocks.yaml");
    let text = fs::read_to_string(&blocks).unwrap();
    fs::write(
        &blocks,
        text.replace("type_prefix: STORY", "type_prefix: '*'"),
    )
    .unwrap();
    fs::write(f.store.join("registry/agreed_counters.toml"), "STORY = 6").unwrap();
    let config = f.root.join(".aida/config.toml");
    let text = fs::read_to_string(&config).unwrap();
    fs::write(
        config,
        format!("{text}\n[block_allocation]\nauto_claim=false\n"),
    )
    .unwrap();
    one_number_remote(&f);
    f.aida_ok(&["db", "block", "claim", "--type", "STORY", "--size", "1"]);
    let ledger = aida_core::BlockRegistry::load(&blocks).unwrap();
    assert_eq!(ledger.blocks[0].next, 7);
    assert_eq!(
        (ledger.blocks[1].range_start, ledger.blocks[1].range_end),
        (7, 7)
    );
    assert!(f.add("typed").status.success());
    let out = f.add("shared");
    assert!(out.status.success(), "{out:?}");
    assert!(
        format!("{out:?}").contains("skipped 1 already-taken"),
        "{out:?}"
    );
    assert_eq!(f.by_title("typed").spec_id.as_deref(), Some("STORY-7"));
    assert_eq!(f.by_title("shared").spec_id.as_deref(), Some("STORY-8"));
    assert_eq!(
        aida_core::BlockRegistry::load(&blocks).unwrap().blocks[0].next,
        9
    );
}
