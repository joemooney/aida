//! `aida queue add <SPEC> --for <role>` wrote into the CALLING user's queue
//! file, and every reader resolved only its own file — so a routing written by
//! an agent advisor seat was invisible to the human who actually wore that
//! role, and `queue work` then blamed a lost lease for it.
//!
//! These cover the read-side fallback: a role-routed entry written under user
//! A is visible to (and workable by) user B holding that role, the entry is
//! attributed to the routing user, the stored keys are untouched, and the
//! not-in-your-queue diagnostic names the real holder instead of guessing at a
//! lease.
// trace:BUG-774 | ai:claude

// trace:BUG-2017 | ai:codex — explicit positive global-ID fixture.
use crate::queue_role_fallback;
use aida_core::{QueueEntry, Storage};

/// Build a store with one plain spec and return its uuid.
fn seed_spec(root: &std::path::Path, spec_id: &str) -> uuid::Uuid {
    use aida_core::db::{DatabaseBackend, GitBackend};
    let backend = crate::test_env::home_fixture_backend(root).unwrap();
    let mut store = aida_core::RequirementsStore::default();
    let mut req = aida_core::Requirement::new(format!("{spec_id} title"), String::new());
    req.req_type = aida_core::RequirementType::Task;
    req.spec_id = Some(spec_id.to_string());
    req.status = aida_core::RequirementStatus::Approved;
    let id = req.id;
    store.requirements.push(req);
    backend.save(&store).unwrap();
    id
}

fn entry_for(user: &str, req: uuid::Uuid, role: Option<&str>, position: i64) -> QueueEntry {
    QueueEntry {
        user_id: user.to_string(),
        requirement_id: req,
        position,
        added_by: user.to_string(),
        note: None,
        added_at: chrono::Utc::now(),
        for_role: role.map(str::to_string),
        for_scope: None,
        for_session: None,
        added_by_machine: None,
    }
}

/// The headline repro: user A (an agent advisor seat) routes a spec `--for
/// implementer`; user B, who wears the implementer role, must SEE it — and the
/// routing user's queue file must be left exactly as written.
#[test]
fn role_routed_entry_written_by_one_user_is_visible_to_the_role_holder() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("aida-store");
    let routed = seed_spec(&root, "TASK-7740");
    let mine = seed_spec(&root, "TASK-7741");
    let storage = Storage::new(&root);

    // The advisor seat routes work to whoever wears `implementer`.
    storage
        .queue_add(entry_for(
            "claude-advisor-1",
            routed,
            Some("implementer"),
            1000,
        ))
        .unwrap();
    // The human has their own, unrelated, entry.
    storage
        .queue_add(entry_for("joe", mine, Some("implementer"), 1000))
        .unwrap();

    // Own-file-only read: the routed spec is nowhere to be seen (the bug).
    let own = storage.queue_list("joe", false).unwrap();
    assert_eq!(own.len(), 1, "own file holds only the human's own entry");
    assert!(!own.iter().any(|e| e.requirement_id == routed));

    // Role-fallback read: the routed spec surfaces for the implementer.
    let seen = queue_role_fallback::queue_list_with_role_fallback(
        &storage,
        "joe",
        Some("implementer"),
        false,
    )
    .unwrap();
    assert_eq!(seen.len(), 2, "own entry plus the peer's routing: {seen:?}");
    let surfaced = seen
        .iter()
        .find(|e| e.requirement_id == routed)
        .expect("the peer-routed entry must be visible to the role holder");

    // Attribution: it is visibly the routing user's, not ours.
    assert_eq!(
        queue_role_fallback::routed_by_other_user(surfaced, "joe"),
        Some("claude-advisor-1"),
        "a surfaced foreign entry must name the user who routed it"
    );
    // Our own entry is NOT attributed elsewhere.
    let own_entry = seen.iter().find(|e| e.requirement_id == mine).unwrap();
    assert_eq!(
        queue_role_fallback::routed_by_other_user(own_entry, "joe"),
        None
    );

    // The storage invariant: the routing user's file is untouched — the key,
    // the stored user_id, and added_by all stay as written.
    let routing_file = storage.queue_list("claude-advisor-1", false).unwrap();
    assert_eq!(routing_file.len(), 1);
    assert_eq!(routing_file[0].user_id, "claude-advisor-1");
    assert_eq!(routing_file[0].added_by, "claude-advisor-1");
    assert!(root.join("registry/queues/claude-advisor-1.yaml").exists());
    assert_eq!(
        storage.queue_list("joe", false).unwrap().len(),
        1,
        "the reader must not have copied the foreign entry into our file"
    );
}

/// A routing for a DIFFERENT role stays invisible — the fallback widens by
/// role, it does not merge every peer's queue into yours.
#[test]
fn fallback_only_surfaces_entries_routed_to_the_callers_role() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("aida-store");
    let for_reviewer = seed_spec(&root, "TASK-7742");
    let storage = Storage::new(&root);
    storage
        .queue_add(entry_for("alice", for_reviewer, Some("reviewer"), 1000))
        .unwrap();

    let as_implementer = queue_role_fallback::queue_list_with_role_fallback(
        &storage,
        "joe",
        Some("implementer"),
        false,
    )
    .unwrap();
    assert!(as_implementer.is_empty(), "{as_implementer:?}");

    let as_reviewer = queue_role_fallback::queue_list_with_role_fallback(
        &storage,
        "joe",
        Some("reviewer"),
        false,
    )
    .unwrap();
    assert_eq!(as_reviewer.len(), 1);
}

/// Identity comparison folds case through the shared canonical helper: a shell
/// reporting `Joe` must not see its OWN queue file as a foreign one.
#[test]
fn own_queue_file_is_never_treated_as_foreign_across_case() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("aida-store");
    let spec = seed_spec(&root, "TASK-7743");
    let storage = Storage::new(&root);
    storage
        .queue_add(entry_for("joe", spec, Some("implementer"), 1000))
        .unwrap();

    // `Joe` resolves to the existing `joe.yaml`; the entry is ours, once.
    let seen = queue_role_fallback::queue_list_with_role_fallback(
        &storage,
        "Joe",
        Some("implementer"),
        false,
    )
    .unwrap();
    assert_eq!(seen.len(), 1, "no duplicate from the case-variant path");
    assert_eq!(
        queue_role_fallback::routed_by_other_user(&seen[0], "Joe"),
        None,
        "a case-only identity difference is the SAME person"
    );
}

/// A spec already in your own queue never doubles up because a peer routed it
/// too.
#[test]
fn own_entry_wins_over_a_duplicate_peer_routing() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("aida-store");
    let spec = seed_spec(&root, "TASK-7744");
    let storage = Storage::new(&root);
    storage
        .queue_add(entry_for("joe", spec, Some("implementer"), 1000))
        .unwrap();
    storage
        .queue_add(entry_for("alice", spec, Some("implementer"), 500))
        .unwrap();

    let seen = queue_role_fallback::queue_list_with_role_fallback(
        &storage,
        "joe",
        Some("implementer"),
        false,
    )
    .unwrap();
    assert_eq!(seen.len(), 1, "deduped by requirement id: {seen:?}");
    assert_eq!(seen[0].user_id, "joe");
}

/// With no role context the reader keeps the historical own-file-only view.
#[test]
fn no_role_means_no_fallback() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("aida-store");
    let spec = seed_spec(&root, "TASK-7745");
    let storage = Storage::new(&root);
    storage
        .queue_add(entry_for("alice", spec, Some("implementer"), 1000))
        .unwrap();

    let seen =
        queue_role_fallback::queue_list_with_role_fallback(&storage, "joe", None, false).unwrap();
    assert!(seen.is_empty(), "{seen:?}");
}

/// `queue work` must be able to work a spec a peer routed to our role — the
/// plan resolves to that entry instead of erroring.
#[test]
fn queue_work_resolves_a_peer_routed_entry() {
    // Held for the whole test (fixture writes through the resolve), not just
    // the read, so no sibling env swap can interleave. trace:BUG-1666 | ai:claude
    let _env = crate::test_env::EnvVarGuard::set("AIDA_SESSION_ROLE", "implementer");
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("aida-store");
    let spec = seed_spec(&root, "TASK-7746");
    let storage = Storage::new(&root);
    storage
        .queue_add(entry_for(
            "claude-advisor-1",
            spec,
            Some("implementer"),
            1000,
        ))
        .unwrap();

    let plan = crate::queue_cmd::resolve_queue_work_plan(
        &storage,
        "joe",
        Some("TASK-7746"),
        None,
        /* strict */ true,
        /* dry_run */ false,
        /* force_needs_attention */ false,
        None,
    )
    .expect("a peer-routed entry must be workable by the role holder");
    assert_eq!(plan.entries.len(), 1);
    assert_eq!(plan.entries[0].spec_id, "TASK-7746");
}

/// TASK-1-136: completing a role-routed item from the role holder's session must
/// remove the row from the queue identity that owns it, not just from the local
/// shell user's empty queue file.
#[test]
fn remove_visible_queue_entry_dequeues_peer_routed_work() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("aida-store");
    let spec = seed_spec(&root, "TASK-1136");
    let storage = Storage::new(&root);
    storage
        .queue_add(entry_for(
            "role:implementer",
            spec,
            Some("implementer"),
            1000,
        ))
        .unwrap();

    queue_role_fallback::remove_visible_queue_entry(&storage, "joe", &spec, Some("implementer"))
        .unwrap();

    assert!(
        storage
            .queue_list("role:implementer", true)
            .unwrap()
            .is_empty(),
        "completion must remove the foreign routed row"
    );
    assert!(
        queue_role_fallback::queue_list_with_role_fallback(
            &storage,
            "joe",
            Some("implementer"),
            true,
        )
        .unwrap()
        .is_empty(),
        "the role-fallback readback must no longer surface the completed item"
    );
}

/// The secondary bug: when a spec is queued by SOMEONE ELSE, say so — don't
/// blame a lost lease. Here the caller wears a different role, so the fallback
/// doesn't surface it and we fall through to the diagnostic.
#[test]
fn not_in_your_queue_diagnostic_names_the_holder_instead_of_a_lost_lease() {
    // Held for the whole test (fixture writes through the resolve), not just
    // the read, so no sibling env swap can interleave. trace:BUG-1666 | ai:claude
    let _env = crate::test_env::EnvVarGuard::set("AIDA_SESSION_ROLE", "advisor");
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("aida-store");
    let spec = seed_spec(&root, "TASK-7747");
    let storage = Storage::new(&root);
    storage
        .queue_add(entry_for(
            "claude-advisor-1",
            spec,
            Some("implementer"),
            1000,
        ))
        .unwrap();

    let holders = queue_role_fallback::queued_by_other_users(&storage, "joe", &spec);
    assert_eq!(
        holders,
        vec![queue_role_fallback::ForeignQueueHolder {
            user: "claude-advisor-1".to_string(),
            for_role: Some("implementer".to_string()),
        }]
    );

    // The caller is wearing `advisor`, so the entry isn't routed to them.
    let err = crate::queue_cmd::resolve_queue_work_plan(
        &storage,
        "joe",
        Some("TASK-7747"),
        None,
        /* strict */ true,
        /* dry_run */ false,
        /* force_needs_attention */ false,
        None,
    )
    .expect_err("a spec routed to another role must not resolve a plan")
    .to_string();
    assert!(
        err.contains("queued by @claude-advisor-1"),
        "must name the holder, got: {err}"
    );
    assert!(
        err.contains("for role implementer"),
        "must name the routing role, got: {err}"
    );
    assert!(
        !err.contains("lease may have been lost"),
        "must NOT blame a lost lease when the entry demonstrably exists: {err}"
    );
}

/// The genuinely-unqueued case keeps its own honest wording — no queue file
/// holds the spec, so a lost lease is the remaining explanation.
#[test]
fn genuinely_unqueued_in_progress_spec_still_reports_a_possible_lost_lease() {
    let mut req = aida_core::Requirement::new("orphan".to_string(), String::new());
    req.req_type = aida_core::RequirementType::Task;
    req.spec_id = Some("TASK-7748".to_string());
    req.status = aida_core::RequirementStatus::InProgress;
    let msg = crate::queue_cmd::format_queue_work_not_queued_error(
        "TASK-7748",
        &req,
        Some("implementer"),
    );
    assert!(msg.contains("genuinely unqueued"), "msg: {msg}");
    assert!(msg.contains("lease may have been lost"), "msg: {msg}");
}

/// The role of interest: an explicit `--for` wins, `any` (unrouted-only)
/// disables the fallback, else the active session role is used.
#[test]
fn fallback_role_resolution() {
    assert_eq!(
        queue_role_fallback::fallback_role(Some("reviewer"), Some("implementer")),
        Some("reviewer".to_string())
    );
    assert_eq!(
        queue_role_fallback::fallback_role(Some("any"), Some("implementer")),
        None
    );
    assert_eq!(
        queue_role_fallback::fallback_role(None, Some("implementer")),
        Some("implementer".to_string())
    );
    assert_eq!(queue_role_fallback::fallback_role(None, Some("")), None);
    assert_eq!(queue_role_fallback::fallback_role(None, None), None);
    // The deprecated `dialog` token normalizes to `advisor` at this boundary
    // like every other role-name boundary.
    assert_eq!(
        queue_role_fallback::fallback_role(None, Some("dialog")),
        Some("advisor".to_string())
    );
}

/// BUG-900: a coordination seat routing doer work without `--user` must not
/// key the entry to the advisor's personal queue. Use a stable role queue so
/// the destination identity is visible and role readers can find it.
// trace:BUG-900 | ai:codex
#[test]
fn advisor_dispatch_write_targets_shared_role_queue_when_user_is_implicit() {
    assert_eq!(
        queue_role_fallback::coordination_role_queue_user(
            false,
            Some("implementer"),
            Some("advisor")
        )
        .as_deref(),
        Some("role:implementer")
    );
    assert_eq!(
        queue_role_fallback::coordination_role_queue_user(false, Some("reviewer"), Some("advisor")),
        None,
        "review routing stays a request to a non-dispatch lane"
    );
    assert_eq!(
        queue_role_fallback::coordination_role_queue_user(
            true,
            Some("implementer"),
            Some("advisor")
        ),
        None,
        "an explicit --user remains authoritative"
    );
    assert_eq!(
        queue_role_fallback::coordination_role_queue_user(
            false,
            Some("implementer"),
            Some("implementer")
        ),
        None,
        "doer seats keep their own queue identity"
    );
}

/// BUG-900 acceptance: an advisor-session `queue add --for implementer` writes
/// to `role:implementer`, and an implementer identity's normal role fallback
/// sees it without knowing the advisor's shell id.
// trace:BUG-900 | ai:codex
#[test]
fn role_queue_entry_is_visible_to_implementer_identity() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("aida-store");
    let spec = seed_spec(&root, "TASK-9000");
    let storage = Storage::new(&root);

    storage
        .queue_add(entry_for(
            "role:implementer",
            spec,
            Some("implementer"),
            1000,
        ))
        .unwrap();

    let own = storage.queue_list("joe", false).unwrap();
    assert!(own.is_empty(), "joe has no personal queue entry");

    let seen = queue_role_fallback::queue_list_with_role_fallback(
        &storage,
        "joe",
        Some("implementer"),
        false,
    )
    .unwrap();
    assert_eq!(seen.len(), 1);
    assert_eq!(seen[0].requirement_id, spec);
    assert_eq!(
        queue_role_fallback::routed_by_other_user(&seen[0], "joe"),
        Some("role:implementer")
    );
}

// trace:TASK-HOME-2186.AC1 | ai:codex
#[test]
fn task_home_2186_advisor_grant_addresses_work_to_implementer_queue() {
    use crate::test_env::{AmbientGuard, HERMETIC_TEST_USER};

    let project = tempfile::tempdir().unwrap();
    let root = project.path().join(".aida-store");
    let spec = seed_spec(&root, "TASK-218600");
    let storage = Storage::new(&root);
    let cli = crate::TEST_CLI
        .try_parse_from([
            "aida",
            "queue",
            "add",
            "TASK-218600",
            "--for",
            "implementer",
        ])
        .unwrap();
    let args = cli.command.registered::<crate::queue_cmd::QueueArgs>();

    {
        let _advisor = AmbientGuard::hermetic_with_seat_and(
            project.path(),
            "advisor",
            &[],
            &[("AIDA_SESSION_ROLE", None)],
        );
        crate::queue_cmd::handle_queue_command(&args.inner, &storage, &root).unwrap();
    }

    assert_eq!(storage.queue_users().unwrap(), ["role:implementer"]);
    assert!(storage
        .queue_list(HERMETIC_TEST_USER, false)
        .unwrap()
        .is_empty());

    let _implementer = AmbientGuard::hermetic_with_seat(project.path(), "implementer", &[]);
    let session_role = queue_role_fallback::session_role_env();
    let role = queue_role_fallback::fallback_role(None, session_role.as_deref());
    let view = queue_role_fallback::queue_list_with_role_fallback(
        &storage,
        &crate::current_user_id(None),
        role.as_deref(),
        false,
    )
    .unwrap();
    let (role_filter, only_unrouted) =
        crate::resolve_queue_role_filter(None, false, session_role.as_deref());
    let view: Vec<_> = view
        .into_iter()
        .filter(|entry| {
            crate::entry_matches_role_filter(
                entry.for_role.as_deref(),
                role_filter.as_deref(),
                only_unrouted,
            )
        })
        .collect();
    assert_eq!(view.len(), 1);
    assert_eq!(view[0].requirement_id, spec);
    assert_eq!(view[0].user_id, "role:implementer");
}

fn task_home_2186_queue(storage: &Storage, args: &[&str]) -> anyhow::Result<()> {
    let cli = crate::TEST_CLI
        .try_parse_from(["aida", "queue"].into_iter().chain(args.iter().copied()))?;
    let args = cli.command.registered::<crate::queue_cmd::QueueArgs>();
    crate::queue_cmd::handle_queue_command(&args.inner, storage, storage.path())
}

fn task_home_2186_seat(project: &std::path::Path, seat: &str) -> crate::test_env::AmbientGuard {
    crate::test_env::AmbientGuard::hermetic_with_seat_and(
        project,
        seat,
        &[],
        &[("AIDA_SESSION_ROLE", None)],
    )
}

// trace:TASK-HOME-2186.AC1 | ai:codex
#[test]
fn task_home_2186_role_row_not_shadowed() {
    let project = tempfile::tempdir().unwrap();
    let root = project.path().join(".aida-store");
    seed_spec(&root, "TASK-218600");
    let storage = Storage::new(&root);
    {
        let _advisor = task_home_2186_seat(project.path(), "advisor");
        task_home_2186_queue(&storage, &["add", "TASK-218600", "--for", "reviewer"]).unwrap();
        task_home_2186_queue(&storage, &["add", "TASK-218600", "--for", "implementer"]).unwrap();
    }
    let _implementer = task_home_2186_seat(project.path(), "implementer");
    let user = crate::current_user_id(None);
    assert_eq!(
        storage.queue_list(&user, false).unwrap()[0]
            .for_role
            .as_deref(),
        Some("reviewer")
    );
    let entries = queue_role_fallback::queue_list_with_role_fallback(
        &storage,
        &user,
        Some("implementer"),
        false,
    )
    .unwrap();
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0].user_id, "role:implementer");
    assert_eq!(
        crate::queue_cmd::resolve_auto_complete_head(&storage, &user, None).unwrap(),
        "TASK-218600"
    );
}

// trace:TASK-HOME-2186.AC1 | ai:codex
#[test]
fn task_home_2186_grant_without_env_lists_role_rows() {
    if let Some(output) = crate::test_env::run_path_isolated_test_output() {
        let stdout = String::from_utf8(output.stdout).unwrap();
        let line = stdout
            .lines()
            .find(|line| line.starts_with("[{"))
            .expect(&stdout);
        let rows: Vec<serde_json::Value> = serde_json::from_str(line).unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0]["spec_id"], "TASK-218600");
        assert_eq!(rows[0]["for_role"], "implementer");
        return;
    }
    let project = tempfile::tempdir().unwrap();
    let root = project.path().join(".aida-store");
    seed_spec(&root, "TASK-218600");
    let storage = Storage::new(&root);
    {
        let _advisor = task_home_2186_seat(project.path(), "advisor");
        task_home_2186_queue(&storage, &["add", "TASK-218600", "--for", "implementer"]).unwrap();
    }
    let _implementer = task_home_2186_seat(project.path(), "implementer");
    task_home_2186_queue(&storage, &["list", "--local", "--json"]).unwrap();
}

// trace:TASK-HOME-2186.AC1 | ai:codex
#[test]
fn task_home_2186_move_remove_role_row() {
    if let Some(output) = crate::test_env::run_path_isolated_test_output() {
        let stdout = String::from_utf8(output.stdout).unwrap();
        assert_eq!(stdout.matches("Removed").count(), 1, "{stdout}");
        return;
    }
    let project = tempfile::tempdir().unwrap();
    let root = project.path().join(".aida-store");
    seed_spec(&root, "TASK-218600");
    let storage = Storage::new(&root);
    let _advisor = task_home_2186_seat(project.path(), "advisor");
    task_home_2186_queue(&storage, &["add", "TASK-218600", "--for", "implementer"]).unwrap();
    let before = storage.queue_list("role:implementer", true).unwrap()[0].position;
    task_home_2186_queue(
        &storage,
        &["move", "TASK-218600", "--for", "implementer", "--bottom"],
    )
    .unwrap();
    let rows = storage.queue_list("role:implementer", true).unwrap();
    assert!(rows[0].position > before);
    let remove = ["remove", "TASK-218600", "--for", "implementer"];
    task_home_2186_queue(&storage, &remove).unwrap();
    assert!(storage
        .queue_list("role:implementer", true)
        .unwrap()
        .is_empty());
    assert!(task_home_2186_queue(&storage, &remove).is_err());
}

/// BUG-901: a drain launched from a coordination/advisor shell still works the
/// implementer lane. The queued row may live under the operator's shell
/// identity, not the orchestrator child's identity; role routing is the
/// authority for orchestrated pickup.
// trace:BUG-901 | ai:codex
#[test]
fn advisor_launched_auto_complete_picks_operator_queued_implementer_work() {
    let _env = crate::test_env::EnvVarGuard::set("AIDA_SESSION_ROLE", "advisor");
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("aida-store");
    let spec = seed_spec(&root, "TASK-9010");
    let storage = Storage::new(&root);

    storage
        .queue_add(entry_for("operator-shell", spec, Some("implementer"), 1000))
        .unwrap();

    let picked = crate::queue_cmd::resolve_auto_complete_head(
        &storage,
        "codex-implementer-1",
        /* role_override */ None,
    )
    .expect("advisor-launched drain should pick implementer-routed foreign work");
    assert_eq!(picked, "TASK-9010");
}

/// BUG-900: an empty current identity can now be honest that work exists
/// elsewhere and point the operator at `--all-users`.
// trace:BUG-900 | ai:codex
#[test]
fn counts_entries_under_other_queue_identities_for_empty_hint() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("aida-store");
    let first = seed_spec(&root, "TASK-9001");
    let second = seed_spec(&root, "TASK-9002");
    let mine = seed_spec(&root, "TASK-9003");
    let storage = Storage::new(&root);

    storage
        .queue_add(entry_for("alice", first, Some("implementer"), 1000))
        .unwrap();
    storage
        .queue_add(entry_for(
            "role:implementer",
            second,
            Some("implementer"),
            2000,
        ))
        .unwrap();
    storage
        .queue_add(entry_for("joe", mine, Some("implementer"), 3000))
        .unwrap();

    assert_eq!(
        queue_role_fallback::other_user_queue_entry_count(&storage, "joe", false),
        2
    );
}
