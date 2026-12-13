//! Mailbox identity policy over explicit facts (STORY-1843 B2b; the cases
//! moved here from the CLI's TASK-818/TASK-2345 policy tests).
// trace:STORY-1843 | ai:claude
use super::*;
use crate::mailbox_logical::ResolvedAudience;

fn unbound(user: &str) -> MailIdentityFacts {
    MailIdentityFacts::fixture(None, None, user, false, &[], None, None)
}

#[test]
fn unions_stable_name_and_agent_type() {
    let facts = MailIdentityFacts::fixture(
        None,
        None,
        "codex-implementer-1",
        false,
        &[],
        None,
        Some("codex"),
    );
    assert_eq!(
        inbox_identities(&facts),
        vec!["codex-implementer-1", "codex"]
    );
}

#[test]
fn stable_name_only_when_no_agent_type() {
    assert_eq!(inbox_identities(&unbound("solo-user")), vec!["solo-user"]);
}

#[test]
fn bound_child_excludes_inherited_parent_aliases() {
    let facts = MailIdentityFacts::fixture(
        Some("codex-implementer-03"),
        Some("codex"),
        "claude-advisor-01",
        false,
        &["claude-advisor-01", "parent-launch"],
        None,
        Some("claude"),
    );
    assert_eq!(
        inbox_identities(&facts),
        vec!["codex", "codex-implementer-03"]
    );
}

#[test]
fn bound_session_keeps_known_human_and_dedups() {
    let facts = MailIdentityFacts::fixture(
        Some("Claude-Implementer-02"),
        Some("claude"),
        "joe",
        true,
        &["Claude-Implementer-02"],
        Some("implementer"),
        None,
    );
    assert_eq!(
        classified_identities(&facts),
        vec![
            ("joe".to_string(), IdentityClass::Human),
            ("Claude-Implementer-02".to_string(), IdentityClass::Private),
            ("implementer".to_string(), IdentityClass::Shared),
            ("claude".to_string(), IdentityClass::Shared),
        ]
    );
}

#[test]
fn same_session_and_role_alias() {
    let facts = MailIdentityFacts::fixture(
        Some("claude-advisor-01"),
        Some("claude"),
        "CLAUDE-ADVISOR-01",
        false,
        &[],
        Some("dialog"),
        None,
    );
    assert_eq!(
        inbox_identities(&facts),
        vec!["CLAUDE-ADVISOR-01", "advisor", "claude"]
    );
}

#[test]
fn observed_takes_handle_and_vendor_from_the_binding_only() {
    let env = IdentityEnv::fixture("joe", &["parent-launch"], Some("reviewer"));
    let catalog = PeopleCatalogView::fixture(&["Joe"]);
    let facts = MailIdentityFacts::observed(
        SessionBinding::Bound(SessionBindingFacts::fixture("seat-a", "codex")),
        &catalog,
        env.clone(),
    );
    assert_eq!(facts.own_handle(), Some("seat-a"));
    assert_eq!(
        inbox_identities(&facts),
        vec!["joe", "reviewer", "codex", "seat-a"]
    );
    // Without a binding the user is the private reader.
    let unbound = MailIdentityFacts::observed(SessionBinding::Unbound, &catalog, env.clone());
    assert_eq!(
        inbox_identities(&unbound),
        vec!["joe", "parent-launch", "reviewer"]
    );
    // A selected row that fails verification grants no private inbox: not
    // the inherited user's (unless a catalog person) nor a launch alias.
    let refused = SessionBinding::Unverified(BindingRefusal::NotThisProcess);
    let unverified = MailIdentityFacts::observed(refused.clone(), &catalog, env.clone());
    assert!(unverified.binding_unverified());
    assert_eq!(inbox_identities(&unverified), vec!["joe", "reviewer"]);
    let stranger = MailIdentityFacts::observed(refused, &PeopleCatalogView::default(), env);
    assert_eq!(inbox_identities(&stranger), vec!["reviewer"]);
}

#[test]
fn audience_from_facts_classes_each_key() {
    let facts = MailIdentityFacts::fixture(
        Some("seat-a"),
        Some("claude"),
        "joe",
        true,
        &[],
        Some("advisor"),
        None,
    );
    let audience = ResolvedAudience::from_facts(&facts);
    assert_eq!(audience.private_keys(), ["seat-a"]);
    assert_eq!(audience.human_keys(), ["joe", "person:joe"]);
    assert_eq!(audience.shared_keys(), ["advisor", "claude"]);
    // Narrowing only ever selects a key the facts already authorized.
    assert!(audience.narrowed_to("ADVISOR").is_some());
    assert!(audience.narrowed_to("someone-else").is_none());
}

#[test]
fn audience_drops_unbounded_keys() {
    let facts = MailIdentityFacts::fixture(None, None, "a/b", false, &["ok-name"], None, None);
    assert_eq!(
        ResolvedAudience::from_facts(&facts).private_keys(),
        ["ok-name"]
    );
}

fn row(dir: &Path, id: &str, body: &str) -> std::path::PathBuf {
    let path = dir.join(format!("{id}.toml"));
    std::fs::write(&path, body).unwrap();
    path
}

/// A registry row. A row for this process records its live start identity
/// (what registration writes) unless `extra` records one itself.
fn row_body(id: &str, pid: u32, extra: &str) -> String {
    let start = (pid == std::process::id() && !extra.contains("pid_start"))
        .then(|| crate::proc_identity::ProcIdentity::capture(pid).ok())
        .flatten()
        .map(|id| {
            format!(
                "pid_start = \"{}\"\npid_namespace = {}\n",
                id.legacy().start,
                id.pidns_inode
            )
        })
        .unwrap_or_default();
    format!(
        "id = \"{id}\"\nagent_type = \"claude\"\npid = {pid}\nname = \"seat-a\"\n\
         started_at = \"2026-10-26T00:00:00Z\"\nlast_active_at = \"2026-10-26T00:00:00Z\"\n\
         worktree_path = \"/x\"\nsource = \"session-start-hook\"\n{start}{extra}"
    )
}

/// [`row_body`] with no recorded start identity (a legacy or crashed row).
fn row_body_without_start(id: &str, pid: u32) -> String {
    format!(
        "id = \"{id}\"\nagent_type = \"claude\"\npid = {pid}\nname = \"seat-a\"\n\
         started_at = \"2026-10-26T00:00:00Z\"\nlast_active_at = \"2026-10-26T00:00:00Z\"\n\
         worktree_path = \"/x\"\nsource = \"session-start-hook\"\n"
    )
}

#[test]
fn bug2839_sender_stamp_uses_current_session() {
    let dir = tempfile::tempdir().unwrap();
    let pid = std::process::id();
    let mut old = IdentityEnv::fixture("u", &[], None);
    old.payload_session = Some("old".into());
    let mut new = old.clone();
    new.payload_session = Some("new".into());
    let native = "native_session_id = 'old'\n";
    let current = "claude_session_id = 'new'\n";
    let stamp = |fields, env| {
        let path = row(dir.path(), "own", &row_body("own", pid, fields));
        verified_sender_session(&path, (pid, "claude"), "seat-a", env)
    };
    let both = format!("{native}{current}");
    assert_eq!(stamp(&both, &old), None);
    let current_stamp = stamp(current, &new).unwrap();
    assert_eq!(stamp(&both, &new), Some(current_stamp));
    let native_stamp = stamp(native, &old).unwrap();
    assert_eq!(
        stamp(&format!("{native}claude_session_id = '  '\n"), &old),
        Some(native_stamp)
    );
}

#[test]
fn bug2839_sender_stamp_checks_replaced_row_handle() {
    let dir = tempfile::tempdir().unwrap();
    let pid = std::process::id();
    let mut env = IdentityEnv::fixture("u", &[], None);
    env.payload_session = Some("current".into());
    let body = row_body("own", pid, "claude_session_id = 'current'\n");
    let path = row(dir.path(), "own", &body);
    let scanned: RegistryRow = toml::from_str(&read_bounded_regular(&path).unwrap()).unwrap();
    let stamp = || {
        verified_sender_session(
            &path,
            (pid, "claude"),
            scanned.name.as_deref().unwrap(),
            &env,
        )
    };
    for replacement in ["", "name = 'seat-b'\n"] {
        crate::write_atomic(
            &path,
            body.replace("name = \"seat-a\"\n", replacement).as_bytes(),
        )
        .unwrap();
        assert_eq!(stamp(), None);
    }
    crate::write_atomic(&path, body.as_bytes()).unwrap();
    assert!(stamp().is_some());
}

#[test]
fn binding_verifies_only_rows_this_process_owns() {
    let dir = tempfile::tempdir().unwrap();
    let env = IdentityEnv::fixture("u", &[], None);
    // This process's own pid: bound by ancestry (depth 0).
    let pid = std::process::id();
    let own = row(dir.path(), "own", &row_body("own", pid, ""));
    let stamp =
        |pid, env: &IdentityEnv| verified_sender_session(&own, (pid, "claude"), "seat-a", env);
    let mut session = env.clone();
    let record = |field| std::fs::write(&own, row_body("own", pid, field)).unwrap();
    record("claude_session_id = 'first'");
    assert_eq!(stamp(pid, &session), None);
    session.payload_session = Some("first".into());
    let address = stamp(pid, &session).unwrap();
    assert_eq!(
        address.address().strip_prefix("session:").unwrap().len(),
        64
    );
    assert_eq!(stamp(pid + 1, &session), None);
    session.payload_session = Some("second".into());
    assert_eq!(stamp(pid, &session), None);
    record("claude_session_id = 'second'");
    assert_ne!(address, stamp(pid, &session).unwrap());
    assert_eq!(
        SessionBindingFacts::verify(&own, &env),
        Ok(SessionBindingFacts::fixture("seat-a", "claude"))
    );
    // A pid that is not this process or an ancestor binds nothing.
    let other = row(dir.path(), "other", &row_body("other", u32::MAX - 7, ""));
    assert_eq!(
        SessionBindingFacts::verify(&other, &env),
        Err(BindingRefusal::NotThisProcess)
    );
    // Its session id binds once this process carries it in its payload.
    let mut with_payload = env.clone();
    with_payload.payload_session = Some("sid-1".into());
    let by_sid = row(
        dir.path(),
        "sid",
        &row_body("sid", u32::MAX - 7, "native_session_id = \"sid-1\"\n"),
    );
    let owner = (u32::MAX - 7, "claude");
    assert_eq!(
        verified_sender_session(&by_sid, owner, "seat-a", &with_payload),
        None
    );
    assert_eq!(
        SessionBindingFacts::verify(&by_sid, &with_payload),
        Err(BindingRefusal::NotLive)
    );
    assert_eq!(
        SessionBindingFacts::verify(&by_sid, &env),
        Err(BindingRefusal::NotThisProcess)
    );
    // Another vendor's session variable never binds a Claude row.
    let mut codex_env = env.clone();
    codex_env.client_sessions = vec![("codex", "sid-1".into())];
    assert_eq!(
        SessionBindingFacts::verify(&by_sid, &codex_env),
        Err(BindingRefusal::NotThisProcess)
    );
    // Ended, unnamed, mismatched-id and recycled-pid rows are refused.
    let ended = row(
        dir.path(),
        "ended",
        &row_body(
            "ended",
            std::process::id(),
            "ended_at = \"2026-10-26T01:00:00Z\"\n",
        ),
    );
    assert_eq!(
        SessionBindingFacts::verify(&ended, &env),
        Err(BindingRefusal::Ended)
    );
    let renamed = row(
        dir.path(),
        "renamed",
        &row_body("not-renamed", std::process::id(), ""),
    );
    assert_eq!(
        SessionBindingFacts::verify(&renamed, &env),
        Err(BindingRefusal::Corrupt)
    );
    let recycled = row(
        dir.path(),
        "recycled",
        &row_body(
            "recycled",
            std::process::id(),
            "pid_start = \"linux-starttime:1\"\n",
        ),
    );
    assert_eq!(
        SessionBindingFacts::verify(&recycled, &env),
        Err(BindingRefusal::NotThisProcess)
    );
    let unnamed = row(
        dir.path(),
        "unnamed",
        &row_body("unnamed", std::process::id(), "").replace("name = \"seat-a\"\n", ""),
    );
    assert_eq!(
        SessionBindingFacts::verify(&unnamed, &env),
        Err(BindingRefusal::NoHandle)
    );
}

#[test]
fn binding_refuses_a_symlinked_row() {
    let dir = tempfile::tempdir().unwrap();
    let env = IdentityEnv::fixture("u", &[], None);
    let real = row(
        dir.path(),
        "real",
        &row_body("link", std::process::id(), ""),
    );
    let link = dir.path().join("link.toml");
    std::os::unix::fs::symlink(&real, &link).unwrap();
    assert_eq!(
        SessionBindingFacts::verify(&link, &env),
        Err(BindingRefusal::Unreadable)
    );
}

#[test]
fn ancestry_binding_compares_the_recorded_identity_by_scheme() {
    // A legacy RFC3339 row whose pid was recycled: the live legacy start
    // differs, so the pid alone never binds.
    let legacy = "2026-10-26T00:00:00+00:00";
    let strict = |live_legacy: Option<&'static str>, live_exact: Option<&'static str>| {
        move |pid: u32, recorded: &str| {
            crate::liveness::process_identity_matches_strict_with(
                pid,
                recorded,
                |_| true,
                |_| live_legacy.map(str::to_string),
                |_| live_exact.map(str::to_string),
            )
        }
    };
    let chain = || [10u32, 7, 1].into_iter();
    assert!(!row_binds_chain(
        7,
        Some(legacy),
        chain(),
        strict(Some("2026-10-26T05:00:00+00:00"), None)
    ));
    // The same legacy row binds when the live process really is the one recorded.
    assert!(row_binds_chain(
        7,
        Some(legacy),
        chain(),
        strict(Some(legacy), None)
    ));
    // A record in another or an unknown scheme cannot be compared: refused.
    assert!(!row_binds_chain(
        7,
        Some("sysinfo-start:2026-10-26T00:00:00+00:00"),
        chain(),
        strict(None, Some("linux-starttime:42"))
    ));
    assert!(!row_binds_chain(
        7,
        Some("mystery:42"),
        chain(),
        strict(Some(legacy), Some("linux-starttime:42"))
    ));
    // Exact match binds; a pid outside the chain never does.
    assert!(row_binds_chain(
        7,
        Some("linux-starttime:42"),
        chain(),
        strict(None, Some("linux-starttime:42"))
    ));
    assert!(!row_binds_chain(
        8,
        Some("linux-starttime:42"),
        chain(),
        strict(None, Some("linux-starttime:42"))
    ));
}

#[test]
fn binding_accepts_this_process_under_its_own_recorded_identity() {
    let dir = tempfile::tempdir().unwrap();
    let env = IdentityEnv::fixture("u", &[], None);
    let me = std::process::id();
    let Ok(identity) = crate::proc_identity::ProcIdentity::capture(me) else {
        return;
    };
    let own = row(
        dir.path(),
        "exact",
        &row_body(
            "exact",
            me,
            &format!(
                "pid_start = \"{}\"\npid_namespace = {}\n",
                identity.legacy().start,
                identity.pidns_inode
            ),
        ),
    );
    assert!(SessionBindingFacts::verify(&own, &env).is_ok());
    let legacy = row(
        dir.path(),
        "legacy",
        &row_body("legacy", me, "pid_start = \"2001-01-01T00:00:00+00:00\"\n"),
    );
    assert_eq!(
        SessionBindingFacts::verify(&legacy, &env),
        Err(BindingRefusal::NotThisProcess)
    );
}

#[test]
fn lookup_binds_the_nearest_registered_ancestor_and_fails_closed() {
    let dir = tempfile::tempdir().unwrap();
    let env = IdentityEnv::fixture("parent-user", &["parent-handle"], None);
    let me = std::process::id();
    // No registry: unbound.
    assert_eq!(
        SessionBinding::lookup_in_chain(&dir.path().join("none"), &env, &[me]),
        SessionBinding::Unbound
    );
    // A row for this process wins over one for a more distant ancestor.
    row(
        dir.path(),
        "near",
        &row_body("near", me, "").replace("seat-a", "near-seat"),
    );
    row(dir.path(), "far", &row_body("far", u32::MAX - 3, ""));
    assert_eq!(
        SessionBinding::lookup_in_chain(dir.path(), &env, &[me, u32::MAX - 3]),
        SessionBinding::Bound(SessionBindingFacts::fixture("near-seat", "claude"))
    );
    // Ended rows are not candidates; a candidate that fails verification
    // (the far pid is not really an ancestor) binds nothing.
    let only_far = tempfile::tempdir().unwrap();
    row(only_far.path(), "far", &row_body("far", u32::MAX - 3, ""));
    row(
        only_far.path(),
        "gone",
        &row_body("gone", me, "ended_at = \"2026-10-26T01:00:00Z\"\n"),
    );
    assert_eq!(
        SessionBinding::lookup_in_chain(only_far.path(), &env, &[me, u32::MAX - 3]),
        SessionBinding::Unverified(BindingRefusal::NotThisProcess)
    );
}

#[test]
fn a_row_with_no_recorded_start_never_binds_by_pid_alone() {
    // trace:STORY-1843 | ai:claude — a legacy or crashed row whose pid an
    // ancestor shell now reuses: the pid matches, nothing proves the process.
    let chain = || [10u32, 7, 1].into_iter();
    assert!(!row_binds_chain(7, None, chain(), |_, _| true));
    let dir = tempfile::tempdir().unwrap();
    let me = std::process::id();
    let recycled = row(
        dir.path(),
        "recycled",
        &row_body_without_start("recycled", me),
    );
    let env = IdentityEnv::fixture("u", &[], None);
    assert_eq!(
        SessionBindingFacts::verify(&recycled, &env),
        Err(BindingRefusal::NotThisProcess)
    );
    assert_eq!(
        SessionBinding::lookup_in_chain(dir.path(), &env, &[me]),
        SessionBinding::Unverified(BindingRefusal::NotThisProcess)
    );
    // Session selection cannot rehabilitate missing process evidence.
    let claude = IdentityEnv {
        claude_pid: Some(me),
        ..IdentityEnv::fixture("u", &[], None)
    };
    assert_eq!(
        SessionBindingFacts::verify(&recycled, &claude),
        Err(BindingRefusal::NotLive)
    );
}

/// F1 (STORY-1843 D1): a reservation gives a row its recipient UUID only
/// when it names that row or one of its native sessions.
// trace:STORY-1843 | ai:claude
#[test]
fn reservation_recipient_requires_the_row_or_its_session() {
    let tmp = tempfile::tempdir().unwrap();
    let agents = tmp.path();
    std::fs::create_dir_all(agents.join("handles")).unwrap();
    let uuid = "0a1b2c3d-0000-4000-8000-00000000abcd";
    let write = |body: &str| std::fs::write(agents.join("handles/rev-a.toml"), body).unwrap();
    let base = format!(
        "handle = \"rev-a\"\nrecipient_id = \"{uuid}\"\nagent_type = \"codex\"\nreserved_at = \"2026-10-28T00:00:00Z\"\n"
    );

    write(&format!(
        "{base}registry_id = \"row-other\"\nnative_session_id = \"sess-other\"\n"
    ));
    assert_eq!(
        reservation_recipient(agents, "rev-a", "row-1", &["sess-1"]),
        None
    );

    write(&format!("{base}registry_id = \"row-1\"\n"));
    assert_eq!(
        reservation_recipient(agents, "rev-a", "row-1", &[]).map(|r| r.as_str().to_string()),
        Some(uuid.to_string())
    );
    write(&format!("{base}native_session_id = \"sess-1\"\n"));
    assert!(reservation_recipient(agents, "rev-a", "row-1", &["sess-1"]).is_some());
    assert_eq!(
        reservation_recipient(agents, "rev-a", "row-1", &["sess-2"]),
        None
    );

    // Neither field set, a malformed UUID, a wrong handle or a symlink: None.
    write(&base);
    assert_eq!(reservation_recipient(agents, "rev-a", "row-1", &[""]), None);
    write(&format!(
        "handle = \"rev-a\"\nrecipient_id = \"not-a-uuid\"\nregistry_id = \"row-1\"\n"
    ));
    assert_eq!(reservation_recipient(agents, "rev-a", "row-1", &[]), None);
    write(&format!(
        "{}registry_id = \"row-1\"\n",
        base.replace("\"rev-a\"", "\"rev-b\"")
    ));
    assert_eq!(reservation_recipient(agents, "rev-a", "row-1", &[]), None);
    std::fs::write(
        agents.join("real.toml"),
        format!("{base}registry_id = \"row-1\"\n"),
    )
    .unwrap();
    std::fs::remove_file(agents.join("handles/rev-a.toml")).unwrap();
    std::os::unix::fs::symlink(agents.join("real.toml"), agents.join("handles/rev-a.toml"))
        .unwrap();
    assert_eq!(reservation_recipient(agents, "rev-a", "row-1", &[]), None);
}

// A mail-wake watcher reads an armed, live row's own handle and role only:
// never this process's user, aliases, role or vendor group.
// trace:STORY-HOME-096 | ai:claude
#[test]
fn story_home_096_watched_row_reads_its_own_handle_and_role_only() {
    let dir = tempfile::tempdir().unwrap();
    let live = |_: u32, start: &str, _: Option<u64>| start == "S1";
    let armed = row(
        dir.path(),
        "armed",
        &row_body(
            "armed",
            u32::MAX - 7,
            "pid_start = \"S1\"\nrole = \"implementer\"\nmail_wake = \"armed\"\n",
        ),
    );
    let facts = MailIdentityFacts::watched_with(&armed, live).unwrap();
    assert_eq!(inbox_identities(&facts), vec!["seat-a", "implementer"]);
    let audience = ResolvedAudience::from_facts(&facts);
    assert!(audience.narrowed_to("advisor").is_none());
    assert!(audience.narrowed_to("claude").is_none(), "no vendor group");

    let refusals = [
        (
            "pending",
            "pid_start = \"S1\"\nmail_wake = \"pending\"\n",
            BindingRefusal::NotArmed,
        ),
        (
            "retired",
            "pid_start = \"S1\"\nmail_wake = \"retired\"\n",
            BindingRefusal::NotArmed,
        ),
        ("unset", "pid_start = \"S1\"\n", BindingRefusal::NotArmed),
        (
            "recycled",
            "pid_start = \"S2\"\nmail_wake = \"armed\"\n",
            BindingRefusal::NotLive,
        ),
        (
            "nostart",
            "mail_wake = \"armed\"\n",
            BindingRefusal::NotLive,
        ),
        (
            "ended",
            "pid_start = \"S1\"\nmail_wake = \"armed\"\nended_at = \"2026-10-27T00:00:00Z\"\n",
            BindingRefusal::Ended,
        ),
    ];
    for (id, extra, why) in refusals {
        let path = row(dir.path(), id, &row_body(id, u32::MAX - 7, extra));
        assert_eq!(
            MailIdentityFacts::watched_with(&path, live),
            Err(why),
            "{id}"
        );
    }
    let renamed = row(
        dir.path(),
        "renamed",
        &row_body(
            "other-id",
            u32::MAX - 7,
            "pid_start = \"S1\"\nmail_wake = \"armed\"\n",
        ),
    );
    assert_eq!(
        MailIdentityFacts::watched_with(&renamed, live),
        Err(BindingRefusal::Corrupt)
    );
}

// trace:TASK-3366 | ai:codex
#[test]
#[cfg(target_os = "linux")]
fn proc_identity_s4_watched_mail_requires_full_local_tuple() {
    let dir = tempfile::tempdir().unwrap();
    let identity = crate::proc_identity::ProcIdentity::capture(std::process::id()).unwrap();
    let body = row_body(
        "watched",
        identity.pid,
        r#"mail_wake = "armed"
"#,
    );
    let path = row(dir.path(), "watched", &body);
    assert!(MailIdentityFacts::watched(&path).is_ok());
    let versioned = body.replace("id = \"watched\"", "id = \"proc-identity-v1:watched\"");
    assert_ne!(versioned, body);
    std::fs::write(&path, &versioned).unwrap();
    assert!(MailIdentityFacts::watched(&path).is_ok());
    std::fs::write(&path, &body).unwrap();
    // Old strict readers refuse the new registry scheme; they cannot silently
    // authorize a partial identity during a mixed-version rollout.
    assert!(!crate::liveness::process_identity_matches_strict(
        identity.pid,
        &identity.legacy().start
    ));
    for altered in [
        body.replace(
            &format!("pid_namespace = {}", identity.pidns_inode),
            &format!("pid_namespace = {}", identity.pidns_inode ^ 1),
        ),
        body.replace(
            &identity.legacy().start,
            &format!("linux-starttime:{}", identity.starttime),
        ),
        body.replace(&identity.legacy().start, &{
            let mut id = identity.clone();
            id.starttime += 1;
            id.legacy().start
        }),
        body.replace(&format!("pid_namespace = {}\n", identity.pidns_inode), ""),
    ] {
        std::fs::write(&path, altered).unwrap();
        assert_eq!(
            MailIdentityFacts::watched(&path),
            Err(BindingRefusal::NotLive)
        );
    }
}

// trace:TASK-3366 | ai:codex
#[test]
#[cfg(target_os = "linux")]
fn proc_identity_s4_foreign_observer_session_binding() {
    use crate::proc_identity::{DeadReason, UnknownReason, Verdict};
    let dir = tempfile::tempdir().unwrap();
    let mut env = IdentityEnv::fixture("u", &[], None);
    env.payload_session = Some("sandbox-session".into());
    let body = row_body(
        "sandbox",
        std::process::id(),
        "native_session_id = \"sandbox-session\"\n",
    );
    let old = "2026-10-26T00:00:00Z";
    let body = body.replace(old, &chrono::Utc::now().to_rfc3339());
    let path = row(dir.path(), "sandbox", &body);
    let foreign = |id: &crate::proc_identity::ProcIdentity| {
        crate::proc_identity::judge(
            id,
            &crate::proc_identity::ObserverFacts {
                same_node: true,
                boot_id: Some(&id.boot_id),
                pidns_inode: Some(id.pidns_inode ^ 1),
                complete_procfs: true,
            },
            || panic!("a foreign observer must not probe the numeric host PID"),
        )
    };
    assert!(SessionBindingFacts::verify_with(&path, &env, foreign).is_ok());
    let mut pid_only = env.clone();
    pid_only.payload_session = None;
    pid_only.claude_pid = Some(std::process::id());
    assert_eq!(
        SessionBindingFacts::verify_with(&path, &pid_only, foreign),
        Err(BindingRefusal::NotLive)
    );
    assert_eq!(
        SessionBindingFacts::verify_with(&path, &env, |_| Verdict::ForeignUnknown(
            UnknownReason::IncompleteProcfs
        )),
        Err(BindingRefusal::NotLive)
    );

    assert_eq!(
        SessionBindingFacts::verify_with(&path, &env, |_| Verdict::Dead(DeadReason::Reused)),
        Err(BindingRefusal::NotLive)
    );
    // SessionStart-only rows keep their private inbox through long tool turns.
    let aged = body.replace(
        &chrono::Utc::now().format("%Y-%m-%d").to_string(),
        "2020-01-01",
    );
    std::fs::write(&path, &aged).unwrap();
    assert!(SessionBindingFacts::verify_with(&path, &env, foreign).is_ok());
    std::fs::write(
        &path,
        format!("{aged}\nended_at = \"2026-11-01T00:00:00Z\"\n"),
    )
    .unwrap();
    assert_eq!(
        SessionBindingFacts::verify_with(&path, &env, foreign),
        Err(BindingRefusal::Ended)
    );
}

// trace:STORY-2745 | ai:claude
#[test]
fn story2745_a_named_seat_is_a_shared_inbox_identity() {
    let mut facts =
        MailIdentityFacts::fixture(None, None, "joe", false, &[], Some("implementer"), None);
    facts.seat = Some(" Integration ".into());
    let ids = classified_identities(&facts);
    assert!(
        ids.contains(&("seat:integration".to_string(), IdentityClass::Shared)),
        "{ids:?}"
    );
    assert!(ids.iter().any(|(id, _)| id == "implementer"), "{ids:?}");
    facts.seat = Some("not a seat!".into());
    assert!(!inbox_identities(&facts)
        .iter()
        .any(|id| id.starts_with("seat:")));
    assert_eq!(seat_address("Integration"), Some("seat:integration".into()));
    assert_eq!(seat_address("  "), None);
}

// STORY-2745 review F2: a bound session's seat comes from its registry row
// when its env does not carry `AIDA_ROTATION_SEAT` (a Codex tool shell, a
// `--bg` spare), and the row wins over a stale env seat.
// trace:STORY-2745 | ai:claude
#[test]
fn story2745_a_bound_rows_seat_is_the_sessions_seat() {
    let catalog = PeopleCatalogView::fixture(&[]);
    let mut bound = SessionBindingFacts::fixture("integ-7", "codex");
    bound.seat = Some("integration".into());
    let env = IdentityEnv::fixture("integ-7", &[], Some("implementer"));
    let facts =
        MailIdentityFacts::observed(SessionBinding::Bound(bound.clone()), &catalog, env.clone());
    assert_eq!(facts.seat(), Some("integration"));
    assert!(inbox_identities(&facts).contains(&"seat:integration".to_string()));
    let mut stale = env.clone();
    stale.seat = Some("other".into());
    let facts = MailIdentityFacts::observed(SessionBinding::Bound(bound), &catalog, stale.clone());
    assert_eq!(facts.seat(), Some("integration"));
    // Unbound: the env's seat.
    let facts = MailIdentityFacts::observed(SessionBinding::Unbound, &catalog, stale);
    assert_eq!(facts.seat(), Some("other"));
}

// STORY-2745 review: a recycled `--bg` spare linked to a launch without
// `--seat` has a registry row with no seat, while its env still carries the
// earlier launch's `AIDA_ROTATION_SEAT`. The row decides: the session holds
// no seat, reads no `seat:<old>` mail and stamps no `from_seat`.
// trace:STORY-2745 | ai:claude
#[test]
fn story2745_a_seatless_row_overrides_a_stale_env_seat() {
    let catalog = PeopleCatalogView::fixture(&[]);
    let mut stale = IdentityEnv::fixture("spare-3", &[], Some("implementer"));
    stale.seat = Some("integration".into());
    let seatless = SessionBindingFacts::fixture("spare-3", "claude");
    assert_eq!(seatless.seat, None);
    let facts =
        MailIdentityFacts::observed(SessionBinding::Bound(seatless), &catalog, stale.clone());
    assert_eq!(facts.seat(), None);
    let ids = inbox_identities(&facts);
    assert!(!ids.iter().any(|id| id.starts_with("seat:")), "{ids:?}");
    // The rest of the identity is unchanged.
    assert!(ids.contains(&"spare-3".to_string()), "{ids:?}");
    assert!(ids.contains(&"implementer".to_string()), "{ids:?}");
    // A row that failed verification gives no seat either.
    let facts = MailIdentityFacts::observed(
        SessionBinding::Unverified(BindingRefusal::NotLive),
        &catalog,
        stale,
    );
    assert_eq!(facts.seat(), None);
    let ids = inbox_identities(&facts);
    assert!(!ids.iter().any(|id| id.starts_with("seat:")), "{ids:?}");
}

// trace:BUG-2615 | ai:codex
#[test]
fn bug_2615_catalog_preserves_people_and_requires_current_peer_lease() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    std::fs::create_dir_all(root.join("registry")).unwrap();
    std::fs::write(
        root.join("registry/team.toml"),
        "[members]\nRoster = ['operator']\n",
    )
    .unwrap();
    let leases = root.join("coordination/leases");
    std::fs::create_dir_all(&leases).unwrap();
    let now = chrono::Utc::now();
    for (name, heartbeat, ttl) in [
        ("live", now.to_rfc3339(), 1800),
        (
            "expired",
            (now - chrono::Duration::hours(1)).to_rfc3339(),
            1800,
        ),
        (
            "future",
            (now + chrono::Duration::hours(1)).to_rfc3339(),
            1800,
        ),
        ("invalid", "not-a-time".into(), 1800),
        ("unbounded", now.to_rfc3339(), 0),
    ] {
        std::fs::write(leases.join(format!("{name}.toml")), format!(
            "scope = 'TASK-peer'\nnode_id = '{name}'\nheartbeat_at = '{heartbeat}'\nttl_secs = {ttl}\n"
        )).unwrap();
    }
    // Registered human handles remain addressable without a node lease.
    std::fs::write(root.join("metadata.yaml"),
        "users:\n- id: 00000000-0000-0000-0000-000000000001\n  name: Author\n  email: author@example.invalid\n  handle: author-only\n  created_at: 2026-01-01T00:00:00Z\n").unwrap();
    let metadata = crate::GitBackend::read_metadata_only(root).unwrap();
    assert_eq!(metadata.users[0].handle, "author-only");
    let catalog = PeopleCatalogView::load(root);
    assert!(catalog.contains("roster"));
    assert!(catalog.contains("LIVE"));
    assert_eq!(
        catalog.spellings().get("author-only").unwrap(),
        "author-only"
    );
    for refused in ["expired", "future", "invalid", "unbounded"] {
        assert!(!catalog.contains(refused), "{refused} must not enroll");
    }
    std::fs::remove_file(leases.join("live.toml")).unwrap();
    assert!(!PeopleCatalogView::load(root).contains("live"));
}

// trace:BUG-2615 | ai:codex
#[test]
fn bug_2615_verified_local_session_outlives_node_claim_ttl() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let clone = root.join("peer");
    let sessions = clone.join(".aida/sessions");
    let claims = root.join("coordination/leases");
    std::fs::create_dir_all(&sessions).unwrap();
    std::fs::create_dir_all(&claims).unwrap();
    std::fs::write(
        sessions.join("peer.toml"),
        format!(
            "scope = 'TASK-peer'\nworktree_path = '{}'\nstarted_at = '{}'\n",
            clone.display(),
            chrono::Utc::now().to_rfc3339()
        ),
    )
    .unwrap();
    std::fs::write(claims.join("peer.toml"), format!(
        "scope = 'TASK-peer'\nnode_id = 'local-peer'\nheartbeat_at = '{}'\nttl_secs = 1800\nhost = '{}'\nclone_path = '{}'\n",
        (chrono::Utc::now() - chrono::Duration::hours(1)).to_rfc3339(),
        sysinfo::System::host_name().unwrap(), clone.display())).unwrap();
    assert!(PeopleCatalogView::load(root).contains("local-peer"));
    std::fs::remove_file(sessions.join("peer.toml")).unwrap();
    assert!(!PeopleCatalogView::load(root).contains("local-peer"));
}

// trace:BUG-dba5aefa4a8f4b11ae8f4609ac7dd19a-019 | ai:codex
#[test]
fn catalog_reads_each_needed_clone_once_per_load() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let claims = root.join("coordination/leases");
    let live_clone = root.join("live-clone");
    let empty_clone = root.join("empty-clone");
    let fresh_clone = root.join("fresh-clone");
    for clone in [&live_clone, &empty_clone, &fresh_clone] {
        std::fs::create_dir_all(crate::liveness::leases_dir(clone)).unwrap();
    }
    std::fs::create_dir_all(&claims).unwrap();
    let host = sysinfo::System::host_name().unwrap();
    let now = chrono::Utc::now();
    let expired = now - chrono::Duration::hours(1);
    let write_claim = |name: &str, clone: &Path, heartbeat: chrono::DateTime<chrono::Utc>| {
        std::fs::write(claims.join(format!("{name}.toml")), format!(
            "scope = 'TASK-peer'\nnode_id = '{name}'\nheartbeat_at = '{}'\nttl_secs = 1800\nhost = '{host}'\nclone_path = '{}'\n",
            heartbeat.to_rfc3339(), clone.display(),
        )).unwrap();
    };
    let write_session = |clone: &Path, file, scope, started: chrono::DateTime<chrono::Utc>, pid| {
        std::fs::write(
            crate::liveness::leases_dir(clone).join(file),
            format!(
                "scope = '{scope}'\nstarted_at = '{}'\nclaim_verb = true\ncreator_pid = {pid}\n",
                started.to_rfc3339()
            ),
        )
        .unwrap();
    };
    let pid = std::process::id();
    write_session(&live_clone, "current.toml", "task-PEER", now, pid);
    write_session(&live_clone, "older.toml", "TASK-peer", expired, 0);
    write_session(
        &live_clone,
        "other.toml",
        "TASK-other",
        now + chrono::Duration::seconds(1),
        0,
    );
    for i in 0..50 {
        write_claim(&format!("peer-{i}"), &live_clone, expired);
    }
    write_claim("empty-peer", &empty_clone, expired);
    write_claim("fresh-peer", &fresh_clone, now);

    let load = || {
        let mut reads = HashMap::new();
        let catalog = PeopleCatalogView::load_with_session_reader(root, |clone| {
            *reads.entry(clone.to_path_buf()).or_insert(0) += 1;
            crate::liveness::read_session_leases(clone)
        });
        assert_eq!(
            reads,
            HashMap::from([(live_clone.clone(), 1), (empty_clone.clone(), 1)])
        );
        catalog
    };
    let catalog = load();
    for i in 0..50 {
        assert!(catalog.contains(&format!("peer-{i}")));
    }
    assert!(catalog.contains("fresh-peer"));
    assert!(!catalog.contains("empty-peer"));
    write_session(&empty_clone, "current.toml", "TASK-peer", now, pid);
    assert!(load().contains("empty-peer"));
}

// trace:BUG-2615 | ai:codex
#[test]
fn bug_2615_process_backed_peers_require_live_local_holder_identity() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let claims = root.join("coordination/leases");
    std::fs::create_dir_all(&claims).unwrap();
    let host = sysinfo::System::host_name().unwrap();
    let namespace = crate::pid_observer::current_pid_namespace().unwrap();
    assert!(crate::pid_observer::PidObserver::current().can_observe(Some(namespace)));
    let pid = std::process::id();
    let start = crate::liveness::process_start_identity(pid).unwrap();
    let mut child = std::process::Command::new("true").spawn().unwrap();
    let dead_pid = child.id();
    child.wait().unwrap();
    // A current PID with another start identity models a recycled holder.
    for (name, holder_pid, identity, holder_host, holder_namespace, age, admitted) in [
        (
            "live",
            pid,
            Some(start.as_str()),
            host.as_str(),
            namespace,
            0,
            true,
        ),
        (
            "dead",
            dead_pid,
            Some(start.as_str()),
            host.as_str(),
            namespace,
            0,
            false,
        ),
        (
            "recycled",
            pid,
            Some("linux-starttime:0"),
            host.as_str(),
            namespace,
            0,
            false,
        ),
        (
            "unverifiable",
            pid,
            None,
            host.as_str(),
            namespace,
            0,
            false,
        ),
        (
            "foreign-namespace",
            dead_pid,
            Some(start.as_str()),
            host.as_str(),
            namespace + 1,
            0,
            true,
        ),
        (
            "remote",
            dead_pid,
            Some(start.as_str()),
            "remote.invalid",
            namespace,
            0,
            true,
        ),
        (
            "expired-live",
            pid,
            Some(start.as_str()),
            host.as_str(),
            namespace,
            3600,
            false,
        ),
        (
            "expired-foreign",
            dead_pid,
            None,
            host.as_str(),
            namespace + 1,
            3600,
            false,
        ),
        (
            "expired-remote",
            dead_pid,
            None,
            "remote.invalid",
            namespace,
            3600,
            false,
        ),
    ] {
        let mut lease = format!(
            "scope = 'TASK-peer'\nnode_id = '{name}'\nheartbeat_at = '{}'\nttl_secs = 1800\nhost = '{holder_host}'\nprocess_backed = true\npid = {holder_pid}\npid_namespace = {holder_namespace}\n",
            (chrono::Utc::now() - chrono::Duration::seconds(age)).to_rfc3339()
        );
        if let Some(identity) = identity {
            lease.push_str(&format!("pid_start_time = '{identity}'\n"));
        }
        std::fs::write(claims.join(format!("{name}.toml")), lease).unwrap();
        assert_eq!(
            PeopleCatalogView::load(root).contains(name),
            admitted,
            "{name}"
        );
    }
}

// A custom role named `session:ops` keeps its mail; only the verified
// `session:<64 hex>` shape is reserved. A conflicting replica pair binds
// its ID to the session named by either replica. trace:BUG-2839 | ai:claude
#[test]
fn bug_2839_ac2a_r1_session_named_role_and_replica_conflict() {
    use crate::mailbox::{is_session_key, Message};
    let facts =
        MailIdentityFacts::fixture(None, None, "joe", false, &[], Some("session:ops"), None);
    assert!(inbox_identities(&facts).contains(&"session:ops".to_string()));
    let audience = ResolvedAudience::from_facts(&facts);
    let to = |id: &str, key: &str| -> Message {
        let to = serde_json::json!({"kind": "agent", "agent": key});
        let m = serde_json::json!({"id": id, "thread_id": id, "from": "s", "to": to, "timestamp": 1, "body": ""});
        serde_json::from_value(m).unwrap()
    };
    let role_mail = to("ops", "session:ops");
    assert!(audience.permits_session_mail(&role_mail));
    assert_eq!(audience.matching_keys(&role_mail), ["session:ops"]);
    assert!(audience.narrowed_to("session:ops").is_some());
    let key = |c: &str| format!("session:{}", c.repeat(64));
    let (a, b) = (key("a"), key("b"));
    assert!(!is_session_key("session:ops") && is_session_key(&a.to_uppercase()));
    let local = [to("x", &a)];
    let canonical = [to("x", "bob"), role_mail];
    let session = |s: &str| VerifiedSenderSession(s.into());
    let reader = |s| ResolvedAudience::from_facts(&unbound("bob").with_verified_session(s));
    for (who, kept) in [(None, 1), (Some(session(&b)), 1), (Some(session(&a)), 2)] {
        assert_eq!(reader(who).owned_merge(&local, &canonical).len(), kept);
    }
}

// The mail-wake watcher of an armed row sees mail to the session that row
// stamps on its sends, and no other session's. trace:BUG-2839 | ai:claude
#[test]
fn bug_2839_ac2b_watched_row_sees_its_own_session_mail() {
    let dir = tempfile::tempdir().unwrap();
    let pid = std::process::id();
    let mut env = IdentityEnv::fixture("u", &[], None);
    env.payload_session = Some("w".into());
    let extra = "claude_session_id = 'w'\nmail_wake = \"armed\"\n";
    let path = row(dir.path(), "own", &row_body("own", pid, extra));
    let stamp = verified_sender_session(&path, (pid, "claude"), "seat-a", &env).unwrap();
    let facts = MailIdentityFacts::watched_with(&path, |_, _, _| true).unwrap();
    let audience = ResolvedAudience::from_facts(&facts);
    let to = |key: &str| -> crate::mailbox::Message {
        let to = serde_json::json!({"kind": "agent", "agent": key});
        let m = serde_json::json!({"id": "r", "thread_id": "r", "from": "s", "to": to, "timestamp": 1, "body": ""});
        serde_json::from_value(m).unwrap()
    };
    let own = stamp.address();
    assert_eq!(audience.matching_keys(&to(own)), [own]);
    let other = format!("session:{}", "b".repeat(64));
    assert!(audience.matching_keys(&to(&other)).is_empty());
}

// A verified author keeps its session-addressed reply as sent mail with no
// key of it; another session of the recipient's role does not. trace:BUG-2839 | ai:claude
#[test]
fn bug_2839_ac2b_r1_author_keeps_its_sent_reply() {
    let key = |c: &str| format!("session:{}", c.repeat(64));
    let (author, recipient, other) = (key("a"), key("b"), key("c"));
    let to = serde_json::json!({"kind": "agent", "agent": recipient});
    let m = serde_json::json!({"id": "r", "thread_id": "p", "from": "a", "from_session": author,
        "to": to, "timestamp": 1, "body": ""});
    let reply: crate::mailbox::Message = serde_json::from_value(m).unwrap();
    let session = |s: &str| VerifiedSenderSession(s.into());
    let reader = |s| ResolvedAudience::from_facts(&unbound("bob").with_verified_session(Some(s)));
    for (who, kept) in [(&author, 1), (&recipient, 1), (&other, 0)] {
        let merged = reader(session(who)).addressable_merge(&[reply.clone()], &[]);
        assert_eq!(merged.len(), kept, "{who}");
    }
    let own = reader(session(&author));
    assert!(own.matching_keys(&reply).is_empty() && !own.holds_key(&recipient));
}
