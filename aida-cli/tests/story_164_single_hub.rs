//! Candidate-binary coverage of single-hub allocation: with one declared
//! hub and no enrolled root, any clone that reaches the hub claims blocks by
//! CAS push and mints agreed IDs; a claim not on the hub's ref is never
//! spendable; a second hub without a root refuses claims (held blocks keep
//! dispensing); enroll-root promotes the implicit pools without renumbering;
//! `aida node hub add` grants a second hub a disjoint pool its clones claim
//! from (STORY-170).
//! Every clone files its binding spec first, as a real clone does, so no
//! test hides the agreed-ID backfill gate. Temporary repositories and local
//! bare repositories only.
// trace:STORY-B6B1278890774EF993D2EBC327862470-164 | ai:claude
#[path = "support/test_git.rs"]
mod test_git;
use std::{
    fs,
    path::{Path, PathBuf},
    process::{Command, Output},
};

struct World {
    dir: tempfile::TempDir,
    hub: PathBuf,
}

struct Clone {
    root: PathBuf,
    home: PathBuf,
    store: PathBuf,
}

fn command(cwd: &Path, home: &Path, git: bool, args: &[&str]) -> Command {
    let mut cmd = if git {
        test_git::git_command()
    } else {
        Command::new(env!("CARGO_BIN_EXE_aida"))
    };
    for (key, _) in std::env::vars_os() {
        if key.to_string_lossy().starts_with("AIDA_") || key.to_string_lossy().starts_with("GIT_") {
            cmd.env_remove(key);
        }
    }
    cmd.current_dir(cwd)
        .args(args)
        .env("HOME", home)
        .env("XDG_CONFIG_HOME", home.join("config"))
        .env("XDG_CACHE_HOME", home.join("cache"))
        .env("XDG_STATE_HOME", home.join("state"))
        .env("AIDA_TELEMETRY", "0")
        .env("AIDA_SESSION_ID", "fixture-session")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", home.join("gitconfig"))
        .env("GIT_AUTHOR_NAME", "Fixture")
        .env("GIT_COMMITTER_NAME", "Fixture")
        .env("GIT_AUTHOR_EMAIL", "fixture@example.invalid")
        .env("GIT_COMMITTER_EMAIL", "fixture@example.invalid");
    cmd
}

fn run_git(cwd: &Path, home: &Path, args: &[&str]) -> String {
    let out = command(cwd, home, true, args).output().unwrap();
    assert!(
        out.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8(out.stdout).unwrap().trim().into()
}

fn said(out: &Output) -> String {
    format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    )
}

impl World {
    /// A bare hub seeded with a project whose committed config declares
    /// that hub, and an empty store branch.
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let hub = dir.path().join("hub.git");
        let seed = dir.path().join("seed");
        let home = dir.path().join("seed-home");
        fs::create_dir_all(&seed).unwrap();
        fs::create_dir_all(&home).unwrap();
        run_git(
            dir.path(),
            &home,
            &["init", "-q", "--bare", "-b", "main", hub.to_str().unwrap()],
        );
        run_git(&seed, &home, &["init", "-q", "-b", "main"]);
        let w = Self { dir, hub };
        fs::create_dir_all(seed.join(".aida")).unwrap();
        fs::write(seed.join(".aida/config.toml"), w.config(&[])).unwrap();
        fs::write(seed.join(".gitignore"), ".aida-store/\n").unwrap();
        run_git(&seed, &home, &["add", "."]);
        run_git(&seed, &home, &["commit", "-qm", "project"]);
        run_git(&seed, &home, &["checkout", "-q", "--orphan", "aida-store"]);
        run_git(&seed, &home, &["rm", "-rqf", "."]);
        run_git(&seed, &home, &["commit", "--allow-empty", "-qm", "store"]);
        run_git(
            &seed,
            &home,
            &["remote", "add", "origin", w.hub.to_str().unwrap()],
        );
        run_git(
            &seed,
            &home,
            &["push", "-q", "origin", "main", "aida-store"],
        );
        w
    }

    /// The project config declaring this hub plus any `extra` hubs.
    fn config(&self, extra: &[(&str, &str)]) -> String {
        let mut text = format!(
            "[store]\nmode='distributed'\nstore_path='.aida-store'\n[store.hubs]\nhub = '{}'\n",
            self.hub.display()
        );
        for (name, url) in extra {
            text.push_str(&format!("{name} = '{url}'\n"));
        }
        text
    }

    /// A clone of the hub with a store worktree, bound by filing its first
    /// spec (which has no agreed ID), as every real clone is.
    fn clone(&self, name: &str) -> Clone {
        self.clone_of(name, &self.hub)
    }

    /// [`World::clone`] of the bare repository `hub`.
    fn clone_of(&self, name: &str, hub: &Path) -> Clone {
        let root = self.dir.path().join(name);
        let home = self.dir.path().join(format!("{name}-home"));
        fs::create_dir_all(&home).unwrap();
        run_git(
            self.dir.path(),
            &home,
            &["clone", "-q", hub.to_str().unwrap(), root.to_str().unwrap()],
        );
        let store = root.join(".aida-store");
        run_git(
            &root,
            &home,
            &[
                "worktree",
                "add",
                "-q",
                store.to_str().unwrap(),
                "aida-store",
            ],
        );
        let n = if name == "a" { 7 } else { 8 };
        fs::create_dir_all(store.join(".aida")).unwrap();
        fs::write(
            store.join(".aida/node.toml"),
            format!(
                "node_id='{n}'\nuser_id=0\nhostname=''\nregistered_at='2026-01-01T00:00:00Z'\n"
            ),
        )
        .unwrap();
        fs::write(
            store.join(".aida/dispenser.toml"),
            format!("[mode.Distributed]\nnode_id='{n}'\n[sequences]\n"),
        )
        .unwrap();
        for f in ["node.toml", "dispenser.toml"] {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(
                store.join(".aida").join(f),
                fs::Permissions::from_mode(0o600),
            )
            .unwrap();
        }
        let c = Clone { root, home, store };
        // Bind the clone (its first add claims a node).
        let out = c.add("bind the clone", "story");
        assert!(out.status.success(), "{}", said(&out));
        c
    }

    fn hub_blocks(&self) -> Vec<aida_core::AgreedIdBlock> {
        self.blocks_on(&self.hub)
    }

    /// The block claims on bare repository `hub`'s store branch.
    fn blocks_on(&self, hub: &Path) -> Vec<aida_core::AgreedIdBlock> {
        let out = command(
            self.dir.path(),
            self.dir.path(),
            true,
            &[
                "--git-dir",
                hub.to_str().unwrap(),
                "show",
                "aida-store:registry/blocks.yaml",
            ],
        )
        .output()
        .unwrap();
        if !out.status.success() {
            return Vec::new();
        }
        let copy = self.dir.path().join("hub-blocks.yaml");
        fs::write(&copy, &out.stdout).unwrap();
        aida_core::BlockRegistry::load(&copy).unwrap().blocks
    }

    /// A bare store repository that is not a declared hub, seeded from
    /// `from`'s store: the source of an imported store.
    fn import_repo(&self, from: &Clone) -> PathBuf {
        let path = self.dir.path().join("import.git");
        from.git(
            self.dir.path(),
            &["init", "-q", "--bare", path.to_str().unwrap()],
        );
        from.git(
            &from.store,
            &["remote", "add", "import", path.to_str().unwrap()],
        );
        path
    }
}

impl Clone {
    fn git(&self, cwd: &Path, args: &[&str]) -> String {
        run_git(cwd, &self.home, args)
    }
    fn aida(&self, args: &[&str]) -> Output {
        command(&self.root, &self.home, false, args)
            .output()
            .unwrap()
    }
    fn ok(&self, args: &[&str]) -> String {
        let out = self.aida(args);
        assert!(out.status.success(), "aida {args:?}: {}", said(&out));
        said(&out)
    }
    fn refused(&self, args: &[&str]) -> String {
        let out = self.aida(args);
        assert!(
            !out.status.success(),
            "aida {args:?} should refuse: {}",
            said(&out)
        );
        said(&out)
    }
    fn add(&self, title: &str, typ: &str) -> Output {
        self.aida(&[
            "add",
            "--type",
            typ,
            "--title",
            title,
            "--description",
            "fixture",
        ])
    }
    fn node(&self) -> String {
        aida_core::work_binding::load(&self.store)
            .unwrap()
            .expect("bound clone")
            .node_id
    }
    fn by_title(&self, title: &str) -> aida_core::Requirement {
        let objects = self.store.join("objects");
        aida_core::object_store::list_objects(&objects)
            .unwrap()
            .into_iter()
            .map(|(sid, _)| aida_core::object_store::read_object(&objects, &sid).unwrap())
            .find(|r| r.title == title)
            .unwrap_or_else(|| panic!("no object titled {title}"))
    }
    fn blocks(&self) -> Vec<aida_core::AgreedIdBlock> {
        aida_core::BlockRegistry::load(&self.store.join("registry/blocks.yaml"))
            .unwrap()
            .blocks
    }
    /// Commit `config` as the project config on main and publish it to the
    /// shared default branch (only a pushed declaration counts).
    fn commit_config(&self, config: &str) {
        fs::write(self.root.join(".aida/config.toml"), config).unwrap();
        self.git(&self.root, &["commit", "-qam", "config"]);
        self.git(&self.root, &["push", "-q", "origin", "HEAD:main"]);
    }
    /// Bring this clone's store up to the hub's.
    fn pull_store(&self) {
        self.git(
            &self.store,
            &["pull", "-q", "--rebase", "origin", "aida-store"],
        );
    }
}

fn bug_blocks(blocks: &[aida_core::AgreedIdBlock], node: &str) -> Vec<(u32, u32)> {
    blocks
        .iter()
        .filter(|b| b.node_id == node && b.type_prefix == "BUG")
        .map(|b| (b.range_start, b.range_end))
        .collect()
}

/// A hand-written hub-stamped BUG claim for `node` at 500..599.
fn hub_claim_yaml(node: &str) -> String {
    format!(
        "blocks:\n- node_id: '{node}'\n  owner: o\n  hostname: h\n  type_prefix: BUG\n  range_start: 500\n  range_end: 599\n  next: 500\n  allocated_at: 2026-10-31T00:00:00Z\n  pool_id: hub:hub:BUG\n"
    )
}

// AC1 + AC2: no root, two clones of one hub, each bound by filing a spec
// that has no agreed ID; the second clone's stale claim is rejected by the
// hub and retried, the ranges are disjoint, and `aida add` mints an agreed
// ID from the block.
// trace:STORY-B6B1278890774EF993D2EBC327862470-164.ac180ae1 | ai:claude
#[test]
fn single_hub_clones_claim_by_cas_and_mint_without_a_root() {
    let w = World::new();
    let a = w.clone("a");
    let b = w.clone("b");
    let shown = a.ok(&["node", "show"]);
    assert!(
        shown.contains("Mode:      single-hub (hub hub → this clone reaches it as `origin`)"),
        "{shown}"
    );
    assert!(!a.store.join("registry/root.yaml").exists());

    a.ok(&["db", "block", "claim", "--type", "BUG", "--size", "10"]);
    // b has not pulled a's claim: its first push is rejected and retried.
    let out = b.ok(&["db", "block", "claim", "--type", "BUG", "--size", "10"]);
    assert!(out.contains("Push rejected"), "{out}");

    let on_hub = w.hub_blocks();
    let (na, nb) = (a.node(), b.node());
    let (ra, rb) = (bug_blocks(&on_hub, &na), bug_blocks(&on_hub, &nb));
    assert_eq!((ra.len(), rb.len()), (1, 1), "{on_hub:?}");
    assert!(
        ra[0].1 < rb[0].0 || rb[0].1 < ra[0].0,
        "disjoint: {ra:?} {rb:?}"
    );
    assert!(on_hub
        .iter()
        .filter(|b| b.type_prefix == "BUG")
        .all(|b| b.pool_id.as_deref() == Some("hub:hub:BUG")));

    let out = a.add("hub minted bug", "bug");
    assert!(out.status.success(), "{}", said(&out));
    assert_eq!(
        a.by_title("hub minted bug").agreed_id,
        Some(format!("BUG-{}", ra[0].0)),
        "{}",
        said(&out)
    );
    assert!(a.ok(&["node", "show"]).contains("spendable"));
}

// AC2 through the real setup path: a fresh project runs `aida init` (no
// hand-written node, dispenser or config files), declares its one hub under
// [store.hubs], commits and pushes that to the hub's default branch, and its
// first `aida add` after a claim mints a short agreed ID with no root.
// trace:STORY-B6B1278890774EF993D2EBC327862470-164.ac180ae1 | ai:claude
#[test]
fn aida_init_then_a_pushed_hub_declaration_reaches_the_first_agreed_id() {
    let dir = tempfile::tempdir().unwrap();
    let hub = dir.path().join("hub.git");
    let root = dir.path().join("project");
    let home = dir.path().join("project-home");
    fs::create_dir_all(&root).unwrap();
    fs::create_dir_all(&home).unwrap();
    run_git(
        dir.path(),
        &home,
        &["init", "-q", "--bare", "-b", "main", hub.to_str().unwrap()],
    );
    run_git(&root, &home, &["init", "-q", "-b", "main"]);
    let c = Clone {
        store: root.join(".aida-store"),
        root,
        home,
    };
    c.ok(&["init", "--no-skills", "--no-hooks", "--no-agent-config"]);
    assert!(c.store.is_dir(), "aida init attaches the store worktree");
    assert!(!c.store.join("registry/root.yaml").exists());

    // Declare the hub, commit it, push it (only a pushed declaration counts).
    // The per-type counter scope is the one every other case here runs (a
    // BUG claim backs BUG IDs); init's default shares one `*` block.
    let config_path = c.root.join(".aida/config.toml");
    let mut config = fs::read_to_string(&config_path)
        .unwrap()
        .replace("counter_scope = \"global\"", "counter_scope = \"per-type\"");
    config.push_str(&format!("\n[store.hubs]\nhub = '{}'\n", hub.display()));
    fs::write(&config_path, config).unwrap();
    c.git(&c.root, &["add", ".aida/config.toml"]);
    c.git(&c.root, &["commit", "-qm", "declare the store hub"]);
    c.git(&c.root, &["remote", "add", "origin", hub.to_str().unwrap()]);
    c.git(&c.root, &["push", "-q", "origin", "main", "aida-store"]);
    let shown = c.ok(&["node", "show"]);
    assert!(
        shown.contains("Mode:      single-hub (hub hub → this clone reaches it as `origin`)"),
        "{shown}"
    );

    c.ok(&["db", "block", "claim", "--type", "BUG", "--size", "100"]);
    let node = c.node();
    let mine = bug_blocks(&c.blocks(), &node);
    assert_eq!(mine.len(), 1, "{:?}", c.blocks());
    let out = c.add("first agreed bug", "bug");
    assert!(out.status.success(), "{}", said(&out));
    assert_eq!(
        c.by_title("first agreed bug").agreed_id,
        Some(format!("BUG-{}", mine[0].0)),
        "{}",
        said(&out)
    );
    assert!(!c.store.join("registry/root.yaml").exists());
}

// AC3: a claim committed locally but never pushed to the hub is not
// spendable; add falls back to a node-local ID and says why.
// trace:STORY-B6B1278890774EF993D2EBC327862470-164.ac00342e | ai:claude
#[test]
fn a_claim_not_on_the_hub_ref_is_never_spendable() {
    let w = World::new();
    let a = w.clone("a");
    let node = a.node();
    let path = a.store.join("registry/blocks.yaml");
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(&path, hub_claim_yaml(&node)).unwrap();
    a.git(&a.store, &["add", "registry/blocks.yaml"]);
    a.git(&a.store, &["commit", "-qm", "local-only claim"]);
    let shown = a.ok(&["node", "show"]);
    assert!(shown.contains("not spendable"), "{shown}");
    let out = a.add("unpushed claim bug", "bug");
    assert!(out.status.success(), "{}", said(&out));
    assert_eq!(a.by_title("unpushed claim bug").agreed_id, None);
    assert!(said(&out).contains("not on hub `hub`"), "{}", said(&out));
}

// AC3: a hub-stamped claim that only arrives through an imported store (a
// store repository that is not the hub, merged into this clone's store) is
// not spendable either.
// trace:STORY-B6B1278890774EF993D2EBC327862470-164.ac00342e | ai:claude
#[test]
fn a_claim_only_in_an_imported_store_is_never_spendable() {
    let w = World::new();
    let a = w.clone("a");
    let node = a.node();
    let import = w.import_repo(&a);
    let hub_tip = a.git(&a.store, &["rev-parse", "HEAD"]);
    // The imported store carries a claim for this node the hub never saw.
    let path = a.store.join("registry/blocks.yaml");
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(&path, hub_claim_yaml(&node)).unwrap();
    a.git(&a.store, &["add", "registry/blocks.yaml"]);
    a.git(&a.store, &["commit", "-qm", "claim in the other store"]);
    a.git(&a.store, &["push", "-q", "import", "HEAD:aida-store"]);
    a.git(&a.store, &["reset", "-q", "--hard", &hub_tip]);
    assert!(a.blocks().is_empty() || bug_blocks(&a.blocks(), &node).is_empty());
    // Import it: fetch the other store and merge it in.
    a.git(&a.store, &["fetch", "-q", "import"]);
    a.git(&a.store, &["merge", "-q", "--no-edit", "import/aida-store"]);
    assert_eq!(bug_blocks(&a.blocks(), &node), [(500, 599)]);
    assert!(w.hub_blocks().iter().all(|b| b.range_start != 500));
    let out = a.add("imported claim bug", "bug");
    assert!(out.status.success(), "{}", said(&out));
    assert_eq!(
        a.by_title("imported claim bug").agreed_id,
        None,
        "{}",
        said(&out)
    );
    assert!(said(&out).contains("not on hub `hub`"), "{}", said(&out));
    assert!(import.exists());
}

// AC3: a real `db block claim` the hub never accepted is never spendable.
// First the hub's pre-receive hook rejects the claim: the claim command
// refuses, and the claim is rolled back, so nothing is on the hub or held
// locally. Then a claim whose push fails after the claim commit is retained
// (the push URL is unreachable): the claim stays in this clone's registry,
// is not on the hub, and add refuses to spend it (NotOnHub) and issues a
// node-local ID instead.
// trace:STORY-B6B1278890774EF993D2EBC327862470-164.ac00342e | ai:claude
#[test]
fn a_claim_the_hub_rejected_is_never_spendable() {
    let w = World::new();
    let a = w.clone("a");
    let node = a.node();
    let hook = w.hub.join("hooks/pre-receive");
    fs::create_dir_all(hook.parent().unwrap()).unwrap();
    fs::write(&hook, "#!/bin/sh\necho refused by policy >&2\nexit 1\n").unwrap();
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&hook, fs::Permissions::from_mode(0o755)).unwrap();
    }
    let err = a.refused(&["db", "block", "claim", "--type", "BUG", "--size", "100"]);
    assert!(err.contains("Could not push block claim"), "{err}");
    assert!(bug_blocks(&w.hub_blocks(), &node).is_empty());
    assert!(
        bug_blocks(&a.blocks(), &node).is_empty(),
        "{:?}",
        a.blocks()
    );
    fs::remove_file(&hook).unwrap();

    // The claim commits, then its push fails (the hub is briefly gone): the
    // commit is retained.
    let away = w.dir.path().join("hub-away.git");
    fs::rename(&w.hub, &away).unwrap();
    let err = a.refused(&["db", "block", "claim", "--type", "BUG", "--size", "100"]);
    fs::rename(&away, &w.hub).unwrap();
    assert!(err.contains("Push failed"), "{err}");
    let held = bug_blocks(&a.blocks(), &node);
    assert_eq!(
        held.len(),
        1,
        "the unpushed claim is kept: {:?}",
        a.blocks()
    );
    assert!(bug_blocks(&w.hub_blocks(), &node).is_empty());

    let out = a.add("rejected claim bug", "bug");
    assert!(out.status.success(), "{}", said(&out));
    assert!(said(&out).contains("not on hub `hub`"), "{}", said(&out));
    assert_eq!(
        a.by_title("rejected claim bug").agreed_id,
        None,
        "{}",
        said(&out)
    );
}

// AC3: a remote whose fetch URL is the hub but whose pushurl is another bare
// repository does not reach the hub. A push to it would advance
// `refs/remotes/origin/aida-store` while the claim lands off the hub, so the
// claim is refused before anything is committed, and a claim pushed there
// by hand is never spendable (NotOnHub).
// trace:STORY-B6B1278890774EF993D2EBC327862470-164.ac00342e | ai:claude
#[test]
fn a_remote_pushing_off_the_hub_neither_claims_nor_spends() {
    let w = World::new();
    let a = w.clone("a");
    let node = a.node();
    let elsewhere = w.dir.path().join("elsewhere.git");
    a.git(
        w.dir.path(),
        &["init", "-q", "--bare", elsewhere.to_str().unwrap()],
    );
    a.git(
        &a.store,
        &[
            "remote",
            "set-url",
            "--push",
            "origin",
            elsewhere.to_str().unwrap(),
        ],
    );
    let err = a.refused(&["db", "block", "claim", "--type", "BUG", "--size", "100"]);
    assert!(err.contains("reaches the store's hub `hub`"), "{err}");
    assert!(err.contains("pushes to"), "{err}");
    assert!(
        bug_blocks(&a.blocks(), &node).is_empty(),
        "{:?}",
        a.blocks()
    );
    assert!(bug_blocks(&w.hub_blocks(), &node).is_empty());

    // A hub-stamped claim pushed through that remote lands off the hub but
    // moves the remote-tracking ref; it is still not spent.
    let path = a.store.join("registry/blocks.yaml");
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(&path, hub_claim_yaml(&node)).unwrap();
    a.git(&a.store, &["add", "registry/blocks.yaml"]);
    a.git(&a.store, &["commit", "-qm", "claim pushed off the hub"]);
    a.git(&a.store, &["push", "-q", "origin", "HEAD:aida-store"]);
    let tracked = a.git(
        &a.store,
        &[
            "show",
            "refs/remotes/origin/aida-store:registry/blocks.yaml",
        ],
    );
    assert!(tracked.contains("range_start: 500"), "{tracked}");
    assert!(w.hub_blocks().iter().all(|b| b.range_start != 500));
    let out = a.add("off-hub push bug", "bug");
    assert!(out.status.success(), "{}", said(&out));
    assert_eq!(
        a.by_title("off-hub push bug").agreed_id,
        None,
        "{}",
        said(&out)
    );
    assert!(said(&out).contains("not on hub `hub`"), "{}", said(&out));
}

// AC3: a legacy v1 authoritative clone in single-hub mode gets the same
// on-hub check: its unpushed hub-stamped claim is not spent either.
// trace:STORY-B6B1278890774EF993D2EBC327862470-164.ac00342e | ai:claude
#[test]
fn an_authoritative_clone_does_not_spend_an_unpushed_hub_claim() {
    let w = World::new();
    let a = w.clone("a");
    fs::write(
        a.root.join(".git/aida-allocation.toml"),
        "version = 1\nauthoritative = true\n",
    )
    .unwrap();
    let node = a.node();
    let path = a.store.join("registry/blocks.yaml");
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(&path, hub_claim_yaml(&node)).unwrap();
    a.git(&a.store, &["add", "registry/blocks.yaml"]);
    a.git(&a.store, &["commit", "-qm", "local-only claim on the root"]);
    let out = a.add("authoritative unpushed bug", "bug");
    assert!(out.status.success(), "{}", said(&out));
    assert_ne!(
        a.by_title("authoritative unpushed bug")
            .agreed_id
            .as_deref(),
        Some("BUG-500"),
        "{}",
        said(&out)
    );
    assert!(said(&out).contains("not on hub `hub`"), "{}", said(&out));
}

// AC4: a second non-mirror hub with no root, once on the shared default
// branch, refuses claims and names the enroll command; a block already held
// keeps dispensing.
// trace:STORY-B6B1278890774EF993D2EBC327862470-164.ac9679fe | ai:claude
#[test]
fn a_second_hub_without_a_root_refuses_claims_but_held_blocks_dispense() {
    let w = World::new();
    let a = w.clone("a");
    a.ok(&["db", "block", "claim", "--type", "BUG", "--size", "10"]);
    a.commit_config(&w.config(&[("airgap", "https://git.airgap.invalid/aida.git")]));
    let err = a.refused(&["db", "block", "claim", "--type", "TASK", "--size", "10"]);
    assert!(err.contains("aida node enroll-root"), "{err}");
    assert!(a.ok(&["node", "show"]).contains("multi-hub, NO ROOT"));
    let out = a.add("held block bug", "bug");
    assert!(out.status.success(), "{}", said(&out));
    assert!(
        a.by_title("held block bug").agreed_id.is_some(),
        "{}",
        said(&out)
    );
}

// AC1 / design Q2: a second hub committed only on a clone's local main
// (never pushed) does not switch that clone's mode: it still claims on the
// one shared hub.
// trace:STORY-B6B1278890774EF993D2EBC327862470-164.ac3ed745 | ai:claude
#[test]
fn a_hub_declared_only_on_local_main_does_not_count() {
    let w = World::new();
    let a = w.clone("a");
    fs::write(
        a.root.join(".aida/config.toml"),
        w.config(&[("airgap", "https://git.airgap.invalid/aida.git")]),
    )
    .unwrap();
    a.git(&a.root, &["commit", "-qam", "local-only second hub"]);
    assert!(!a.ok(&["node", "show"]).contains("multi-hub"));
    a.ok(&["db", "block", "claim", "--type", "BUG", "--size", "10"]);
    assert_eq!(bug_blocks(&w.hub_blocks(), &a.node()).len(), 1);
}

// AC5: enroll-root on a single-hub store is dry-run first, then turns the
// implicit pools into root pools: same ids, nothing renumbered, every
// earlier ID still resolves and the lineage is conflict-free. Another
// clone's pre-enrollment block stays spendable through its own remote.
// trace:STORY-B6B1278890774EF993D2EBC327862470-164.ac2f7ade | ai:claude
#[test]
fn enroll_root_promotes_the_implicit_pools_without_renumbering() {
    let w = World::new();
    let a = w.clone("a");
    let b = w.clone("b");
    // b names the hub `upstream`, not after the hub.
    b.git(&b.store, &["remote", "rename", "origin", "upstream"]);
    b.ok(&["db", "block", "claim", "--type", "BUG", "--size", "10"]);
    a.pull_store();
    a.ok(&["db", "block", "claim", "--type", "BUG", "--size", "10"]);
    let out = a.add("before enrollment", "bug");
    assert!(out.status.success(), "{}", said(&out));
    let agreed = a
        .by_title("before enrollment")
        .agreed_id
        .expect("agreed id");

    let dry = a.ok(&["node", "enroll-root", "--dry-run"]);
    assert!(dry.contains("Would record the single-hub pools"), "{dry}");
    assert!(dry.contains("hub:hub:BUG"), "{dry}");
    assert!(!a.store.join("registry/root.yaml").exists());
    assert!(!a.store.join("registry/pools.yaml").exists());

    let before = a.blocks();
    let done = a.ok(&["node", "enroll-root"]);
    assert!(done.contains("hub:hub:BUG"), "{done}");
    let pools = fs::read_to_string(a.store.join("registry/pools.yaml")).unwrap();
    assert!(pools.contains("pool_id: hub:hub:BUG"), "{pools}");
    assert_eq!(a.blocks(), before, "no block was renumbered");
    assert!(a.ok(&["show", &agreed]).contains("before enrollment"));
    let shown = a.ok(&["node", "show"]);
    assert!(!shown.contains("Conflicts"), "{shown}");
    assert!(shown.contains("rooted (root node"), "{shown}");

    // The other clone, which reaches the hub as `upstream`, still spends
    // its pre-enrollment block.
    b.git(
        &b.store,
        &["pull", "-q", "--rebase", "upstream", "aida-store"],
    );
    assert!(b.store.join("registry/root.yaml").exists());
    let rb = bug_blocks(&b.blocks(), &b.node());
    assert_eq!(rb.len(), 1, "{:?}", b.blocks());
    let shown = b.ok(&["node", "show"]);
    assert!(!shown.contains("not spendable"), "{shown}");
    let out = b.add("after enrollment", "bug");
    assert!(out.status.success(), "{}", said(&out));
    assert_eq!(
        b.by_title("after enrollment").agreed_id,
        Some(format!("BUG-{}", rb[0].0)),
        "{}",
        said(&out)
    );
}

// AC1: a mirror remote that is also a declared hub is reported.
// trace:STORY-B6B1278890774EF993D2EBC327862470-164.ac3ed745 | ai:claude
#[test]
fn node_show_reports_a_remote_that_is_both_mirror_and_hub() {
    let w = World::new();
    let a = w.clone("a");
    let mut config = w.config(&[]);
    config.push_str("[store.sync]\nmirror_remotes = ['origin']\n");
    a.commit_config(&config);
    let shown = a.ok(&["node", "show"]);
    assert!(
        shown.contains("a remote cannot be both a mirror and a hub"),
        "{shown}"
    );
}

// STORY-170: `aida node hub add` refuses on a store with no enrolled root,
// names `aida node enroll-root`, and writes neither the hub declaration nor
// a pool.
// trace:STORY-B6B1278890774EF993D2EBC327862470-170 | ai:claude
#[test]
fn hub_add_without_an_enrolled_root_refuses() {
    let w = World::new();
    let a = w.clone("a");
    let before = fs::read_to_string(a.root.join(".aida/config.toml")).unwrap();
    let err = a.refused(&[
        "node",
        "hub",
        "add",
        "h2",
        "--url",
        "https://git.h2.invalid/aida.git",
    ]);
    assert!(err.contains("aida node enroll-root"), "{err}");
    let bad_name = a.refused(&[
        "node",
        "hub",
        "add",
        "h 2",
        "--url",
        "https://git.h2.invalid/aida.git",
    ]);
    assert!(bad_name.contains("is not a valid hub name"), "{bad_name}");
    assert_eq!(
        fs::read_to_string(a.root.join(".aida/config.toml")).unwrap(),
        before
    );
    assert!(!a.store.join("registry/pools.yaml").exists());
}

// STORY-170: on the enrolled root, `aida node hub add` declares the hub and
// grants it a BUG pool disjoint from every pre-grant block, pushed by CAS to
// the root's hub; the root's own next claim starts above the grant. The
// store reaches the new hub by push, and a clone of the new hub, with that
// hub as its upstream, claims a block inside the pool (pushed to the new
// hub only) and mints an agreed ID from it.
// trace:STORY-B6B1278890774EF993D2EBC327862470-170 | ai:claude
#[test]
fn story_4648_refill_hub_add_grants_a_disjoint_pool_a_clone_of_the_new_hub_claims_from() {
    let w = World::new();
    let a = w.clone("a");
    a.ok(&["db", "block", "claim", "--type", "BUG", "--size", "10"]);
    a.ok(&["db", "block", "claim", "--type", "STORY", "--size", "10"]);
    let out = a.add("before the grant", "bug");
    assert!(out.status.success(), "{}", said(&out));
    a.ok(&["node", "enroll-root"]);
    let pre_grant = w.hub_blocks();
    assert!(!pre_grant.is_empty());

    let h2 = w.dir.path().join("h2.git");
    a.git(
        w.dir.path(),
        &["init", "-q", "--bare", "-b", "main", h2.to_str().unwrap()],
    );
    let added = a.ok(&[
        "node",
        "hub",
        "add",
        "h2",
        "--url",
        h2.to_str().unwrap(),
        "--size",
        "100",
    ]);
    // One pool per type in use.
    assert!(added.contains("Granted hub `h2` BUG"), "{added}");
    assert!(added.contains("Granted hub `h2` STORY"), "{added}");
    let config = fs::read_to_string(a.root.join(".aida/config.toml")).unwrap();
    assert!(config.contains("h2 = "), "{config}");
    assert!(config.contains("hub = "), "{config}");

    // The grant is on the root's hub itself (read from the bare
    // repository), carved above every earlier block.
    let pools_on_hub = a.git(
        w.dir.path(),
        &[
            "--git-dir",
            w.hub.to_str().unwrap(),
            "show",
            "aida-store:registry/pools.yaml",
        ],
    );
    let copy = w.dir.path().join("hub-pools");
    fs::create_dir_all(copy.join("registry")).unwrap();
    fs::write(copy.join("registry/pools.yaml"), &pools_on_hub).unwrap();
    let pools = aida_core::allocation_lineage::PoolRegistry::load(&copy).unwrap();
    let grant = pools
        .pools
        .iter()
        .find(|p| p.pool_id == "hub:h2:BUG")
        .unwrap_or_else(|| panic!("no h2 grant: {pools_on_hub}"));
    assert_eq!(grant.parent_pool_id.as_deref(), Some("hub:hub:BUG"));
    assert_eq!(grant.range_end - grant.range_start + 1, 100);
    for b in pre_grant.iter().filter(|b| b.type_prefix == "BUG") {
        assert!(
            b.range_end < grant.range_start || b.range_start > grant.range_end,
            "{b:?} overlaps {grant:?}"
        );
    }
    assert!(
        pools
            .pools
            .iter()
            .any(|p| p.pool_id == "hub:h2:STORY"
                && p.parent_pool_id.as_deref() == Some("hub:hub:STORY")),
        "no h2 STORY grant: {pools_on_hub}"
    );
    // Re-running is idempotent: no second grant.
    let again = a.ok(&["node", "hub", "add", "h2", "--url", h2.to_str().unwrap()]);
    assert!(again.contains("already holds a pool"), "{again}");
    assert!(!again.contains("Granted hub"), "{again}");
    // A declared hub keeps its URLs, and one URL names one hub; neither
    // refusal touches the config.
    let declared = fs::read_to_string(a.root.join(".aida/config.toml")).unwrap();
    let moved = a.refused(&[
        "node",
        "hub",
        "add",
        "h2",
        "--url",
        "https://git.elsewhere.invalid/aida.git",
    ]);
    assert!(moved.contains("a hub keeps its URLs"), "{moved}");
    let taken = a.refused(&["node", "hub", "add", "h3", "--url", h2.to_str().unwrap()]);
    assert!(taken.contains("is already declared as hub `h2`"), "{taken}");
    assert_eq!(
        fs::read_to_string(a.root.join(".aida/config.toml")).unwrap(),
        declared
    );

    // The rooted store's agreed-ID backfill (the root's own claims follow
    // it) and the root's next claim both number above the grant.
    a.ok(&["doctor", "--fix", "agreed-ids", "--yes"]);
    a.ok(&["db", "block", "claim", "--type", "BUG", "--size", "10"]);
    let root_next = bug_blocks(&a.blocks(), &a.node())
        .into_iter()
        .map(|(start, _)| start)
        .max()
        .unwrap();
    assert!(root_next > grant.range_end, "{root_next} vs {grant:?}");
    for b in a.blocks().iter().filter(|b| b.type_prefix == "BUG") {
        assert!(
            b.range_end < grant.range_start || b.range_start > grant.range_end,
            "{b:?} overlaps {grant:?}"
        );
    }
    // A type that comes into use later is granted on a re-run, alone.
    a.ok(&["db", "block", "claim", "--type", "TASK", "--size", "10"]);
    let topped = a.ok(&["node", "hub", "add", "h2", "--url", h2.to_str().unwrap()]);
    assert!(topped.contains("Granted hub `h2` TASK"), "{topped}");
    assert!(!topped.contains("Granted hub `h2` BUG"), "{topped}");
    assert!(!topped.contains("Granted hub `h2` STORY"), "{topped}");

    // Publish the declaration, then bring code and store to the new hub.
    a.git(&a.root, &["commit", "-qam", "declare hub h2"]);
    a.git(&a.root, &["push", "-q", "origin", "HEAD:main"]);
    a.git(&a.root, &["remote", "add", "h2", h2.to_str().unwrap()]);
    a.git(&a.root, &["push", "-q", "h2", "main", "aida-store"]);

    let c = w.clone_of("c", &h2);
    let shown = c.ok(&["node", "show"]);
    assert!(shown.contains("multi-hub (root node"), "{shown}");
    // Only the root grants pools: a clone of the rooted store refuses and
    // declares nothing.
    let c_config = fs::read_to_string(c.root.join(".aida/config.toml")).unwrap();
    let not_root = c.refused(&[
        "node",
        "hub",
        "add",
        "h3",
        "--url",
        "https://git.h3.invalid/aida.git",
    ]);
    assert!(not_root.contains("only the allocation root"), "{not_root}");
    assert_eq!(
        fs::read_to_string(c.root.join(".aida/config.toml")).unwrap(),
        c_config
    );
    c.ok(&["node", "upstream", "origin"]);
    let claimed = c.ok(&["db", "block", "claim", "--type", "BUG", "--size", "10"]);
    assert!(claimed.contains("Claimed BUG-"), "{claimed}");
    let mine = bug_blocks(&w.blocks_on(&h2), &c.node());
    assert_eq!(mine.len(), 1, "{:?}", w.blocks_on(&h2));
    assert!(
        grant.range_start <= mine[0].0 && mine[0].1 <= grant.range_end,
        "{mine:?} outside {grant:?}"
    );
    assert!(
        bug_blocks(&w.hub_blocks(), &c.node()).is_empty(),
        "the h2 claim is ordered on h2, not on the root's hub"
    );
    // A type the root granted h2 no pool for (a custom prefix: the backfill
    // above put every built-in type in use, so each got a grant) is
    // refused, writing no block.
    let blocks_before = c.blocks().len();
    let no_pool = c.refused(&["db", "block", "claim", "--type", "ZED", "--size", "10"]);
    assert!(
        no_pool.contains("has granted hub `h2` no ZED pool"),
        "{no_pool}"
    );
    assert_eq!(c.blocks().len(), blocks_before);

    // A claim larger than what is left of the pool takes only the rest of
    // the pool, never IDs beyond it; once the pool is spent, a further
    // claim is refused.
    c.ok(&["db", "block", "claim", "--type", "BUG", "--size", "200"]);
    let held = bug_blocks(&c.blocks(), &c.node());
    assert_eq!(held.len(), 2, "{held:?}");
    assert!(
        held.iter()
            .all(|&(s, e)| grant.range_start <= s && e <= grant.range_end),
        "{held:?} outside {grant:?}"
    );
    assert_eq!(held.iter().map(|&(_, e)| e).max(), Some(grant.range_end));
    let exhausted = c.refused(&["db", "block", "claim", "--type", "BUG", "--size", "10"]);
    assert!(exhausted.contains("is exhausted"), "{exhausted}");
    assert_eq!(bug_blocks(&c.blocks(), &c.node()).len(), 2);

    // The registry write itself refuses a delegated block outside the grant,
    // even one stamped with the hub's pool id.
    let blocks_path = c.store.join("registry/blocks.yaml");
    let on_disk = fs::read_to_string(&blocks_path).unwrap();
    let mut forged = aida_core::BlockRegistry::load(&blocks_path).unwrap();
    let mut outside = forged
        .blocks
        .iter()
        .find(|b| b.node_id == c.node() && b.type_prefix == "BUG")
        .cloned()
        .unwrap();
    outside.range_start = grant.range_end + 1;
    outside.range_end = grant.range_end + 10;
    outside.next = outside.range_start;
    forged.blocks.push(outside);
    let err = forged
        .save_claimed(&blocks_path, &c.node())
        .expect_err("a block outside the grant must not be written")
        .to_string();
    assert!(err.contains("inside the pool the root granted"), "{err}");
    assert_eq!(fs::read_to_string(&blocks_path).unwrap(), on_disk);
    let out = c.add("minted on h2", "bug");
    assert!(out.status.success(), "{}", said(&out));
    let agreed = c.by_title("minted on h2").agreed_id.expect("agreed id");
    let n: u32 = agreed.trim_start_matches("BUG-").parse().unwrap();
    assert!(
        grant.range_start <= n && n <= grant.range_end,
        "{agreed} outside {grant:?}: {}",
        said(&out)
    );
    // trace:STORY-4648 | ai:codex — no free number remains in the grant.
    let mut ledger = aida_core::BlockRegistry::load(&blocks_path).unwrap();
    for block in &mut ledger.blocks {
        if block.type_prefix == "BUG" && block.node_id == c.node() {
            block.next = block.range_end + 1;
        }
    }
    ledger.save_dispensed(&blocks_path, &c.node()).unwrap();
    let out = c.add("after grant", "bug");
    assert!(
        out.status.success() && !said(&out).contains("Could not claim"),
        "{out:?}"
    );
    assert_eq!(c.by_title("after grant").agreed_id, None);
    assert_eq!(bug_blocks(&c.blocks(), &c.node()), held);
}

// STORY-170: a non-root clone of a rooted store claims only through a hub
// the root granted a pool to. An upstream that reaches a declared hub with
// no grant refuses, naming `aida node hub add`; an upstream that reaches no
// declared hub refuses too. Neither writes a block.
// trace:STORY-B6B1278890774EF993D2EBC327862470-170 | ai:claude
#[test]
fn a_delegated_claim_needs_an_upstream_reaching_a_granted_hub() {
    let w = World::new();
    let a = w.clone("a");
    a.ok(&["db", "block", "claim", "--type", "BUG", "--size", "10"]);
    a.ok(&["node", "enroll-root"]);
    let b = w.clone("b");
    b.pull_store();
    assert!(b.store.join("registry/root.yaml").exists());

    // `origin` reaches the root's own hub, which holds no granted pool.
    b.ok(&["node", "upstream", "origin"]);
    let ungranted = b.refused(&["db", "block", "claim", "--type", "BUG", "--size", "10"]);
    assert!(
        ungranted.contains("has granted that hub no ID pool"),
        "{ungranted}"
    );
    assert!(ungranted.contains("aida node hub add hub"), "{ungranted}");
    assert!(bug_blocks(&b.blocks(), &b.node()).is_empty());

    // A remote that is no declared hub.
    let elsewhere = w.dir.path().join("elsewhere.git");
    b.git(
        w.dir.path(),
        &["init", "-q", "--bare", elsewhere.to_str().unwrap()],
    );
    b.git(
        &b.root,
        &["remote", "add", "elsewhere", elsewhere.to_str().unwrap()],
    );
    b.ok(&["node", "upstream", "elsewhere"]);
    let undeclared = b.refused(&["db", "block", "claim", "--type", "BUG", "--size", "10"]);
    assert!(
        undeclared.contains("reaches no hub declared under [store.hubs]"),
        "{undeclared}"
    );
    assert!(bug_blocks(&b.blocks(), &b.node()).is_empty());
    assert!(bug_blocks(&w.hub_blocks(), &b.node()).is_empty());
}

// STORY-4648: node A, the authoritative clone, holds a shared `*` block
// in use and no FAQ exists anywhere; node B's FAQ claim on the hub starts
// above A's shared range, so A's next FAQ (from the shared block) and B's
// FAQs (from its block) never share a number. Auto-claim is off in both
// clones so A spends the shared block. (A non-root clone never spends a
// shared block in single-hub mode, and a hub-stamped one names no type, so
// the shared block is the legacy root's, without a pool stamp.)
// trace:STORY-4648 | ai:claude
#[test]
fn story_4648_floor_hub_claim_reserves_a_type_nobody_used() {
    let w = World::new();
    let no_auto_claim = |c: &Clone| {
        let path = c.root.join(".aida/config.toml");
        let text = fs::read_to_string(&path).unwrap();
        let text = format!("{text}[block_allocation]\nauto_claim = false\n");
        fs::write(&path, text).unwrap();
    };
    let a = w.clone("a");
    no_auto_claim(&a);
    fs::write(
        a.root.join(".git/aida-allocation.toml"),
        "version = 1\nauthoritative = true\n",
    )
    .unwrap();
    let path = a.store.join("registry/blocks.yaml");
    assert!(!path.exists(), "no block before the shared one");
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(
        &path,
        hub_claim_yaml(&a.node())
            .replace("BUG", "'*'")
            .replace("  pool_id: hub:hub:'*'\n", "")
            .replace(": 500", ": 1"),
    )
    .unwrap();
    a.git(&a.store, &["add", "registry/blocks.yaml"]);
    a.git(&a.store, &["commit", "-qm", "shared block"]);
    a.git(&a.store, &["push", "-q", "origin", "aida-store"]);
    let out = a.add("spends the shared block", "story");
    assert!(out.status.success(), "{}", said(&out));
    let shared = a
        .blocks()
        .into_iter()
        .find(|b| b.type_prefix == "*")
        .unwrap();
    assert!(
        shared.next > shared.range_start,
        "{shared:?} {}",
        said(&out)
    );
    a.git(&a.store, &["push", "-q", "origin", "aida-store"]);

    // B clones the hub after A published its shared block in use.
    let b = w.clone("b");
    no_auto_claim(&b);
    b.ok(&["db", "block", "claim", "--type", "faq", "--size", "10"]);
    let faq: Vec<_> = w
        .hub_blocks()
        .into_iter()
        .filter(|blk| blk.type_prefix == "FAQ")
        .collect();
    assert_eq!(faq.len(), 1, "{faq:?}");
    assert!(faq[0].range_start > shared.range_end, "{faq:?} {shared:?}");

    let mut ids = Vec::new();
    // B first: its add publishes to the hub, and A pulls before it numbers.
    for (c, title) in [(&b, "b faq 1"), (&b, "b faq 2"), (&a, "a faq")] {
        let out = c.add(title, "faq");
        assert!(out.status.success(), "{}", said(&out));
        ids.push(c.by_title(title).agreed_id.expect("agreed FAQ id"));
    }
    let distinct: std::collections::BTreeSet<_> = ids.iter().collect();
    assert_eq!(distinct.len(), 3, "{ids:?}");
}

// trace:BUG-3079 | ai:codex
#[test]
fn bug_3079_add_retries_a_moved_ref_and_publishes_concurrent_adds() {
    use std::os::unix::fs::PermissionsExt;
    let w = World::new();
    let a = w.clone("a");
    let b = w.clone("b");
    for clone in [&a, &b] {
        // The minimal hub starts with an empty store. Exclude the same
        // clone-local files as an initialized store before testing rebase.
        use std::io::Write;
        let mut exclude = fs::OpenOptions::new()
            .append(true)
            .open(clone.root.join(".git/info/exclude"))
            .unwrap();
        writeln!(exclude, "\n.aida/node.toml\n.aida/dispenser.toml\n*.lock").unwrap();
        // Keep the first add above the automatic refill threshold.
        clone.ok(&["db", "block", "claim", "--type", "BUG", "--size", "100"]);
    }
    a.pull_store();
    assert_eq!(a.git(&a.store, &["status", "--porcelain"]), "");
    let base = a.git(&w.hub, &["rev-parse", "aida-store"]);

    // Prepare a real allocation by the other node. Hold its commit back
    // until the server has accepted the first proposal for processing.
    let out = b.add("incoming", "bug");
    assert!(out.status.success(), "{}", said(&out));
    let incoming = b.git(&w.hub, &["rev-parse", "aida-store"]);
    assert_ne!(base, incoming);
    a.git(
        &w.hub,
        &["update-ref", "refs/heads/aida-store", &base, &incoming],
    );
    let hook = w.hub.join("hooks/update");
    fs::write(&hook, format!(
        "#!/bin/sh\nset -e\nif test \"$1\" = refs/heads/aida-store && mkdir first 2>/dev/null; then\n  git update-ref \"$1\" {incoming} \"$2\"\nfi\nexit 0\n"
    )).unwrap();
    fs::set_permissions(&hook, fs::Permissions::from_mode(0o755)).unwrap();

    let out = a.add("retry", "bug");
    assert!(
        out.status.success(),
        "{}\n{}",
        said(&out),
        a.git(&a.store, &["status", "--porcelain"])
    );
    assert!(!said(&out).contains("server-side hook"), "{}", said(&out));
    assert!(said(&out).contains("pulling/retrying"), "{}", said(&out));
    assert!(w.hub.join("first").is_dir());
    let published = |title: &str| {
        let spec = a.by_title(title);
        let path =
            aida_core::object_store::relative_object_path(spec.spec_id.as_ref().unwrap()).unwrap();
        let object = a.git(&w.hub, &["show", &format!("aida-store:{path}")]);
        let id = spec.agreed_id.unwrap();
        assert!(object.contains(title) && object.contains(&id), "{object}");
        id
    };
    let incoming_id = published("incoming");
    assert_eq!(
        b.by_title("incoming").agreed_id.as_deref(),
        Some(incoming_id.as_str())
    );
    let retried_id = published("retry");
    assert_ne!(retried_id, incoming_id);

    std::thread::scope(|scope| {
        let one = scope.spawn(|| a.add("parallel first", "bug"));
        let two = a.add("parallel second", "bug");
        for out in [one.join().unwrap(), two] {
            assert!(out.status.success(), "{}", said(&out));
            assert!(!said(&out).contains("server-side hook"), "{}", said(&out));
        }
    });
    let ids = [
        incoming_id,
        retried_id,
        published("parallel first"),
        published("parallel second"),
    ];
    assert_eq!(
        ids.iter().collect::<std::collections::HashSet<_>>().len(),
        4
    );
}
