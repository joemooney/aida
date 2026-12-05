//! `aida mandate renew`: extend the active mandate in place — one test per
//! acceptance bullet.
// trace:STORY-B6B1278890774EF993D2EBC327862470-166 | ai:claude

use super::*;

fn t0() -> DateTime<Utc> {
    "2026-10-31T12:00:00Z".parse().unwrap()
}

fn human_ok() -> Result<()> {
    Ok(())
}

fn no_tty() -> Result<()> {
    bail!("role grants require a human at an interactive TTY")
}

/// A drive mandate with every non-default flag set, started at `t0` for 8h.
fn started(dir: &Path) -> Mandate {
    start_with_scopes(
        dir,
        &human_ok,
        "joe",
        Duration::hours(8),
        Some("weekend fire".into()),
        true,
        true,
        BTreeSet::from([Scope::ShipHeld]),
        t0(),
    )
    .unwrap()
}

fn on_disk(dir: &Path, at: DateTime<Utc>) -> (Vec<Mandate>, Vec<String>) {
    load_valid(dir, "joe", at)
}

// ── AC1: human at an interactive terminal only ─────────────────────────────

// trace:STORY-B6B1278890774EF993D2EBC327862470-166.acef92fe | ai:claude
#[test]
fn renew_refuses_without_a_human_at_a_terminal_and_leaves_the_record_alone() {
    let tmp = tempfile::tempdir().unwrap();
    let m = started(tmp.path());
    let err = renew(tmp.path(), &no_tty, "joe", None, t0() + Duration::hours(1)).unwrap_err();
    assert!(err.to_string().contains("interactive terminal"), "{err}");
    let (valid, _) = on_disk(tmp.path(), t0());
    assert_eq!(valid, vec![m]);
}

// ── AC2: only an active, unexpired mandate ─────────────────────────────────

// trace:STORY-B6B1278890774EF993D2EBC327862470-166.acdac1e7 | ai:claude
// trace:STORY-b6b1278890774ef993d2ebc327862470-342.ac53ee20 | ai:claude
#[test]
fn renew_with_no_mandate_points_at_start() {
    let tmp = tempfile::tempdir().unwrap();
    let err = renew(tmp.path(), &human_ok, "joe", None, t0()).unwrap_err();
    // The exact line to run, not just a mention of `start`.
    assert_eq!(
        err.to_string(),
        "no renewable mandate; run: aida mandate start --ship-held"
    );
    assert!(err
        .to_string()
        .lines()
        .any(|l| l.ends_with("run: aida mandate start --ship-held")));
}

// trace:STORY-B6B1278890774EF993D2EBC327862470-166.acdac1e7 | ai:claude
// trace:STORY-b6b1278890774ef993d2ebc327862470-342.ace68c46 | ai:claude
#[test]
fn renew_revives_expired_but_refuses_stopped_mandates() {
    let tmp = tempfile::tempdir().unwrap();
    // trace:STORY-2346 | ai:codex
    let original = started(tmp.path());
    let late = t0() + Duration::hours(9);
    let (revived, receipt) = renew(tmp.path(), &human_ok, "joe", None, late).unwrap();
    assert_ne!(revived.id, original.id);
    assert_eq!(revived.issued_at, late);
    assert_eq!(revived.expires_at, late + Duration::hours(8));
    assert_eq!(receipt.previous_expires_at, original.expires_at);
    assert!(revived.renewals.is_empty());
    assert_eq!(revived.scopes, original.scopes);
    assert_eq!(revived.kind, original.kind);
    assert_eq!(revived.reason, original.reason);
    assert_eq!(revived.include_supervised, original.include_supervised);
    let (records, warnings) = on_disk(tmp.path(), late);
    assert!(warnings.is_empty(), "{warnings:?}");
    assert!(records.contains(&original));
    assert_eq!(state_at(&records, late), MandateState::Active(revived));

    let tmp = tempfile::tempdir().unwrap();
    started(tmp.path());
    stop(tmp.path(), &human_ok, "joe", t0() + Duration::hours(1)).unwrap();
    let err = renew(
        tmp.path(),
        &human_ok,
        "joe",
        None,
        t0() + Duration::hours(2),
    )
    .unwrap_err();
    assert!(err.to_string().contains("aida mandate start"), "{err}");
}

// ── AC3: scope and flags kept; expiry = now + duration, capped ─────────────

// trace:STORY-B6B1278890774EF993D2EBC327862470-166.ac139435 | ai:claude
// trace:STORY-b6b1278890774ef993d2ebc327862470-342.ac3d0b19 | ai:claude
#[test]
fn renew_keeps_scope_and_flags_and_defaults_to_the_original_duration() {
    let tmp = tempfile::tempdir().unwrap();
    let before = started(tmp.path());
    let at = t0() + Duration::hours(6);
    let (after, renewal) = renew(tmp.path(), &human_ok, "joe", None, at).unwrap();
    assert_eq!(after.expires_at, at + Duration::hours(8));
    assert_eq!(renewal.expires_at, after.expires_at);
    assert_eq!(after.id, before.id);
    assert_eq!(after.principal, before.principal);
    assert_eq!(after.seat, before.seat);
    assert_eq!(after.scope, before.scope);
    assert_eq!(after.scopes, before.scopes);
    assert_eq!(after.kind, before.kind);
    assert_eq!(after.include_supervised, before.include_supervised);
    assert_eq!(after.reason, before.reason);
    assert_eq!(after.issued_at, before.issued_at);
    let (valid, warnings) = on_disk(tmp.path(), at);
    assert!(warnings.is_empty(), "{warnings:?}");
    assert_eq!(valid, vec![after.clone()]);
    assert_eq!(after.effective_scopes(), before.effective_scopes());

    // A second default renewal still uses the ORIGINAL duration.
    let at2 = at + Duration::hours(1);
    let (again, _) = renew(tmp.path(), &human_ok, "joe", None, at2).unwrap();
    assert_eq!(again.expires_at, at2 + Duration::hours(8));
}

// trace:STORY-B6B1278890774EF993D2EBC327862470-166.ac139435 | ai:claude
#[test]
fn renew_for_an_explicit_duration_is_capped_like_start() {
    let tmp = tempfile::tempdir().unwrap();
    started(tmp.path());
    let at = t0() + Duration::hours(2);
    let (m, _) = renew(
        tmp.path(),
        &human_ok,
        "joe",
        Some(Duration::minutes(90)),
        at,
    )
    .unwrap();
    assert_eq!(m.expires_at, at + Duration::minutes(90));
    // The CLI parses `--for` with start's grammar: the same 24h maximum,
    // and its own message (no "use renew" hint to someone renewing).
    let err = format!("{:#}", parse_renew_for("25h").unwrap_err());
    assert!(err.contains("--for may be at most 24h"), "{err}");
    assert!(!err.contains("mandate renew"), "{err}");
    assert!(format!("{:#}", parse_renew_for("x").unwrap_err()).contains("--for"));
    assert_eq!(parse_renew_for("24h").unwrap(), MAX_TTL);
    assert!(parse_ttl("25h").is_err());
    assert_eq!(parse_ttl("24h").unwrap(), MAX_TTL);
    // The gate never writes more than the cap, whatever it is handed.
    let (m, _) = renew(tmp.path(), &human_ok, "joe", Some(Duration::hours(30)), at).unwrap();
    assert_eq!(m.expires_at, at + MAX_TTL);
}

// ── AC4: lineage record, renewal count in status ───────────────────────────

// trace:STORY-B6B1278890774EF993D2EBC327862470-166.aca17345 | ai:claude
#[test]
fn renew_records_its_lineage_and_status_shows_the_count() {
    let tmp = tempfile::tempdir().unwrap();
    let before = started(tmp.path());
    // Renewed late enough that the whole lifetime exceeds 24h from issuance:
    // the cap runs from the latest renewal, so the record stays valid.
    let at = t0() + Duration::hours(7);
    let (_, first) = renew(tmp.path(), &human_ok, "joe", None, at).unwrap();
    let at2 = t0() + Duration::hours(14);
    let (m, second) = renew(tmp.path(), &human_ok, "joe", Some(Duration::hours(12)), at2).unwrap();
    assert!(m.expires_at - m.issued_at > MAX_TTL);
    assert_eq!(
        m.renewals,
        vec![
            Renewal {
                renewed_at: at,
                renewed_by: "joe".into(),
                previous_expires_at: before.expires_at,
                expires_at: at + Duration::hours(8),
                changes: Vec::new(),
            },
            Renewal {
                renewed_at: at2,
                renewed_by: "joe".into(),
                previous_expires_at: first.expires_at,
                expires_at: at2 + Duration::hours(12),
                changes: Vec::new(),
            },
        ]
    );
    assert_eq!(second, m.renewals[1]);
    let (valid, warnings) = on_disk(tmp.path(), at2 + Duration::hours(1));
    assert!(warnings.is_empty(), "{warnings:?}");
    let state = state_at(&valid, at2 + Duration::hours(1));
    assert_eq!(state, MandateState::Active(m.clone()));

    let text = crate::mandate::status_report(&state, at2, None, false);
    assert!(text.contains("renewals:  2 (last by joe"), "{text}");
    let json: serde_json::Value =
        serde_json::from_str(&crate::mandate::status_report(&state, at2, None, true)).unwrap();
    assert_eq!(json["renewal_count"], 2);

    // The events.jsonl audit copy names old -> new expiry and the renewer.
    crate::mandate::emit_renewed(tmp.path(), &m, &second);
    let renewed: Vec<_> = crate::events::read_all(tmp.path())
        .into_iter()
        .filter_map(|e| match e.kind {
            crate::events::EventKind::MandateChanged {
                id,
                principal,
                expires_at,
                renewed_from,
                ..
            } => Some((id, principal, expires_at, renewed_from)),
            _ => None,
        })
        .collect();
    assert_eq!(
        renewed,
        vec![(
            m.id.clone(),
            "joe".to_string(),
            second.expires_at.to_rfc3339(),
            Some(first.expires_at.to_rfc3339()),
        )]
    );
}

// trace:STORY-B6B1278890774EF993D2EBC327862470-166.aca17345 | ai:claude
#[test]
fn a_status_with_no_renewals_says_zero() {
    let tmp = tempfile::tempdir().unwrap();
    let m = started(tmp.path());
    let text = crate::mandate::status_report(&MandateState::Active(m), t0(), None, false);
    assert!(text.contains("renewals:  0"), "{text}");
}

#[test]
fn a_record_whose_lineage_does_not_add_up_is_ignored() {
    let tmp = tempfile::tempdir().unwrap();
    started(tmp.path());
    let (mut m, _) = renew(
        tmp.path(),
        &human_ok,
        "joe",
        None,
        t0() + Duration::hours(7),
    )
    .unwrap();
    // Forged: an expiry pushed past what the lineage records.
    m.expires_at += Duration::hours(4);
    write_private(
        &tmp.path().join(format!("{}.json", m.id)),
        &serde_json::to_vec_pretty(&m).unwrap(),
    )
    .unwrap();
    let (valid, warnings) = on_disk(tmp.path(), t0() + Duration::hours(8));
    assert!(valid.is_empty());
    assert!(warnings[0].contains("renewal lineage"), "{warnings:?}");
}

// trace:STORY-B6B1278890774EF993D2EBC327862470-166 | ai:claude
#[test]
fn a_record_renewed_after_it_expired_is_ignored() {
    let tmp = tempfile::tempdir().unwrap();
    let before = started(tmp.path());
    // Forged: a coherent-looking renewal written after the mandate expired,
    // which `extend` can never produce.
    let late = before.expires_at + Duration::hours(1);
    let mut m = before.clone();
    m.renewals.push(Renewal {
        renewed_at: late,
        renewed_by: "joe".into(),
        previous_expires_at: before.expires_at,
        expires_at: late + Duration::hours(8),
        changes: Vec::new(),
    });
    m.expires_at = late + Duration::hours(8);
    write_private(
        &tmp.path().join(format!("{}.json", m.id)),
        &serde_json::to_vec_pretty(&m).unwrap(),
    )
    .unwrap();
    let (valid, warnings) = on_disk(tmp.path(), late + Duration::hours(1));
    assert!(valid.is_empty());
    assert!(warnings[0].contains("already-expired"), "{warnings:?}");
}

#[test]
fn a_stop_after_a_renewal_still_wins() {
    let tmp = tempfile::tempdir().unwrap();
    started(tmp.path());
    let at = t0() + Duration::hours(7);
    renew(tmp.path(), &human_ok, "joe", None, at).unwrap();
    stop(tmp.path(), &human_ok, "joe", at + Duration::minutes(5)).unwrap();
    let later = at + Duration::hours(1);
    let (valid, _) = on_disk(tmp.path(), later);
    assert!(matches!(state_at(&valid, later), MandateState::Stopped(_)));
}

// ── AC5: grants derived from the mandate survive the renewal ──────────────

// trace:STORY-B6B1278890774EF993D2EBC327862470-166.ac446b4b | ai:claude
// trace:STORY-b6b1278890774ef993d2ebc327862470-342.ac3d0b19 | ai:claude
#[test]
fn grants_naming_the_mandate_stay_valid_across_the_renewal() {
    let tmp = tempfile::tempdir().unwrap();
    let m = started(tmp.path());
    // A grant derived from the mandate (a dispatch request, the drive tick)
    // carries its id and re-checks that exact id before acting.
    let grant_mandate_id = m.id.clone();
    let past_old_expiry = m.expires_at + Duration::hours(1);
    assert_eq!(
        recheck(tmp.path(), &grant_mandate_id, "joe", past_old_expiry),
        Err(MandateRefusal::Expired {
            id: grant_mandate_id.clone()
        })
    );

    renew(
        tmp.path(),
        &human_ok,
        "joe",
        None,
        m.expires_at - Duration::hours(1),
    )
    .unwrap();
    let still = recheck(tmp.path(), &grant_mandate_id, "joe", past_old_expiry).unwrap();
    assert_eq!(still.id, grant_mandate_id);
    assert!(still.covers(Scope::Dispatch));
    assert!(still.covers(Scope::ShipHeld));
}

// trace:STORY-2346 | ai:codex
// trace:STORY-b6b1278890774ef993d2ebc327862470-342.ac425dbf | ai:claude
#[test]
fn expiry_warning_crosses_at_one_hour_and_clears_on_renewal() {
    let tmp = tempfile::tempdir().unwrap();
    let m = started(tmp.path());
    let state = MandateState::Active(m.clone());
    let boundary = m.expires_at - Duration::hours(1);
    assert!(crate::mandate::expiry_warning(&state, boundary - Duration::seconds(1)).is_none());
    assert_eq!(
        crate::mandate::expiry_warning(&state, boundary).unwrap(),
        "MANDATE expires in 60m, run: aida mandate renew"
    );
    assert!(crate::mandate::status_line(&state, boundary, "ship")
        .unwrap()
        .contains("MANDATE expires in 60m"));
    assert_eq!(
        crate::mandate::statusline_segment(&state, boundary).unwrap(),
        "MANDATE expires in 60m, run: aida mandate renew"
    );
    assert!(crate::mandate::expiry_warning(&state, m.expires_at).is_none());
    let (renewed, _) = renew(tmp.path(), &human_ok, "joe", None, boundary).unwrap();
    assert!(crate::mandate::expiry_warning(&MandateState::Active(renewed), boundary).is_none());
}

// trace:STORY-2346 | ai:codex
// trace:STORY-b6b1278890774ef993d2ebc327862470-342.ace68c46 | ai:claude
#[test]
fn expired_revival_requires_human_and_preserves_explicit_ttl() {
    let tmp = tempfile::tempdir().unwrap();
    let original = started(tmp.path());
    let now = original.expires_at + Duration::hours(2);
    assert!(renew(tmp.path(), &no_tty, "joe", None, now).is_err());
    assert!(renew(tmp.path(), &human_ok, "other", None, now).is_err());
    let (revived, _) = renew(
        tmp.path(),
        &human_ok,
        "joe",
        Some(Duration::minutes(90)),
        now,
    )
    .unwrap();
    assert_eq!(revived.expires_at, now + Duration::minutes(90));
    assert_eq!(on_disk(tmp.path(), now).0.len(), 2);
}

// trace:STORY-2346 | ai:codex
// trace:STORY-b6b1278890774ef993d2ebc327862470-342.ac425dbf | ai:claude
#[test]
fn expiry_due_job_is_human_action_for_advisor_and_operator_only() {
    let tmp = tempfile::tempdir().unwrap();
    let m = started(tmp.path());
    let at = m.expires_at - Duration::minutes(50);
    let state = MandateState::Active(m.clone());
    for seat in [None, Some("advisor"), Some("operator")] {
        let job = crate::maintenance_schedule::mandate_renewal_job(&state, at, seat).unwrap();
        assert!(
            job.command.is_none(),
            "renew must never be run as a scheduled command"
        );
        assert!(job.prompt.unwrap().contains("aida mandate renew"));
    }
    assert!(
        crate::maintenance_schedule::mandate_renewal_job(&state, at, Some("implementer")).is_none()
    );
    assert!(crate::maintenance_schedule::mandate_renewal_job(
        &state,
        m.expires_at,
        Some("advisor")
    )
    .is_none());
    assert!(crate::maintenance_schedule::mandate_renewal_job(
        &MandateState::Stopped(m),
        at,
        Some("advisor")
    )
    .is_none());
}

// trace:STORY-2346 | ai:codex
// trace:STORY-b6b1278890774ef993d2ebc327862470-342.ac425dbf | ai:claude
#[test]
fn expiry_mail_retries_failed_delivery_and_deduplicates_each_expiry() {
    // Recipient resolution must not inherit a sibling session environment.
    // trace:BUG-2623 TASK-4015 | ai:codex
    if crate::test_env::run_path_isolated_test() {
        return;
    }
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().join("mandates");
    let root = tmp.path().join("project");
    let registry = root.join(".aida-store/registry");
    std::fs::create_dir_all(&registry).unwrap();
    std::fs::write(registry.join("team.toml"), "[members]\njoe = ['advisor']\n").unwrap();
    let m = started(&dir);
    let state = MandateState::Active(m.clone());
    let now = m.expires_at - Duration::minutes(50);
    // Make writes fail. No delivery marker may be recorded.
    std::fs::create_dir_all(root.join(".aida")).unwrap();
    std::fs::write(root.join(".aida/mailbox"), "blocked").unwrap();
    crate::mandate::notify_expiry(&dir, &root, &state, now);
    assert!(!dir.join(".seen").exists());
    std::fs::remove_file(root.join(".aida/mailbox")).unwrap();
    crate::mandate::notify_expiry(&dir, &root, &state, now);
    let messages = aida_core::mailbox::read_local_messages(&root).unwrap();
    assert_eq!(messages.len(), 2, "{messages:?}");
    assert!(messages
        .iter()
        .all(|message| message.timestamp == now.timestamp_millis()));
    assert!(messages
        .iter()
        .any(|m| m.to == aida_core::mailbox::Recipient::Agent("joe".into())));
    assert!(messages
        .iter()
        .any(|m| m.to == aida_core::mailbox::Recipient::Agent("advisor".into())));
    crate::mandate::notify_expiry(&dir, &root, &state, now + Duration::minutes(1));
    assert_eq!(
        aida_core::mailbox::read_local_messages(&root).unwrap(),
        messages
    );
    let (renewed, _) = renew(&dir, &human_ok, "joe", None, now).unwrap();
    crate::mandate::notify_expiry(&dir, &root, &MandateState::Active(renewed.clone()), now);
    assert_eq!(
        aida_core::mailbox::read_local_messages(&root)
            .unwrap()
            .len(),
        2
    );
    crate::mandate::notify_expiry(
        &dir,
        &root,
        &MandateState::Active(renewed.clone()),
        renewed.expires_at - Duration::minutes(50),
    );
    assert_eq!(
        aida_core::mailbox::read_local_messages(&root)
            .unwrap()
            .len(),
        4
    );
}

// trace:STORY-b6b1278890774ef993d2ebc327862470-342.ace68c46 | ai:claude
#[test]
fn revival_prints_the_old_id_and_links_the_audit_event_to_it() {
    let tmp = tempfile::tempdir().unwrap();
    let original = started(tmp.path());
    let late = original.expires_at + Duration::hours(1);
    let (revived, receipt, old_id) =
        renew_reporting_revival(tmp.path(), &human_ok, "joe", None, late).unwrap();
    assert_eq!(old_id.as_deref(), Some(original.id.as_str()));
    let text = crate::mandate::revived_message(&original.id, &revived, &receipt);
    assert!(
        text.starts_with(&format!(
            "Revived mandate {} (expired {}) as {} (",
            original.id,
            original.expires_at.to_rfc3339(),
            revived.id
        )),
        "{text}"
    );
    assert!(
        text.contains(&format!("active until {}", revived.expires_at.to_rfc3339())),
        "{text}"
    );

    crate::mandate::emit_revived(tmp.path(), &revived, &original.id, &receipt);
    let events: Vec<_> = crate::events::read_all(tmp.path())
        .into_iter()
        .filter_map(|e| match e.kind {
            crate::events::EventKind::MandateChanged {
                id,
                active,
                renewed_from,
                ..
            } => Some((id, active, renewed_from)),
            _ => None,
        })
        .collect();
    assert_eq!(
        events,
        vec![(revived.id.clone(), true, Some(original.id.clone()))]
    );

    // An in-place renewal reports no revival.
    let (_, _, none) = renew_reporting_revival(
        tmp.path(),
        &human_ok,
        "joe",
        None,
        late + Duration::hours(1),
    )
    .unwrap();
    assert_eq!(none, None);
}

// trace:STORY-b6b1278890774ef993d2ebc327862470-342.ac425dbf | ai:claude
#[test]
fn expiry_mail_caches_an_unresolvable_recipient_briefly() {
    // Recipient resolution must not inherit a sibling session environment.
    // trace:BUG-2623 | ai:codex
    if crate::test_env::run_path_isolated_test() {
        return;
    }
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().join("mandates");
    let root = tmp.path().join("project");
    let registry = root.join(".aida-store/registry");
    std::fs::create_dir_all(&registry).unwrap();
    // The principal is not in the registry: `person:joe` cannot resolve.
    std::fs::write(registry.join("team.toml"), "[members]\nann = ['advisor']\n").unwrap();
    let m = started(&dir);
    let state = MandateState::Active(m.clone());
    let now = m.expires_at - Duration::minutes(50);
    crate::mandate::notify_expiry(&dir, &root, &state, now);
    let seen = dir.join(".seen");
    let prefix = format!("mandate-expiry-{}-{}", m.id, m.expires_at.timestamp());
    let miss = seen.join(format!("{prefix}-0.miss"));
    assert!(miss.exists(), "the miss is cached");
    assert!(
        seen.join(format!("{prefix}-1")).exists(),
        "the advisor was told"
    );
    // Within the window the miss is not retried (the marker is untouched).
    std::fs::write(&miss, now.timestamp().to_string()).unwrap();
    crate::mandate::notify_expiry(&dir, &root, &state, now + Duration::minutes(5));
    assert_eq!(
        std::fs::read_to_string(&miss).unwrap(),
        now.timestamp().to_string()
    );
    // After it, the recipient is retried (and misses again).
    let later = now + Duration::minutes(11);
    crate::mandate::notify_expiry(&dir, &root, &state, later);
    assert_eq!(
        std::fs::read_to_string(&miss).unwrap(),
        later.timestamp().to_string()
    );
}
