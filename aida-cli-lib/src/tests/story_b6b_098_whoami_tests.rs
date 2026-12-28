// `aida whoami`: the handle it prints is the address mail is delivered to,
// its mail line counts that inbox without marking it seen, and each line of
// the compact view is collected from local state and rendered.
// trace:STORY-B6B1278890774EF993D2EBC327862470-098 | ai:claude

use super::*;
use tempfile::tempdir;

fn clean_env() -> crate::test_env::EnvVarsGuard {
    crate::test_env::EnvVarsGuard::apply(&[
        ("AIDA_USER", Some("operator-under-test")),
        ("AIDA_HANDLE", None),
        ("AIDA_AGENT_NAME", None),
        ("AIDA_SESSION_ROLE", None),
        ("AIDA_AGENT_TYPE", None),
        ("AIDA_SESSION_ID", None),
        ("AIDA_SESSION_PURPOSE", None),
        ("AIDA_HOOK_PAYLOAD", None),
    ])
}

/// Session inputs with nothing claimed, no mandate and no purpose.
fn quiet_inputs() -> SessionInputs {
    SessionInputs {
        entry: None,
        lease_id: None,
        purpose: None,
        grant: None,
        delegates: None,
        mandate: crate::gate::mandate::MandateState::None,
        user: "operator-under-test".into(),
        aliases: aida_core::node_alias::NodeAliasMap::load,
    }
}

/// A live registry row for this process named `handle`, registered the way a
/// session launch registers it, with its handle reservation.
fn register(
    project: &Path,
    vendor: &str,
    handle: &str,
) -> crate::agent_registry::AgentRegistryEntry {
    let entry = crate::agent_registry::register_existing_agent(
        project,
        vendor,
        std::process::id(),
        "implementer".into(),
        None,
        project.to_path_buf(),
        Some(handle.into()),
        None,
    )
    .unwrap();
    crate::mailbox_resolver::reserve_test_reader(project, &entry);
    entry
}

/// The facts the production collector derives from `entry`'s row.
fn facts_for(
    project: &Path,
    entry: &crate::agent_registry::AgentRegistryEntry,
) -> MailIdentityFacts {
    use aida_core::mailbox_identity::{IdentityEnv, PeopleCatalogView};
    let env = IdentityEnv::observed();
    let row = crate::agent_registry::registry_path(project, &entry.id);
    let binding = crate::session_binding_from_row(Some(&row), &env);
    MailIdentityFacts::observed(binding, &PeopleCatalogView::default(), env)
}

/// `aida mailbox send --to <to>`, through the real command.
fn send(store: &Path, to: &str, urgent: bool) {
    let cmd = crate::cli::MailboxCommand::Send {
        to: Some(to.into()),
        broadcast: false,
        body: Some("status update".into()),
        subject: None,
        body_file: None,
        stdin: false,
        thread: None,
        in_reply_to: None,
        from: Some("someone-else".into()),
        urgent,
        intent: "fyi".into(),
        relayed_from: None,
        allow_second_person: false,
        queue_for_role: false,
    };
    crate::mailbox_cmd::handle_mailbox_command(&cmd, store).unwrap();
}

/// A project directory with an (empty) store.
fn project() -> (tempfile::TempDir, std::path::PathBuf) {
    let dir = tempdir().unwrap();
    let store = dir.path().join(".aida-store");
    std::fs::create_dir_all(&store).unwrap();
    (dir, store)
}

// AC1: for a registered Claude, Codex and agy session, the handle whoami
// prints is (a) the address `aida mailbox send` resolves and delivers to,
// (b) one of the inboxes `aida mailbox notice` reads (the own-audience
// resolver, read_own_mail_binding and notice_text), and (c) the sender
// identity a send from this session stamps.
#[test]
fn whoami_handle_is_the_send_and_notice_address_for_every_vendor() {
    for (vendor, handle) in [
        ("claude", "claude-product-01"),
        ("codex", "codex-implementer-02"),
        ("antigravity", "agy-reviewer-03"),
    ] {
        let (dir, store) = project();
        let project = dir.path();
        let _env = clean_env();
        let entry = register(project, vendor, handle);
        let facts = facts_for(project, &entry);

        let view = collect_with(project, project, &facts, quiet_inputs(), Utc::now());
        assert_eq!(
            view.handle, handle,
            "{vendor}: whoami prints the bound handle"
        );

        // (a) send resolves the printed handle to itself and delivers there.
        let resolved = crate::mailbox_resolver::RecipientDirectory::load_for_send(project, &store)
            .unwrap()
            .resolve_send(&view.handle, false)
            .unwrap();
        assert_eq!(resolved.address, view.handle, "{vendor}: send's address");
        send(&store, &view.handle, true);

        // (b) the notice's audience holds the handle and counts that mail.
        let audience = aida_core::mailbox_logical::ResolvedAudience::from_facts(&facts);
        assert!(
            audience.keys().any(|k| k == view.handle),
            "{vendor}: notice reads {:?}",
            audience.keys().collect::<Vec<_>>()
        );
        let notice_view = crate::mailbox_view::read_own_mail_binding(
            project,
            &store,
            &audience,
            &crate::mailbox_view::tests::passive_limits_with_wide_deadline(),
            crate::mailbox_view::BindWait::Notice,
        );
        assert_eq!(
            notice_view.unread().len(),
            1,
            "{vendor}: notice sees the mail"
        );
        let identities: Vec<String> = audience.keys().map(str::to_string).collect();
        assert!(
            !crate::mailbox_cmd::notice_text(&notice_view, &identities, 10).is_empty(),
            "{vendor}: the notice announces it"
        );
        let view = collect_with(project, project, &facts, quiet_inputs(), Utc::now());
        assert_eq!(
            (view.mail.unread, view.mail.urgent),
            (1, 1),
            "{vendor}: whoami counts the same delivery"
        );

        // (c) a send from this session is signed with the same handle.
        let (sender, _) = crate::queue_misc::resolve_mail_sender_identity_with(
            None,
            crate::agent_handle::valid_handle(&entry),
        );
        assert_eq!(sender, view.handle, "{vendor}: send's sender identity");
    }
}

// AC1: an unregistered shell reads as its user, exactly as the mail channel's
// headline does.
#[test]
fn unbound_reader_handle_is_the_user() {
    let _env = clean_env();
    let facts = crate::mailbox_view::observed_unbound_facts();
    assert_eq!(resolved_handle(&facts), "operator-under-test");
}

// AC2: collecting the view never marks mail seen.
#[test]
fn collecting_twice_still_sees_the_mail_unread() {
    let (dir, store) = project();
    let _env = clean_env();
    let entry = register(dir.path(), "claude", "claude-product-01");
    let facts = facts_for(dir.path(), &entry);
    send(&store, "claude-product-01", false);
    let first = collect_with(dir.path(), dir.path(), &facts, quiet_inputs(), Utc::now());
    let second = collect_with(dir.path(), dir.path(), &facts, quiet_inputs(), Utc::now());
    assert_eq!(first.mail.unread, 1);
    assert_eq!(second.mail.unread, 1, "whoami must not acknowledge mail");
}

/// A lease file for `scope` on `worktree`, started `age_secs` before `now`.
fn write_lease(
    main_root: &Path,
    id: &str,
    scope: &str,
    worktree: &Path,
    now: DateTime<Utc>,
    age_secs: i64,
) {
    let dir = crate::leases_dir(main_root);
    std::fs::create_dir_all(&dir).unwrap();
    let mut lease = toml::Table::new();
    for (key, value) in [
        ("id", id.to_string()),
        ("scope", scope.to_string()),
        ("slug", "s".into()),
        ("owner", "joe".into()),
        (
            "worktree_path",
            worktree.canonicalize().unwrap().display().to_string(),
        ),
        ("branch", "b".into()),
        (
            "started_at",
            (now - chrono::Duration::seconds(age_secs)).to_rfc3339(),
        ),
        ("hostname", "h".into()),
    ] {
        lease.insert(key.into(), toml::Value::String(value));
    }
    std::fs::write(dir.join(format!("{id}.toml")), lease.to_string()).unwrap();
}

// AC3: the lease named by AIDA_SESSION_ID wins and is aged from its start.
#[test]
fn working_is_the_lease_named_by_the_session_id_with_its_age() {
    let (dir, _store) = project();
    let _env = clean_env();
    let elsewhere = tempdir().unwrap();
    let seat = tempdir().unwrap();
    let now = Utc::now();
    write_lease(
        dir.path(),
        "aaaaaaaaaaaa",
        "STORY-1-001",
        seat.path(),
        now,
        150,
    );
    let facts = crate::mailbox_view::observed_unbound_facts();
    let inputs = SessionInputs {
        lease_id: Some("aaaaaaaaaaaa".into()),
        ..quiet_inputs()
    };
    let view = collect_with(dir.path(), elsewhere.path(), &facts, inputs, now);
    assert_eq!(
        view.working,
        Working::Spec {
            spec: "STORY-1-001".into(),
            lease: Some("aaaaaaaaaaaa".into()),
            age_secs: Some(150),
        }
    );
    assert_eq!(view.lease_id.as_deref(), Some("aaaaaaaaaaaa"));
    assert!(view
        .render_toon()
        .contains("working: STORY-1-001 (lease 2m)"));
}

// AC3: with no session id, the lease whose worktree holds the cwd is used.
#[test]
fn working_falls_back_to_the_lease_covering_the_worktree() {
    let (dir, _store) = project();
    let _env = clean_env();
    let seat = tempdir().unwrap();
    let now = Utc::now();
    write_lease(
        dir.path(),
        "bbbbbbbbbbbb",
        "BUG-1-002",
        seat.path(),
        now,
        3700,
    );
    let facts = crate::mailbox_view::observed_unbound_facts();
    let view = collect_with(dir.path(), seat.path(), &facts, quiet_inputs(), now);
    assert_eq!(
        view.working,
        Working::Spec {
            spec: "BUG-1-002".into(),
            lease: Some("bbbbbbbbbbbb".into()),
            age_secs: Some(3700),
        }
    );
}

// AC3: with no lease, the registry row's claim is shown with its row's age,
// labelled a claim rather than a lease.
#[test]
fn working_falls_back_to_the_registry_claim_with_its_age() {
    let (dir, _store) = project();
    let _env = clean_env();
    let now = Utc::now();
    let mut entry = register(dir.path(), "claude", "claude-implementer-04");
    entry.current_spec = Some("TASK-1-003".into());
    entry.started_at = now - chrono::Duration::seconds(600);
    let facts = crate::mailbox_view::observed_unbound_facts();
    let inputs = SessionInputs {
        entry: Some(entry),
        ..quiet_inputs()
    };
    let view = collect_with(dir.path(), dir.path(), &facts, inputs, now);
    assert_eq!(
        view.working,
        Working::Spec {
            spec: "TASK-1-003".into(),
            lease: None,
            age_secs: Some(600),
        }
    );
    assert!(view
        .render_toon()
        .contains("working: TASK-1-003 (claim 10m)"));
}

/// A store holding queue files and a cache that knows `specs`
/// (uuid, display id, title, status).
fn queue_fixture(
    main_root: &Path,
    queues: &[(&str, Vec<(uuid::Uuid, i64, Option<&str>)>)],
    specs: &[(uuid::Uuid, &str, &str, &str)],
) {
    let store = main_root.join(".aida-store");
    std::fs::create_dir_all(store.join("objects")).unwrap();
    std::fs::write(store.join("metadata.yaml"), "{}\n").unwrap();
    let qdir = store.join("registry/queues");
    std::fs::create_dir_all(&qdir).unwrap();
    for (user, rows) in queues {
        let entries: Vec<aida_core::QueueEntry> = rows
            .iter()
            .map(|(id, position, role)| aida_core::QueueEntry {
                user_id: user.to_string(),
                requirement_id: *id,
                position: *position,
                added_by: user.to_string(),
                note: None,
                added_at: Utc::now(),
                for_role: role.map(str::to_string),
                for_scope: None,
                for_session: None,
                added_by_machine: None,
                advisor_scope_stamp: None,
            })
            .collect();
        let file = user.replace(':', "%3A");
        std::fs::write(
            qdir.join(format!("{file}.yaml")),
            serde_yaml::to_string(&entries).unwrap(),
        )
        .unwrap();
    }
    std::fs::create_dir_all(main_root.join(".aida")).unwrap();
    let cache_path = aida_core::db::project_cache_path(&main_root);
    std::fs::create_dir_all(cache_path.parent().unwrap()).unwrap();
    let conn = rusqlite::Connection::open(&cache_path).unwrap();
    conn.execute_batch(
        "CREATE TABLE requirements_cache (id TEXT PRIMARY KEY, agreed_id TEXT, \
         spec_id TEXT, title TEXT NOT NULL, status TEXT NOT NULL);",
    )
    .unwrap();
    for (id, display, title, status) in specs {
        conn.execute(
            "INSERT INTO requirements_cache VALUES (?1, NULL, ?2, ?3, ?4)",
            [
                id.to_string(),
                display.to_string(),
                title.to_string(),
                status.to_string(),
            ],
        )
        .unwrap();
    }
}

// AC3: an idle seat's next item comes from its own queue first, skips a
// finished spec there, then falls through to the role pool; another role's
// pool is not this seat's.
#[test]
fn idle_next_item_skips_finished_work_and_reaches_the_role_pool() {
    let dir = tempdir().unwrap();
    let _env = clean_env();
    let done = uuid::Uuid::new_v4();
    let superseded = uuid::Uuid::new_v4();
    let open = uuid::Uuid::new_v4();
    let advisory = uuid::Uuid::new_v4();
    queue_fixture(
        dir.path(),
        &[
            (
                "operator-under-test",
                vec![(done, 1, Some("implementer")), (superseded, 2, None)],
            ),
            ("role:implementer", vec![(open, 5, Some("implementer"))]),
            ("role:advisor", vec![(advisory, 1, Some("advisor"))]),
        ],
        &[
            (done, "TASK-1-010", "Already shipped", "Completed"),
            (superseded, "TASK-1-011", "Replaced", "Superseded"),
            (open, "TASK-1-012", "Open work", "Approved"),
            (advisory, "STORY-1-013", "Advise", "Approved"),
        ],
    );
    let aliases = aida_core::node_alias::NodeAliasMap::default();
    assert_eq!(
        queue_head(dir.path(), "operator-under-test", "implementer", &aliases).as_deref(),
        Some("TASK-1-012 Open work")
    );
    assert_eq!(
        queue_head(dir.path(), "operator-under-test", "advisor", &aliases).as_deref(),
        Some("STORY-1-013 Advise")
    );
    assert_eq!(
        queue_head(dir.path(), "operator-under-test", "reviewer", &aliases),
        None
    );

    // Collected end to end: an idle implementer shows the role-pool head.
    let facts = crate::mailbox_view::observed_unbound_facts();
    let view = collect_with(dir.path(), dir.path(), &facts, quiet_inputs(), Utc::now());
    assert_eq!(
        view.working,
        Working::Idle {
            next: Some("TASK-1-012 Open work".into())
        }
    );
    assert!(view.render_human().contains("\ngrant:    none\n"));
    assert!(view.render_toon().contains("\ngrant: none\n"));
    assert!(serde_json::to_value(view).unwrap().get("grant").is_none());
}

fn active_mandate() -> crate::gate::mandate::Mandate {
    crate::gate::mandate::Mandate {
        id: "mandate-1".into(),
        principal: "joe".into(),
        seat: crate::gate::mandate::MANDATE_SEAT.into(),
        scope: crate::gate::mandate::SCOPE_SHIP_HELD.into(),
        include_supervised: false,
        include_gate_paths: false,
        reason: None,
        issued_at: Utc::now() - chrono::Duration::hours(1),
        expires_at: Utc::now() + chrono::Duration::hours(2),
        revoked_at: None,
        revoked_by: None,
        scopes: Default::default(),
        kind: None,
        renewals: Vec::new(),
        relay_parent: None,
        revived: None,
    }
}

// AC4: the goal line joins the active mandate (time left, principal, gates)
// and the seat purpose; a mandate that is not active contributes nothing.
#[test]
fn goal_line_gathers_the_mandate_and_the_purpose() {
    use crate::gate::mandate::MandateState;
    let now = Utc::now();
    let goal = goal_line(
        &MandateState::Active(active_mandate()),
        Some("product intake".into()),
        now,
        || "none".into(),
    )
    .unwrap();
    let mandate = goal.mandate.as_deref().unwrap();
    assert!(mandate.starts_with("MANDATE ship-held"), "{mandate}");
    assert!(mandate.contains(" left · by joe"), "{mandate}");
    assert!(mandate.ends_with("gates: none"), "{mandate}");
    assert_eq!(goal.purpose.as_deref(), Some("product intake"));

    let expired = goal_line(
        &MandateState::Expired(active_mandate()),
        Some("triage".into()),
        now,
        || unreachable!("no gates are described without an active mandate"),
    )
    .unwrap();
    assert_eq!(expired.mandate, None);
    assert_eq!(expired.purpose.as_deref(), Some("triage"));

    assert_eq!(
        goal_line(&MandateState::None, None, now, || "none".into()),
        None
    );
}

fn grant_fixture() -> GrantStatusGrant {
    GrantStatusGrant {
        id_prefix: "aabbccdd".into(),
        seat: Some("product".into()),
        expires_at: Some("2026-12-21T18:22:00Z".parse().unwrap()),
        valid: true,
        binding: vec!["proc:4242@12345".into()],
        bound_to: "process 4242".into(),
        binding_ok: Some(true),
        via: Some("proc"),
        rejection: None,
    }
}

fn sample() -> WhoamiView {
    WhoamiView {
        handle: "claude-product-01".into(),
        role: "product".into(),
        agent_type: "claude".into(),
        session_id: Some("1b444f41".into()),
        lease_id: None,
        node: Some(NodeIdentity {
            id: "b6b1278890774ef993d2ebc327862470".into(),
            label: Some("HOME".into()),
            authoritative: false,
        }),
        mail: MailLine {
            unread: 0,
            shared_unread: 1,
            urgent: 0,
            shared_scope: Some("product".into()),
            partial: false,
            read_command: MAIL_READ_COMMAND,
        },
        working: Working::Spec {
            spec: "STORY-HOME-095".into(),
            lease: Some("01a18d217056".into()),
            age_secs: Some(150),
        },
        grant: Some(GrantLine::observed(
            grant_fixture(),
            "2026-12-21T00:00:00Z".parse().unwrap(),
            || None,
        )),
        grant_unavailable: false,
        goal: Some(GoalLine {
            advisor_goal: None,
            mandate: Some("MANDATE ship-held · 5h50m left · by joe · gates: none".into()),
            purpose: Some("product intake".into()),
        }),
        worktree: WorktreeLine {
            path: "/home/joe/ai/aida".into(),
            branch: Some("main".into()),
        },
        launch: None,
    }
}

// The compact block carries every line, in order, with the node's label and
// canonical id and its role as prose.
#[test]
fn valid_grant_and_mandate_render_on_separate_lines_in_order() {
    // Color is off when stdout is not a terminal, as under the test harness.
    let out = sample().render_human();
    let lines: Vec<&str> = out.lines().collect();
    assert_eq!(
        lines[0],
        "claude-product-01 · product · claude · session 1b444f41"
    );
    assert_eq!(
        lines[1],
        "node:     HOME (b6b1278890774ef993d2ebc327862470) · work node, node-local allocation"
    );
    assert!(lines[2].starts_with("mail:     0 unread · 1 shared · 0 urgent"));
    assert!(lines[2].ends_with("→ aida mailbox inbox"));
    assert_eq!(lines[3], "working:  STORY-HOME-095 (lease 2m)");
    assert_eq!(lines[4], "grant:    product · valid · 18h22m left");
    let mandate = "ship-held · 5h50m left · by joe · gates: none";
    assert_eq!(lines[5], format!("mandate:  {mandate}"));
    assert_eq!(lines[6], "goal:     purpose: product intake");
    assert_eq!(lines[7], "worktree: /home/joe/ai/aida (main)");
    assert_eq!(lines.len(), 8);
    let toon = sample().render_toon();
    assert!(toon.contains(&format!(
        "working: STORY-HOME-095 (lease 2m)\ngrant: product · valid · 18h22m left\nmandate: {mandate}\ngoal: purpose: product intake\n"
    )));
}

#[test]
fn grant_refusals_render_without_stale_or_unredacted_advice() {
    let binding = format!("Session grant aabbccdd… (reviewer) was rejected: it is bound to process 4242, and this process does not run under it. {}", auth::rebind_recovery("reviewer"));
    let child = r#"This session could not present its grant binding. From your operator terminal, run `eval "$(aida role enter advisor --delegate-seat reviewer)"`, then retry the original launch in that shell (use `aida agent new` for a managed session)"#;
    let expired = "Session grant aabbccdd… (reviewer) was rejected: it expired. Re-enter it at a terminal: `aida role enter reviewer`";
    for (seat, text, rejection) in [
        ("reviewer", binding.as_str(), child),
        ("unknown", expired, SEAT_RECOVERY),
        ("unknown", "", SEAT_RECOVERY),
    ] {
        let mut grant = grant_fixture();
        grant.valid = text.is_empty();
        grant.seat = (seat != "unknown").then(|| seat.into());
        let expected = format!("grant: {seat} · REFUSED: {rejection}\n");
        grant.rejection = (!text.is_empty()).then(|| text.into());
        let mut view = sample();
        let parent = || Some("advisor".into());
        view.grant = Some(GrantLine::observed(grant, Utc::now(), parent));
        let out = view.render_toon();
        assert!(out.contains(&expected), "{expected}\n{out}");
        let human = view.render_human();
        assert!(human.contains(&expected.replacen("grant: ", "grant:    ", 1)));
        assert!(!serde_json::to_string(&view).unwrap().contains("aabbccdd"));
    }
}

// An AIDA lease id is labelled `lease`, never `session`: `session` is kept
// for the harness's own id.
#[test]
fn lease_id_is_labelled_lease_not_session() {
    let mut v = sample();
    v.session_id = None;
    v.lease_id = Some("01a18d217056".into());
    assert_eq!(
        v.render_human().lines().next().unwrap(),
        "claude-product-01 · product · claude · lease 01a18d217056"
    );
    let toon = v.render_toon();
    assert!(toon.contains("session: -\n"), "{toon}");
    assert!(toon.contains("lease: 01a18d217056\n"), "{toon}");
}

// A harness session id hides the lease id from the header. A slow alias load
// leaves the grant wait less time, never a fresh budget (STORY-4456).
#[test]
fn harness_session_id_is_preferred_over_the_lease_id() {
    let (dir, _store) = project();
    let _env = clean_env();
    let mut entry = register(dir.path(), "codex", "codex-implementer-05");
    entry.native_session_id = Some("019a2b3c-4d5e".into());
    let facts = crate::mailbox_view::observed_unbound_facts();
    let inputs = || SessionInputs {
        entry: Some(entry.clone()),
        lease_id: Some("cccccccccccc".into()),
        grant: Some(|_| {
            std::thread::sleep(std::time::Duration::from_secs(1));
            None
        }),
        aliases: |store| {
            std::thread::sleep(std::time::Duration::from_millis(150));
            aida_core::node_alias::NodeAliasMap::load(store)
        },
        ..quiet_inputs()
    };
    // The 150 ms are part of the 180 ms budget. A fresh budget after them takes
    // 330 ms or more every time; a busy machine only makes some tries slow.
    let in_budget = (0..10).any(|_| {
        let start = Instant::now();
        let view = collect_with(dir.path(), dir.path(), &facts, inputs(), Utc::now());
        let elapsed = start.elapsed();
        assert_eq!(view.session_id.as_deref(), Some("019a2b3c"));
        assert_eq!(view.lease_id, None);
        assert!(view.grant_unavailable);
        assert_eq!(view.grant_text(), "unavailable (not read in time)");
        assert!(serde_json::to_value(view).unwrap()["grant_unavailable"] == true);
        elapsed.as_millis() < 300
    });
    assert!(
        in_budget,
        "the grant wait took a fresh budget in all 10 tries"
    );
}

// AC2: a partial mail view says so instead of reading as caught up.
#[test]
fn partial_mail_view_is_marked() {
    let mut v = sample();
    v.mail.partial = true;
    assert!(v.render_toon().contains("partial view"));
}

// AC3: idle shows the next queued item, or just `idle`.
#[test]
fn idle_shows_the_next_queued_item() {
    let mut v = sample();
    v.working = Working::Idle {
        next: Some("TASK-HOME-012 Fix the thing".into()),
    };
    assert!(v
        .render_toon()
        .contains("working: idle · next: TASK-HOME-012 Fix the thing"));
    v.working = Working::Idle { next: None };
    assert!(v.render_toon().contains("working: idle\n"));
}

#[test]
fn mandate_and_goal_are_independently_optional() {
    let mut v = sample();
    v.goal.as_mut().unwrap().purpose = None;
    assert!(v.render_toon().contains("mandate:"));
    assert!(!v.render_toon().contains("goal:"));
    v.goal = Some(GoalLine {
        advisor_goal: None,
        mandate: None,
        purpose: Some("triage".into()),
    });
    assert!(v.render_toon().contains("goal: purpose: triage"));
    assert!(!v.render_toon().contains("mandate:"));
}

// AC6: a terminal gets the human block; a pipe (no terminal, no pin) gets
// flat toon lines, one `key: value` per line.
#[test]
fn output_mode_follows_the_terminal() {
    let v = sample();
    let at_tty = crate::resolve_agent_mode(None, None, true);
    let piped = crate::resolve_agent_mode(None, None, false);
    assert_eq!(v.render(at_tty), v.render_human());
    let toon = v.render(piped);
    assert_eq!(toon, v.render_toon());
    let keys: Vec<&str> = toon
        .lines()
        .map(|l| l.split_once(": ").expect("key: value").0)
        .collect();
    assert_eq!(
        keys,
        [
            "handle",
            "role",
            "agent_type",
            "session",
            "node",
            "mail",
            "working",
            "grant",
            "mandate",
            "goal",
            "worktree"
        ]
    );
}

// AC6: the JSON projection carries each line as structured data.
#[test]
fn json_projection_is_structured() {
    let value = serde_json::to_value(sample()).unwrap();
    assert_eq!(value["handle"], "claude-product-01");
    assert_eq!(value["mail"]["shared_unread"], 1);
    assert_eq!(value["mail"]["read_command"], "aida mailbox inbox");
    assert_eq!(value["working"]["state"], "spec");
    assert_eq!(value["working"]["age_secs"], 150);
    assert_eq!(value["node"]["label"], "HOME");
    assert_eq!(value["worktree"]["branch"], "main");
    let mandate = sample().goal.unwrap().mandate.unwrap();
    assert_eq!(value["goal"]["mandate"], mandate);
    let grant = serde_json::json!({
        "seat": "product", "valid": true, "expires_at": "2026-12-21T18:22:00Z", "rejection": null
    });
    assert_eq!(value["grant"], grant);
    assert!(!value.to_string().contains("4242"));
}

// AC7: the caller-identity fields scripts read stay available.
#[test]
fn verbose_identity_keeps_the_legacy_fields() {
    let _env = clean_env();
    let fields: Vec<&str> = crate::session_misc_cmd::caller_identity_rows()
        .into_iter()
        .map(|(f, _, _)| f)
        .collect();
    assert_eq!(
        fields,
        [
            "role",
            "agent-type",
            "agent-name",
            "user-id",
            "headless",
            "ai-tool",
            "scope",
            "project",
            "purpose",
            "session-id"
        ]
    );
}

// Operator addition: `aida node show` names the role in prose and prints the
// label on its own line, so a label called WORK cannot read as the role.
#[test]
fn node_show_heading_separates_label_from_role() {
    let heading = crate::node_cmd::work_node_heading("b6b1", Some("WORK"));
    assert!(!heading.contains("WORK node"), "{heading}");
    assert!(heading.contains("Label: WORK"), "{heading}");
    assert!(heading.contains("Role:  work node"), "{heading}");
    let unlabelled = crate::node_cmd::work_node_heading("b6b1", None);
    assert!(!unlabelled.contains("Label"), "{unlabelled}");
}

#[test]
fn ages_are_compact() {
    assert_eq!(format_age(42), "42s");
    assert_eq!(format_age(150), "2m");
    assert_eq!(format_age(3 * 3600 + 5 * 60), "3h05m");
    assert_eq!(format_age(2 * 86400 + 4 * 3600), "2d4h");
}

// AC5: the branch comes from HEAD for a clone, a linked worktree's gitdir
// pointer, and a detached HEAD; a non-ASCII HEAD is cut by characters.
#[test]
fn branch_is_read_from_head() {
    let clone = tempdir().unwrap();
    std::fs::create_dir_all(clone.path().join(".git")).unwrap();
    std::fs::write(clone.path().join(".git/HEAD"), "ref: refs/heads/main\n").unwrap();
    assert_eq!(head_branch(clone.path()).as_deref(), Some("main"));

    let linked = tempdir().unwrap();
    let gitdir = clone.path().join(".git/worktrees/feature");
    std::fs::create_dir_all(&gitdir).unwrap();
    std::fs::write(gitdir.join("HEAD"), "ref: refs/heads/story-098\n").unwrap();
    std::fs::write(
        linked.path().join(".git"),
        format!("gitdir: {}\n", gitdir.display()),
    )
    .unwrap();
    assert_eq!(head_branch(linked.path()).as_deref(), Some("story-098"));

    std::fs::write(gitdir.join("HEAD"), "0123456789abcdef\n").unwrap();
    assert_eq!(
        head_branch(linked.path()).as_deref(),
        Some("detached 01234567")
    );
    std::fs::write(gitdir.join("HEAD"), "ééééééééé\n").unwrap();
    assert_eq!(
        head_branch(linked.path()).as_deref(),
        Some("detached éééééééé")
    );
    assert_eq!(head_branch(tempdir().unwrap().path()), None);
}

// STORY-4484 slice 1: the grant line names the seats the grant delegates, and
// the JSON gains that list without changing another field.
// trace:STORY-4484 | ai:claude
#[test]
fn story_4484_grant_line_lists_delegated_seats() {
    let base = serde_json::to_value(sample()).unwrap();
    assert!(base["grant"].get("delegates").is_none());
    for (seats, text) in [
        (
            vec!["advisor", "reviewer"],
            "product · valid · 18h22m left · delegates: advisor, reviewer",
        ),
        (vec![], "product · valid · 18h22m left · delegates: none"),
    ] {
        let mut view = sample();
        let seats: Vec<String> = seats.into_iter().map(Into::into).collect();
        view.grant = view.grant.map(|g| g.with_delegates(Some(seats.clone())));
        assert!(view.render_human().contains(&format!("grant:    {text}\n")));
        assert!(view.render_toon().contains(&format!("grant: {text}\n")));
        let mut json = serde_json::to_value(&view).unwrap();
        assert_eq!(json["grant"]["delegates"], serde_json::json!(seats));
        json["grant"].as_object_mut().unwrap().remove("delegates");
        assert_eq!(json, base);
    }
}

// STORY-4484: the delegates read runs after the grant line is sent, so a slow
// one leaves the line as main prints it; in time, the line gains the list.
// trace:STORY-4484 | ai:claude
#[test]
fn story_4484_slow_delegates_read_never_costs_the_grant_line() {
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering::SeqCst};
    // Nothing is reset between tries: each try has a number, and its worker
    // takes it as a ticket in the grant reader, before the delegates reader.
    static TRY: AtomicUsize = AtomicUsize::new(0);
    static RELEASED: AtomicUsize = AtomicUsize::new(0);
    static GUARD_FIRED: AtomicBool = AtomicBool::new(false);
    thread_local!(static TICKET: std::cell::Cell<usize> = const { std::cell::Cell::new(0) });
    let (dir, _store) = project();
    let _env = clean_env();
    let facts = crate::mailbox_view::observed_unbound_facts();
    let run = |delegates: fn() -> Option<Vec<String>>| {
        let grant: Option<fn(DateTime<Utc>) -> Option<GrantLine>> = Some(|now| {
            TICKET.set(TRY.load(SeqCst));
            Some(GrantLine::observed(grant_fixture(), now, || None))
        });
        let inputs = SessionInputs {
            grant,
            delegates: Some(delegates),
            ..quiet_inputs()
        };
        let at = "2026-12-21T00:00:00Z".parse().unwrap();
        let view = collect_with(dir.path(), dir.path(), &facts, inputs, at);
        let json = serde_json::to_value(&view).unwrap()["grant"]["delegates"].clone();
        (view.grant_text(), json)
    };
    // Waits until the test releases this try, or 30 s (then a regression fails).
    let blocked = || {
        let guard = std::time::Instant::now() + std::time::Duration::from_secs(30);
        while RELEASED.load(SeqCst) < TICKET.get() {
            if std::time::Instant::now() > guard {
                GUARD_FIRED.store(true, SeqCst);
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        Some(vec!["reviewer".into()])
    };
    let line = "product · valid · 18h22m left";
    // A busy machine can miss the budget now and then; one try in ten is enough.
    assert!((0..10).any(|_| {
        let this = TRY.fetch_add(1, SeqCst) + 1;
        let slow = run(blocked);
        assert!(!GUARD_FIRED.load(SeqCst), "waited for the read");
        RELEASED.fetch_max(this, SeqCst);
        // Not released, so the reader cannot have answered.
        assert_eq!(slow.1, serde_json::Value::Null);
        slow.0 == line
    }));
    let quick = (
        format!("{line} · delegates: reviewer"),
        serde_json::json!(["reviewer"]),
    );
    assert!((0..10).any(|_| run(|| Some(vec!["reviewer".into()])) == quick));
}

// STORY-4484: `observed()` reads the delegated seats from this session's own grant.
// trace:STORY-4484 | ai:claude
#[test]
fn story_4484_observed_delegates_come_from_this_sessions_grant() {
    let (dir, _store) = project();
    let home = tempdir().unwrap();
    let mut env = clean_env();
    let child = "00000000-0000-4000-8000-0000000000c1";
    let parent = "00000000-0000-4000-8000-0000000000a1";
    env.set_key("AIDA_HOME", home.path());
    env.set_key("AIDA_SESSION_GRANT", child);
    let grants = crate::gate::seat_authority::grant_dir().unwrap();
    std::fs::create_dir_all(&grants).unwrap();
    for (id, up, seats) in [(child, Some(parent), "reviewer"), (parent, None, "advisor")] {
        let record = crate::gate::seat_authority::SeatGrant {
            id: id.into(),
            principal: "p".into(),
            subject: "p".into(),
            session_id: String::new(),
            seat: "product".into(),
            tty_issued_at: Utc::now(),
            delegable_seats: vec![seats.into()],
            parent_grant_id: up.map(Into::into),
            issued_at: Utc::now(),
            expires_at: Utc::now(),
            revoked_at: None,
            binding: Vec::new(),
            origin: None,
            launch_capability: None,
            launch_expiry_cap: None,
            launch_cap_recorded: false,
        };
        let path = grants.join(format!("{id}.json"));
        std::fs::write(path, serde_json::to_vec(&record).unwrap()).unwrap();
    }
    let facts = crate::mailbox_view::observed_unbound_facts();
    let quick = (
        "product · valid · 18h22m left · delegates: reviewer".to_string(),
        serde_json::json!(["reviewer"]),
    );
    assert!((0..10).any(|_| {
        let inputs = SessionInputs {
            grant: Some(|now| Some(GrantLine::observed(grant_fixture(), now, || None))),
            delegates: SessionInputs::observed().delegates,
            ..quiet_inputs()
        };
        let at = "2026-12-21T00:00:00Z".parse().unwrap();
        let view = collect_with(dir.path(), dir.path(), &facts, inputs, at);
        let json = serde_json::to_value(&view).unwrap()["grant"]["delegates"].clone();
        (view.grant_text(), json) == quick
    }));
}

// STORY-4484: a read delivered in time is shown, also once the view's budget is spent.
// trace:STORY-4484 | ai:claude
#[test]
fn story_4484_a_delivered_read_is_taken_without_time_left() {
    use std::sync::mpsc::RecvTimeoutError::Timeout;
    let (tx, rx) = std::sync::mpsc::channel();
    tx.send(1).unwrap();
    assert_eq!(take_in_time(&rx, None), Ok(1));
    let start = std::time::Instant::now();
    assert_eq!(take_in_time(&rx, None), Err(Timeout));
    assert!(start.elapsed() < std::time::Duration::from_millis(100));
    tx.send(2).unwrap();
    assert_eq!(
        take_in_time(&rx, Some(std::time::Duration::from_secs(5))),
        Ok(2)
    );
}

// trace:STORY-4484 | ai:claude — the launch's own order; an unreadable file: unknown
#[test]
fn story_4484_launch_line_states_the_settings_in_the_launch_order() {
    let (dir, _store) = project();
    let home = tempdir().unwrap();
    let mut env = clean_env();
    env.set_key("AIDA_HOME", home.path());
    let facts = crate::mailbox_view::observed_unbound_facts();
    let view = |user: &str, project: &str| {
        for (root, body) in [(home.path(), user), (dir.path(), project)] {
            std::fs::create_dir_all(root.join(".aida")).unwrap();
            std::fs::write(root.join(".aida/agents.toml"), body).unwrap();
        }
        let at = "2026-12-21T00:00:00Z".parse().unwrap();
        collect_with(dir.path(), dir.path(), &facts, quiet_inputs(), at)
    };
    let toml = |setting: &str| setting.replacen("] ", "]\n", 1) + "\n";
    let c = "[agents] contained = true";
    let b = "[agents] bypass = true";
    let r = "[agents.roles.implementer] contained = false";
    let (tc, tb, tr) = (toml(c), toml(b), toml(r));
    let both = format!("{tc}bypass = true\n");
    let (both_r, c_r) = (format!("{both}{tr}"), format!("{tc}{tr}"));
    let keep = tr.replace("false", "true");
    let out = format!("uncontained · {r} (not for --spec or --bg)");
    let in_c = format!("contained · {c}");
    let by = format!("permissions bypassed · {b}");
    let k = "conflict · [agents] bypass and contained are both true";
    let rows: [(&str, &str, &str, Option<&str>, &str); 7] = [
        ("", "", "native", None, "the agent's own settings"),
        (&tc, "", "contained", Some(c), &in_c),
        (&tb, "", "bypass", Some(b), &by),
        (&tr, "", "uncontained", Some(r), &out),
        (&both, "", "conflict", Some("[agents]"), k),
        (&both_r, "", "uncontained", Some(r), &out),
        (&c_r, &keep, "contained", Some(c), &in_c),
    ];
    for (user, project, state, source, text) in rows {
        let view = view(user, project);
        let error = (state == "conflict").then_some(POSTURE_CONFLICT);
        let json = serde_json::json!({"state": state, "source": source, "error": error});
        let (got, toon) = (serde_json::to_value(&view).unwrap(), view.render_toon());
        assert_eq!(got["launch"], json, "{user}");
        let line = format!("\ngrant: none\nlaunch: {text}\n");
        assert!(toon.contains(&line), "{toon}");
        let human = format!("\nlaunch:   {text} · details: aida config permissions show\n");
        assert!(view.render_human().contains(&human), "{user}");
    }
    let human = view("[agents\n", "").render_human();
    let got = serde_json::to_value(view("[agents\n", "")).unwrap()["launch"].clone();
    assert!(got["source"].is_null() && got["state"] == "unknown");
    assert!(human.contains("\nlaunch:   unknown · ") && human.contains("\nworktree: "));
    assert!(include_str!("../launch_defaults.rs").contains(POSTURE_CONFLICT));
}

// trace:STORY-4484 | ai:claude — `[contained] enable` named when it decided; each file read once.
#[test]
fn story_4484_the_launch_line_names_the_setting_that_decided() {
    let (dir, _store) = project();
    let home = tempdir().unwrap();
    let mut env = clean_env();
    env.set_key("AIDA_HOME", home.path());
    let facts = crate::mailbox_view::observed_unbound_facts();
    let at = "2026-12-21T00:00:00Z".parse().unwrap();
    let line = || {
        let view = collect_with(dir.path(), dir.path(), &facts, quiet_inputs(), at);
        let json = serde_json::to_value(&view).unwrap();
        (view.render_toon(), json["launch"]["source"].clone())
    };
    let write = |path: &std::path::Path, text: &str| std::fs::write(path, text).unwrap();
    let agents = dir.path().join(".aida/agents.toml");
    let config = dir.path().join(".aida/config.toml");
    for d in [dir.path(), home.path()] {
        std::fs::create_dir_all(d.join(".aida")).unwrap();
    }
    let on = "[contained] enable = true in .aida/config.toml";
    let both = "[agents] bypass and [contained] enable";
    let (c, k) = (
        format!("contained · {on}"),
        format!("conflict · {both} are both true"),
    );
    let own = "the agent's own settings";
    for (file, enable, source, text) in [
        ("", true, Some(on), &c),
        ("contained = false", true, Some(on), &c),
        ("contained = true", false, None, &own.to_string()),
        ("bypass = true", true, Some(both), &k),
    ] {
        write(&agents, &format!("[agents]\n{file}\n"));
        write(&config, &format!("[contained]\nenable = {enable}\n"));
        let contained = crate::agent_config::load_agents_contained(dir.path());
        assert_eq!(contained.unwrap(), enable, "{file}");
        let (toon, json) = line();
        assert_eq!(json.as_str(), source, "{toon}");
        assert!(toon.contains(&format!("\nlaunch: {text}\n")), "{toon}");
    }
    let user = home.path().join(".aida/agents.toml");
    write(&agents, "");
    write(&config, "");
    write(&user, "[agents]\ncontained = true\n");
    let (rewrite, both) = (user.clone(), "[agents]\ncontained = true\nbypass = true\n");
    let then = move || std::fs::write(rewrite, both).unwrap();
    crate::agent_config::AFTER_READING.set(Some((user, Box::new(then))));
    let (toon, _) = line();
    assert!(
        toon.contains("\nlaunch: contained · [agents] contained = true\n"),
        "{toon}"
    );
    assert!(crate::agent_config::AFTER_READING.take().is_none());
}
