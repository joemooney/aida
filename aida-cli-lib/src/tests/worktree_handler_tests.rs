// trace:BUG-2476 | ai:codex
use super::*;

fn git(path: &std::path::Path, args: &[&str]) {
    let out = crate::test_git::git_command()
        .arg("-C")
        .arg(path)
        .args(args)
        .output()
        .unwrap_or_else(|e| panic!("git {:?} failed to spawn: {e}", args));
    assert!(
        out.status.success(),
        "git {:?} failed\nstdout:\n{}\nstderr:\n{}",
        args,
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
}

fn init_main_repo(path: &std::path::Path) {
    git(path, &["init", "-b", "main", "--quiet"]);
    git(path, &["config", "user.email", "aida@example.test"]);
    git(path, &["config", "user.name", "AIDA Test"]);
    git(path, &["commit", "--allow-empty", "-m", "base", "--quiet"]);
}

// The single shell line `worktree enter` emits — `cd '<escaped>'` — is the
// contract the `aida()` wrapper auto-evals; assert its exact shape.
#[test]
fn enter_cd_line_is_single_quoted_cd() {
    let line = enter_cd_line(std::path::Path::new("/home/joe/ai/aida-epic54"));
    assert_eq!(line, "cd '/home/joe/ai/aida-epic54'");
}

#[test]
fn enter_cd_line_escapes_apostrophes() {
    let line = enter_cd_line(std::path::Path::new("/tmp/o'brien/aida-epic1"));
    // The path's apostrophe must be escaped so the eval'd `cd` is one word.
    assert_eq!(line, "cd '/tmp/o'\\''brien/aida-epic1'");
}

#[test]
fn add_creates_worktree_with_focus_then_is_idempotent() {
    let repo = tempfile::tempdir().unwrap();
    let home = tempfile::tempdir().unwrap();
    init_main_repo(repo.path());

    // A fresh worktree uses the remote base without setting an upstream.
    // trace:BUG-2211 | ai:codex
    git(repo.path(), &["remote", "add", "origin", "."]);
    git(
        repo.path(),
        &["update-ref", "refs/remotes/origin/main", "HEAD"],
    );
    git(repo.path(), &["config", "branch.autoSetupMerge", "always"]);
    let config_path = repo.path().join(".git/config");
    let before = std::fs::read(&config_path).unwrap();

    // First add: creates the worktree, branch, and focus marker.
    let out = ensure_epic_worktree_core(repo.path(), home.path(), "EPIC-54", None, None)
        .expect("first add succeeds");
    assert_eq!(std::fs::read(config_path).unwrap(), before);
    assert!(out.created, "first add reports created");
    assert_eq!(out.branch, "epic-54-work");
    assert_eq!(out.focus, "EPIC-54");
    assert_eq!(out.path, home.path().join("ai").join("aida-epic54"));
    assert!(out.path.exists(), "worktree dir exists");

    // Focus marker written INSIDE the new worktree.
    let focus = crate::focus::read_focus_marker(&out.path);
    assert_eq!(focus.as_deref(), Some("EPIC-54"));

    // The new worktree is on the derived branch.
    let head = crate::test_git::git_command()
        .arg("-C")
        .arg(&out.path)
        .args(["rev-parse", "--abbrev-ref", "HEAD"])
        .output()
        .unwrap();
    assert_eq!(String::from_utf8_lossy(&head.stdout).trim(), "epic-54-work");

    // Second add: idempotent — reports already-exists, focus re-affirmed.
    let again = ensure_epic_worktree_core(repo.path(), home.path(), "EPIC-54", None, None)
        .expect("second add succeeds");
    assert!(!again.created, "re-run reports not-created");
    assert_eq!(again.path, out.path);
    assert_eq!(
        crate::focus::read_focus_marker(&again.path).as_deref(),
        Some("EPIC-54")
    );
}

#[test]
fn add_honors_path_and_branch_overrides() {
    let repo = tempfile::tempdir().unwrap();
    let home = tempfile::tempdir().unwrap();
    init_main_repo(repo.path());
    let custom = home.path().join("custom-tree");

    let out = ensure_epic_worktree_core(
        repo.path(),
        home.path(),
        "epic-7",
        Some(custom.to_str().unwrap()),
        Some("my-branch"),
    )
    .expect("override add succeeds");
    assert!(out.created);
    assert_eq!(out.path, custom);
    assert_eq!(out.branch, "my-branch");
    assert_eq!(out.focus, "EPIC-7");
    assert_eq!(
        crate::focus::read_focus_marker(&out.path).as_deref(),
        Some("EPIC-7")
    );
}

#[test]
fn list_branches_parse_pairs_path_to_short_branch() {
    let porcelain = "\
worktree /home/joe/ai/aida
HEAD aaa
branch refs/heads/main

worktree /home/joe/ai/aida-epic54
HEAD bbb
branch refs/heads/epic-54-work

worktree /home/joe/ai/aida-detached
HEAD ccc
detached
";
    let map = parse_worktree_branches(porcelain);
    assert_eq!(
        map.get(std::path::Path::new("/home/joe/ai/aida"))
            .map(String::as_str),
        Some("main")
    );
    assert_eq!(
        map.get(std::path::Path::new("/home/joe/ai/aida-epic54"))
            .map(String::as_str),
        Some("epic-54-work")
    );
    // The detached worktree has no branch line → absent from the map.
    assert!(!map.contains_key(std::path::Path::new("/home/joe/ai/aida-detached")));
}

// ── STORY-742: `aida worktree add|enter <spec>` (single-spec worktree) ──

fn mk_req(spec_id: &str, kind: RequirementType) -> aida_core::Requirement {
    let mut r = aida_core::Requirement::new(format!("req {spec_id}"), String::new());
    r.spec_id = Some(spec_id.to_string());
    r.req_type = kind;
    r
}

// The epic-vs-spec split: an EPIC (or an unresolved arg) keeps the legacy
// epic path; a resolved non-epic spec routes to the lease path with focus
// scoped to the spec itself.
#[test]
fn classify_target_routes_epic_vs_spec() {
    let epic = mk_req("EPIC-54", RequirementType::Epic);
    assert!(matches!(
        classify_worktree_target(Some(&epic), "EPIC-54"),
        WorktreeTarget::Epic
    ));

    let story = mk_req("STORY-742", RequirementType::Story);
    match classify_worktree_target(Some(&story), "story-742") {
        WorktreeTarget::Spec { display, focus } => {
            assert_eq!(display, "STORY-742", "canonical id resolved");
            assert_eq!(focus, "STORY-742", "focus scoped to the spec");
        }
        WorktreeTarget::Epic => panic!("a non-epic spec must take the spec path"),
    }

    // Unresolved arg → epic path (legacy behavior preserved).
    assert!(matches!(
        classify_worktree_target(None, "EPIC-99"),
        WorktreeTarget::Epic
    ));
}

// agreed_id wins over spec_id for the canonical display id.
#[test]
fn classify_target_prefers_agreed_id() {
    let mut story = mk_req("STORY-7-042", RequirementType::Story);
    story.agreed_id = Some("STORY-742".to_string());
    match classify_worktree_target(Some(&story), "STORY-7-042") {
        WorktreeTarget::Spec { display, focus } => {
            assert_eq!(display, "STORY-742");
            assert_eq!(focus, "STORY-742");
        }
        WorktreeTarget::Epic => panic!("resolved story must take the spec path"),
    }
}

// Fresh single-spec setup: mint runs, the outcome carries the epic-style
// path/branch and created=true, and focus is scoped to the spec. A second
// call with an existing lease re-enters WITHOUT minting.
#[test]
fn spec_worktree_core_mints_fresh_then_reenters_via_lease() {
    let home = tempfile::tempdir().unwrap();
    let expected_path = home.path().join("ai").join("aida-story742");

    let out = ensure_spec_worktree_core(
        home.path(),
        "STORY-742",
        "STORY-742",
        None,
        None,
        None,       // no existing lease
        |_p| false, // not a linked worktree
        |path, branch| {
            // The mint gets the epic-style path/branch the queue-work setup
            // would fork off origin/main.
            assert_eq!(path, home.path().join("ai").join("aida-story742"));
            assert_eq!(branch, "story-742-work");
            Ok((path.to_path_buf(), branch.to_string()))
        },
    )
    .expect("fresh spec setup succeeds");
    assert!(out.created, "fresh setup reports created");
    assert_eq!(out.path, expected_path);
    assert_eq!(out.branch, "story-742-work");
    assert_eq!(out.focus, "STORY-742");
    assert_eq!(
        crate::focus::read_focus_marker(&out.path).as_deref(),
        Some("STORY-742"),
        "focus marker written INSIDE the new worktree"
    );

    // Re-enter: a lease already covers the spec → mint MUST NOT run, the
    // outcome reports not-created at the lease's worktree path.
    let lease_path = home.path().join("ai").join("aida-story742");
    let again = ensure_spec_worktree_core(
        home.path(),
        "STORY-742",
        "STORY-742",
        None,
        None,
        Some((
            lease_path.clone(),
            "story-742-work".to_string(),
            "019f768atest".to_string(),
            true,
        )),
        |_p| true, // the lease path is a live linked worktree
        |_p, _b| panic!("mint must NOT run when a lease already exists"),
    )
    .expect("re-enter succeeds");
    assert!(!again.created, "re-enter reports not-created");
    assert_eq!(again.path, lease_path);
    assert_eq!(again.branch, "story-742-work");
    assert_eq!(again.lease_id.as_deref(), Some("019f768atest"));
    assert!(again.has_session_env);
}

#[test]
fn enter_shell_payload_cd_then_sources_session_env() {
    let tree = tempfile::tempdir().unwrap();
    let aida_dir = tree.path().join(".aida");
    std::fs::create_dir_all(&aida_dir).unwrap();
    // A tempdir target, absolute on every OS (a `/tmp/...` literal has no
    // drive on Windows, so the absolute-path filter drops it).
    // trace:BUG-1648 | ai:claude
    let export = format!(
        "export CARGO_TARGET_DIR='{}'\n",
        tree.path().join("target").display()
    );
    std::fs::write(aida_dir.join("session-env.sh"), &export).unwrap();

    let payload = enter_shell_payload(tree.path(), "STORY-742", None);
    assert!(payload.starts_with(&format!("{}\n", enter_cd_line(tree.path()))));
    assert!(payload.contains(&export), "{payload}");
    // TASK-1160: the payload also splices the ambient worktree PS1 segment.
    assert!(payload.contains("export AIDA_WT_PS1_PREFIX='(wt:STORY-742) '\n"));
    assert!(payload.contains("export PS1=\"$AIDA_WT_PS1_PREFIX$PS1\"\n"));
}

// TASK-1160: the enter payload splices the PS1 indicator even for a worktree
// with no session-env shim (epic-scoped trees), and the exit payload is the
// exact inverse contract: cd back + unset the session exports + strip PS1.
// trace:TASK-1160 | ai:claude
#[test]
fn enter_payload_without_session_env_still_splices_ps1() {
    let tree = tempfile::tempdir().unwrap();
    let payload = enter_shell_payload(tree.path(), "EPIC-54", None);
    assert!(payload.starts_with(&format!("{}\n", enter_cd_line(tree.path()))));
    assert!(payload.contains("export AIDA_WT_PS1_PREFIX='(wt:EPIC-54) '\n"));
}

// trace:TASK-1160 | ai:claude
#[test]
fn exit_payload_is_the_inverse_of_enter() {
    let main_root = std::path::Path::new("/home/joe/ai/aida");
    let payload = crate::worktree::exit_shell_payload(main_root, &["AIDA_AGENT_TYPE".to_string()]);
    assert!(payload.starts_with("cd '/home/joe/ai/aida'\n"));
    assert!(payload
        .contains("unset AIDA_SESSION_ID CARGO_TARGET_DIR AIDA_WT_LEASE_FILE AIDA_AGENT_TYPE\n"));
    assert!(payload.contains("unset AIDA_WT_PS1_PREFIX\n"));
    // Never re-exports anything: exit only removes state.
    assert!(!payload.contains("export "));
}

/// BUG-780: entering a spec worktree records the lease file backing the
/// marker, so a later prompt can tell the session is gone.
// trace:BUG-780 | ai:claude
#[test]
fn enter_payload_records_the_lease_file_when_a_session_backs_the_worktree() {
    let tree = tempfile::tempdir().unwrap();
    let lease = std::path::Path::new("/home/joe/ai/aida/.aida/sessions/019f7683.toml");
    let payload = enter_shell_payload(tree.path(), "BUG-780", Some(lease));
    assert!(payload
        .contains("export AIDA_WT_LEASE_FILE='/home/joe/ai/aida/.aida/sessions/019f7683.toml'\n"));
}

/// BUG-780: a carried session id resolves against the live leases exactly, or
/// by the short form the session verbs print. No match = dangling.
// trace:BUG-780 | ai:claude
#[test]
fn carried_session_id_matches_full_and_short_lease_ids() {
    assert!(lease_id_matches("019f7683ab12", "019f7683ab12"));
    assert!(lease_id_matches("019f7683ab12", "019f7683")); // the printed short id
    assert!(lease_id_matches("019F7683AB12", "019f7683ab12")); // case-insensitive
    assert!(lease_id_matches("019f7683ab12", "  019f7683ab12  ")); // trimmed
                                                                   // A too-short prefix must not fuzzy-match a live lease.
    assert!(!lease_id_matches("019f7683ab12", "019f"));
    // The dangling case: the session was ended from another shell.
    assert!(!lease_id_matches("019f7683ab12", "0a0a0a0a0a0a"));
    assert!(!lease_id_matches("019f7683ab12", ""));
}

/// BUG-780: cwd only answers "am I standing in a scoped worktree" — the main
/// checkout (and a cwd outside any checkout / project) is not one, which is
/// exactly the case that used to make `exit` a no-op while the shell still
/// carried the session.
// trace:BUG-780 | ai:claude
#[test]
fn scoped_worktree_detection_is_cwd_only() {
    let main = std::path::Path::new("/home/joe/ai/aida");
    let wt = std::path::Path::new("/home/joe/ai/aida-bug780");
    assert_eq!(
        scoped_worktree_for_exit(Some(wt), Some(main)),
        Some(wt.to_path_buf())
    );
    // Standing in the main checkout: nothing to cd out of.
    assert_eq!(scoped_worktree_for_exit(Some(main), Some(main)), None);
    // Outside any git checkout, or outside any AIDA project.
    assert_eq!(scoped_worktree_for_exit(None, Some(main)), None);
    assert_eq!(scoped_worktree_for_exit(Some(wt), None), None);
}

/// BUG-780: the wrapper's self-heal capability is its own token — a wrapper
/// that evals `worktree exit` but predates the stale-marker hook must not be
/// assumed to clear a dangling marker on its own.
// trace:BUG-780 | ai:claude
#[test]
fn stale_marker_self_heal_is_its_own_wrapper_capability() {
    assert!(wrapper_marker_has_cap(
        Some("role,session,dev,worktree,worktree-exit,worktree-stale"),
        "worktree-stale"
    ));
    assert!(!wrapper_marker_has_cap(
        Some("role,session,dev,worktree,worktree-exit"),
        "worktree-stale"
    ));
    assert!(!wrapper_marker_has_cap(None, "worktree-stale"));
}

/// BUG-780: drive the wrapper's stale-marker prompt hook through a real bash.
/// A live lease file leaves the marker alone; a lease that has been removed
/// (session ended elsewhere) strips the `(wt:)` segment and clears the
/// dangling session env — the `unset AIDA_SESSION_ID` the operator otherwise
/// has to know by hand.
// trace:BUG-780 | ai:claude
#[test]
#[cfg(unix)]
fn wrapper_prompt_hook_clears_a_dangling_marker_in_bash() {
    let dir = tempfile::tempdir().unwrap();
    let lease = dir.path().join("019f7683.toml");
    std::fs::write(&lease, "id = \"019f7683\"\n").unwrap();

    let run = |lease_file: &str| -> String {
        let script = format!(
            "{helpers}\n\
             PS1='(wt:BUG-780) (aida-release) \\u@\\h$ '\n\
             export AIDA_WT_PS1_PREFIX='(wt:BUG-780) '\n\
             export AIDA_SESSION_ID='019f7683'\n\
             export AIDA_WT_LEASE_FILE='{lease_file}'\n\
             _aida_wt_prompt_marker\n\
             echo \"ps1:$PS1\"\n\
             echo \"marker:${{AIDA_WT_PS1_PREFIX-unset}}\"\n\
             echo \"session:${{AIDA_SESSION_ID-unset}}\"\n",
            helpers = crate::shell_wrapper::SHELL_HELPERS,
            lease_file = lease_file,
        );
        let out = std::process::Command::new("bash")
            .arg("-c")
            .arg(&script)
            .output()
            .expect("bash available");
        assert!(
            out.status.success(),
            "hook script failed:\n{}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).to_string()
    };

    // Live lease → the marker is real, leave it (and the session env) alone.
    let live = run(&lease.display().to_string());
    assert!(
        live.contains("ps1:(wt:BUG-780) (aida-release) \\u@\\h$ "),
        "live session keeps its marker:\n{live}"
    );
    assert!(live.contains("session:019f7683"), "{live}");

    // Session ended elsewhere → the lease file is gone, so the marker is
    // dangling: strip it and clear the carried session env.
    std::fs::remove_file(&lease).unwrap();
    let dangling = run(&lease.display().to_string());
    assert!(
        dangling.contains("ps1:(aida-release) \\u@\\h$ "),
        "dangling marker is stripped, dev prefix survives:\n{dangling}"
    );
    assert!(
        !dangling.contains("(wt:"),
        "no live marker left:\n{dangling}"
    );
    assert!(dangling.contains("marker:unset"), "{dangling}");
    assert!(dangling.contains("session:unset"), "{dangling}");
}

// A worktree already registered (git) at the default path but carrying no
// lease re-affirms focus without minting.
#[test]
fn spec_worktree_core_registered_without_lease_reaffirms() {
    let home = tempfile::tempdir().unwrap();
    let out = ensure_spec_worktree_core(
        home.path(),
        "TASK-100",
        "TASK-100",
        None,
        None,
        None,      // no lease
        |_p| true, // but already a registered git worktree
        |_p, _b| panic!("mint must NOT run for an already-registered worktree"),
    )
    .expect("registered re-affirm succeeds");
    assert!(!out.created);
    assert_eq!(out.path, home.path().join("ai").join("aida-task100"));
    assert_eq!(out.branch, "task-100-work");
    assert_eq!(
        crate::focus::read_focus_marker(&out.path).as_deref(),
        Some("TASK-100")
    );
}

// --path / --branch overrides flow through to the mint and the outcome.
#[test]
fn spec_worktree_core_honors_path_and_branch_overrides() {
    let home = tempfile::tempdir().unwrap();
    let custom = home.path().join("custom-spec-tree");
    let out = ensure_spec_worktree_core(
        home.path(),
        "STORY-742",
        "STORY-742",
        Some(custom.to_str().unwrap()),
        Some("my-spec-branch"),
        None,
        |_p| false,
        |path, branch| {
            assert_eq!(path, custom.as_path());
            assert_eq!(branch, "my-spec-branch");
            Ok((path.to_path_buf(), branch.to_string()))
        },
    )
    .expect("override setup succeeds");
    assert!(out.created);
    assert_eq!(out.path, custom);
    assert_eq!(out.branch, "my-spec-branch");
    assert_eq!(out.focus, "STORY-742");
}

/// BUG-2143: an existing lease with NO worktree (an `aida claim` lease) is not
/// re-entered — the fresh mint runs and its real path is reported — and a mint
/// that reports an empty path is an error, never a blank success.
// trace:BUG-2143 | ai:claude
#[test]
fn spec_worktree_core_ignores_worktreeless_lease_and_rejects_empty_path() {
    let home = tempfile::tempdir().unwrap();
    let minted = std::cell::Cell::new(false);
    let out = ensure_spec_worktree_core(
        home.path(),
        "BUG-2143",
        "BUG-2143",
        None,
        None,
        Some((
            std::path::PathBuf::new(),
            "main".to_string(),
            "01a13f58claim".to_string(),
            false,
        )),
        |p| is_linked_worktree("", p, home.path()),
        |path, branch| {
            minted.set(true);
            Ok((path.to_path_buf(), branch.to_string()))
        },
    )
    .expect("a claim lease must not block creating the worktree");
    assert!(
        minted.get(),
        "the worktree must be minted, not the claim re-entered"
    );
    assert!(out.created);
    assert_eq!(
        out.path,
        crate::worktree::default_worktree_path(home.path(), "BUG-2143")
    );

    let Err(err) = ensure_spec_worktree_core(
        home.path(),
        "BUG-2143",
        "BUG-2143",
        None,
        None,
        None,
        |_p| false,
        |_p, _b| Ok((std::path::PathBuf::new(), String::new())),
    ) else {
        panic!("an empty minted path is never success");
    };
    assert!(err.to_string().contains("no path"), "{err}");

    let missing = home.path().join("nope");
    assert!(ensure_worktree_on_disk(&missing, "BUG-2143").is_err());
    assert!(ensure_worktree_on_disk(std::path::Path::new(""), "BUG-2143").is_err());
    assert!(ensure_worktree_on_disk(std::path::Path::new("  "), "BUG-2143").is_err());
    // A bare dir holding only the focus marker's `.aida` is NOT a worktree —
    // the after-the-fact `is_dir` check this replaces always read as good.
    let bare = home.path().join("bare");
    std::fs::create_dir_all(bare.join(".aida")).unwrap();
    assert!(ensure_worktree_on_disk(&bare, "BUG-2143").is_err());
    std::fs::write(bare.join(".git"), "gitdir: /x\n").unwrap();
    assert!(ensure_worktree_on_disk(&bare, "BUG-2143").is_ok());
}

/// BUG-2143 end-to-end through the core with the PRODUCTION worktree check: a
/// lease whose worktree directory was deleted by hand (git still lists it as
/// prunable) is not re-entered — the check runs BEFORE the focus marker, so no
/// bare `<path>/.aida` dir is left behind as "success" — and a fresh worktree
/// is minted at the default path instead.
// trace:BUG-2143 | ai:claude
#[test]
fn spec_worktree_core_mints_fresh_when_lease_tree_was_deleted() {
    let repo = tempfile::tempdir().unwrap();
    let home = tempfile::tempdir().unwrap();
    init_main_repo(repo.path());
    let path = crate::worktree::default_worktree_path(home.path(), "BUG-2143");
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    git(
        repo.path(),
        &[
            "worktree",
            "add",
            "-q",
            "-b",
            "bug-2143-work",
            path.to_str().unwrap(),
        ],
    );
    std::fs::remove_dir_all(&path).unwrap(); // deleted by hand
    let porcelain = worktree_porcelain(repo.path());
    assert!(
        crate::worktree::is_registered(&porcelain, &path),
        "git still lists the deleted tree (prunable) — the trap"
    );

    let minted = std::cell::Cell::new(false);
    let out = ensure_spec_worktree_core(
        home.path(),
        "BUG-2143",
        "BUG-2143",
        None,
        None,
        Some((
            path.clone(),
            "bug-2143-work".to_string(),
            "staleleaseid".to_string(),
            false,
        )),
        |p| is_linked_worktree(&porcelain, p, repo.path()),
        |p, branch| {
            assert!(!p.exists(), "no bare dir may be created before the mint");
            minted.set(true);
            crate::worktree_gc::lossless_prune_worktrees(repo.path());
            git(
                repo.path(),
                &[
                    "worktree",
                    "add",
                    "-q",
                    p.to_str().unwrap(),
                    "bug-2143-work",
                ],
            );
            Ok((p.to_path_buf(), branch.to_string()))
        },
    )
    .expect("a deleted lease tree must be re-minted, not reported");
    assert!(minted.get(), "the stale lease must not be re-entered");
    assert!(out.created);
    assert_eq!(out.lease_id, None, "the stale lease id is not reported");
    assert!(
        path.join(".git").exists(),
        "a real worktree, not a bare dir"
    );
    ensure_worktree_on_disk(&out.path, &out.focus).expect("on-disk guard agrees");
}

/// BUG-2143: the linked-worktree probe the re-entry relies on rejects every
/// informational path an advisory claim can record.
// trace:BUG-2143 | ai:claude
#[test]
fn is_linked_worktree_rejects_blank_main_root_missing_and_bare_paths() {
    let repo = tempfile::tempdir().unwrap();
    let home = tempfile::tempdir().unwrap();
    init_main_repo(repo.path());
    let wt = home.path().join("aida-bug-2143");
    git(
        repo.path(),
        &["worktree", "add", "-q", "-b", "w", wt.to_str().unwrap()],
    );
    let porcelain = worktree_porcelain(repo.path());
    let main = repo.path();
    assert!(is_linked_worktree(&porcelain, &wt, main));
    assert!(!is_linked_worktree(
        &porcelain,
        std::path::Path::new(""),
        main
    ));
    assert!(!is_linked_worktree(
        &porcelain,
        std::path::Path::new("   "),
        main
    ));
    assert!(
        !is_linked_worktree(&porcelain, main, main),
        "the primary checkout"
    );
    assert!(
        !is_linked_worktree(&porcelain, &home.path().join("aida-bug-x"), main),
        "a path that does not exist"
    );
    let bare = home.path().join("bare");
    std::fs::create_dir_all(bare.join(".aida")).unwrap();
    assert!(
        !is_linked_worktree(&porcelain, &bare, main),
        "a non-git dir"
    );
}

fn task_1784_lease(id: &str, path: &str, started: &str) -> SessionLease {
    let mut t = toml::Table::new();
    for (k, v) in [
        ("id", id),
        ("scope", "TASK-1784"),
        ("slug", "task-1784"),
        ("owner", "u"),
        ("worktree_path", path),
        ("branch", "task-1784"),
        ("started_at", started),
        ("hostname", "h"),
    ] {
        t.insert(k.to_string(), toml::Value::String(v.to_string()));
    }
    if let Some(namespace) = aida_core::pid_observer::current_pid_namespace() {
        t.insert(
            "pid_namespace".into(),
            toml::Value::Integer(namespace as i64),
        );
    }
    t.try_into().unwrap()
}

/// Facts for a lease that is provably dead: same host, path gone, owner gone.
fn task_1784_dead() -> LeaseDeathFacts {
    LeaseDeathFacts {
        same_host: true,
        tree_exists: Some(false),
        owner_gone: Some(true),
        owner_is_caller: false,
        tree_active: false,
    }
}

/// TASK-1784: only a lease that is provably dead — absolute path confirmed
/// gone, same host, owner gone (or the caller itself), nothing active there —
/// is ended implicitly. Anything else blocks and is named.
// trace:TASK-1784 | ai:claude
#[test]
fn classify_unreenterable_leases_ends_only_provably_dead_sessions() {
    let root = tempfile::tempdir().unwrap();
    let gone = root.path().join("aida-task-1784");
    let gone = gone.to_str().unwrap();
    let here = root.path().to_str().unwrap();
    let dead_lease = task_1784_lease("aaaaaaaaaaaa", gone, "2026-10-01T00:00:00Z");

    assert!(matches!(
        classify_unreenterable_leases(Vec::new(), |_| task_1784_dead()),
        UnreenterableLeases::None
    ));
    match classify_unreenterable_leases(vec![dead_lease.clone()], |_| task_1784_dead()) {
        UnreenterableLeases::Dead(d) => assert_eq!(d.len(), 1),
        other => panic!("a deleted tree with a gone owner is dead, got {other:?}"),
    }
    // The caller's own shell as owner counts as gone.
    let own = LeaseDeathFacts {
        owner_gone: Some(false),
        owner_is_caller: true,
        ..task_1784_dead()
    };
    assert!(lease_is_dead(&dead_lease, own), "the caller's own lease");

    // Each missing proof of death blocks on its own.
    for (why, f) in [
        (
            "owner alive",
            LeaseDeathFacts {
                owner_gone: Some(false),
                ..task_1784_dead()
            },
        ),
        (
            "owner unknown",
            LeaseDeathFacts {
                owner_gone: None,
                ..task_1784_dead()
            },
        ),
        (
            "foreign host",
            LeaseDeathFacts {
                same_host: false,
                ..task_1784_dead()
            },
        ),
        (
            "path exists",
            LeaseDeathFacts {
                tree_exists: Some(true),
                ..task_1784_dead()
            },
        ),
        (
            "path unprobeable (EACCES/unmounted)",
            LeaseDeathFacts {
                tree_exists: None,
                ..task_1784_dead()
            },
        ),
        (
            "path still active",
            LeaseDeathFacts {
                tree_active: true,
                ..task_1784_dead()
            },
        ),
    ] {
        match classify_unreenterable_leases(vec![dead_lease.clone()], |_| f) {
            UnreenterableLeases::Blocking(l) => assert_eq!(l.id, "aaaaaaaaaaaa", "{why}"),
            other => panic!("{why} must block, got {other:?}"),
        }
    }

    // Mixed: the dead lease is not ended while a live holder exists.
    match classify_unreenterable_leases(
        vec![
            dead_lease.clone(),
            task_1784_lease("bbbbbbbbbbbb", here, "2026-10-02T00:00:00Z"),
        ],
        |l| LeaseDeathFacts {
            tree_exists: Some(l.id != "aaaaaaaaaaaa"),
            ..task_1784_dead()
        },
    ) {
        UnreenterableLeases::Blocking(l) => assert_eq!(l.id, "bbbbbbbbbbbb"),
        other => panic!("project-root lease blocks, got {other:?}"),
    }
    for path in ["", "  ", "relative/path"] {
        assert!(
            matches!(
                classify_unreenterable_leases(
                    vec![task_1784_lease(
                        "cccccccccccc",
                        path,
                        "2026-10-01T00:00:00Z"
                    )],
                    |_| task_1784_dead()
                ),
                UnreenterableLeases::Blocking(_)
            ),
            "{path:?} is never treated as a deleted tree"
        );
    }

    let msg = unreenterable_lease_message(
        "TASK-1784",
        &task_1784_lease("bbbbbbbbbbbb", here, "2026-10-02T00:00:00Z"),
    );
    assert!(msg.contains("aida session end bbbbbbbb"), "{msg}");
    assert!(msg.contains(here), "{msg}");
    let blank = unreenterable_lease_message(
        "TASK-1784",
        &task_1784_lease("cccccccccccc", "", "2026-10-01T00:00:00Z"),
    );
    assert!(blank.contains("with no worktree"), "{blank}");
}

/// TASK-1784: the caller match needs the pid AND its start identity, and never
/// applies to an agent-backed lease (its active pid is authoritative).
// trace:TASK-1784 | ai:claude
#[test]
fn probe_lease_death_facts_matches_the_caller_only_by_pid_and_start_identity() {
    let root = tempfile::tempdir().unwrap();
    let gone = root.path().join("aida-task-1784");
    let mut lease = task_1784_lease(
        "aaaaaaaaaaaa",
        gone.to_str().unwrap(),
        "2026-10-01T00:00:00Z",
    );
    lease.creator_pid = Some(4242);
    lease.creator_pid_start_time = Some("t0".into());
    let active = std::collections::HashSet::new();
    let probe = |l: &SessionLease, caller| probe_lease_death_facts(l, "h", caller, &active);

    let f = probe(&lease, Some((4242, Some("t0"))));
    assert!(f.owner_is_caller && f.same_host);
    assert_eq!(f.tree_exists, Some(false));
    assert!(
        !probe(&lease, Some((4242, Some("t1")))).owner_is_caller,
        "recycled pid"
    );
    assert!(
        !probe(&lease, Some((4242, None))).owner_is_caller,
        "no start identity"
    );
    assert!(
        !probe(&lease, Some((1, Some("t0")))).owner_is_caller,
        "another pid"
    );
    assert!(!probe(&lease, None).owner_is_caller);
    assert!(!probe_lease_death_facts(&lease, "other-host", None, &active).same_host);
    lease.active_pid = Some(4242);
    assert!(
        !probe(&lease, Some((4242, Some("t0")))).owner_is_caller,
        "agent lease"
    );
}

/// BUG-2425 (finding 4): worktree GC never reaps the tree of a lease whose pids
/// were recorded in another PID namespace while it is within its backstop:
/// the lease keeps the tree active and its owner is unknown, not gone. Once
/// the 24h backstop expires the lease is judged on its other gates.
// trace:BUG-2425 | ai:claude
#[test]
fn bug_2425_worktree_gc_keeps_a_foreign_namespace_lease_tree() {
    let root = tempfile::tempdir().unwrap();
    let tree = root.path().join("aida-bug-2425");
    std::fs::create_dir_all(&tree).unwrap();
    let now = chrono::Utc::now();
    let mut lease = task_1784_lease("dddddddddddd", tree.to_str().unwrap(), &now.to_rfc3339());
    lease.pid_namespace = Some(crate::agent_registry::current_pid_namespace().unwrap_or(0) ^ 1);
    lease.active_pid = Some(u32::MAX - 1);
    lease.active_pid_start_time = Some("linux-starttime:1".into());
    let path = lease_path(root.path(), &lease.id);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(&path, toml::to_string_pretty(&lease).unwrap()).unwrap();

    // The tree a fresh foreign lease names counts as active, so the GC
    // verdict and reap's worktree gate both keep it.
    let active = crate::worktree_gc::active_worktree_paths(root.path());
    assert!(active.contains(&tree.canonicalize().unwrap()), "{active:?}");

    // Even with the tree deleted, a fresh foreign lease is not provably dead:
    // its pid is not probed, so its owner is unknown.
    std::fs::remove_dir_all(&tree).unwrap();
    let none = std::collections::HashSet::new();
    let facts = probe_lease_death_facts(&lease, "h", None, &none);
    assert_eq!(facts.owner_gone, None);
    assert!(!lease_is_dead(&lease, facts));

    // Past the backstop the age is independent evidence the owner is gone.
    lease.started_at = now - chrono::Duration::hours(25);
    let facts = probe_lease_death_facts(&lease, "h", None, &none);
    assert_eq!(facts.owner_gone, Some(true));
    assert!(lease_is_dead(&lease, facts));
}
