// trace:TASK-3816 | ai:codex
use super::*;

// trace:STORY-2828 | ai:codex
#[test]
fn story_2828_text_omits_only_old_or_revoked_grants() {
    use crate::gate::test_support::{AmbientGuard, HERMETIC_TEST_USER};
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let _env = AmbientGuard::hermetic_and(root, None, &[("AIDA_HOME", root.to_str())]);
    let ids: [String; 11] = std::array::from_fn(|_| {
        test_support::mint_grant_for(root, HERMETIC_TEST_USER, "advisor", &["advisor"])
    });
    let now = DateTime::parse_from_rfc3339("2026-01-02T12:00:00Z")
        .unwrap()
        .with_timezone(&Utc);
    for (index, id) in ids.iter().enumerate() {
        let mut grant = read_grant(id).unwrap();
        grant.expires_at = now + Duration::hours(1);
        match index {
            1 => grant.expires_at = now - Duration::hours(1),
            2 => grant.expires_at = now - Duration::hours(25),
            3 => grant.revoked_at = Some(now),
            4 => grant.parent_grant_id = Some(ids[3].clone()),
            5 => grant.parent_grant_id = Some(Uuid::new_v4().to_string()),
            6 => {
                grant.revoked_at = Some(now);
                grant.parent_grant_id = Some(Uuid::new_v4().to_string());
            }
            7 => grant.parent_grant_id = Some(ids[6].clone()),
            8 => grant.expires_at = now - Duration::hours(24),
            9 => grant.parent_grant_id = Some(ids[8].clone()),
            10 => grant.parent_grant_id = Some(ids[4].clone()),
            _ => (),
        }
        grant.issued_at = grant.expires_at - Duration::hours(2);
        write_grant(&grant).unwrap();
    }
    for offset in [0, 1] {
        let at = now + Duration::seconds(offset);
        let report = grant_inventory(root, root, Some(HERMETIC_TEST_USER), at);
        let text = report.text();
        // trace:STORY-4456 | ai:claude — the text groups; which grants it covers is the report's.
        let shown = |id: &String| {
            report
                .grants
                .iter()
                .any(|g| &g.id == id && !g.omit_from_text)
        };
        let listed: Vec<_> = ids
            .iter()
            .enumerate()
            .filter_map(|(index, id)| shown(id).then_some(index))
            .collect();
        let expected = if offset == 0 {
            &[0, 1, 5, 6, 7, 8, 9][..]
        } else {
            &[0, 1, 5, 6, 7]
        };
        assert_eq!(listed, expected);
        let in_text = report.grants.iter().filter(|g| !g.omit_from_text);
        let valid = in_text.clone().filter(|g| g.valid).count();
        let refused = in_text.count() - valid;
        assert!(text.contains(&format!(": {valid} valid")), "{text}");
        assert!(text.contains(&format!("; {refused} refused: ")), "{text}");
        assert!(ids.iter().all(|id| !text.contains(id.as_str())), "{text}");
        let omitted = ids.len() - expected.len();
        assert!(text.contains(&format!(
            "Omitted {omitted} from text. See all with `aida mandate status --json --all`."
        )));
        let json = serde_json::to_value(&report).unwrap();
        let rows = json["grants"].as_array().unwrap();
        assert_eq!(rows.len(), ids.len());
        assert!(rows.iter().all(|row| row.get("omit_from_text").is_none()));
        assert!(ids
            .iter()
            .all(|id| rows.iter().any(|row| row["id"] == id.as_str())));
        // The JSON leaves out the same grants, never a valid one, keeps the
        // order and every diagnostic. trace:STORY-4458 | ai:claude
        let mut report = report;
        let marked = report.grants.iter().position(|g| g.omit_from_text).unwrap();
        report.grants[marked].valid = true;
        let keep = |g: &InventoryGrant| (g.valid || !g.omit_from_text).then(|| g.id.clone());
        let kept: Vec<_> = report.grants.iter().filter_map(keep).collect();
        assert!(
            kept.contains(&ids[5]),
            "a refused grant with an unknown parent stays"
        );
        let diagnostics = report.diagnostics.clone();
        assert_eq!(report.drop_older(), omitted - 1);
        let after: Vec<_> = report.grants.iter().map(|g| g.id.clone()).collect();
        assert_eq!(after, kept);
        assert_eq!(report.diagnostics, diagnostics);
    }
}

#[test]
fn task_3816_inventory_chain_rejections_order_and_parity() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let mut env = crate::gate::test_support::AmbientGuard::hermetic_and(
        root,
        Some("advisor"),
        &[("AIDA_USER", Some("delegated-reader"))],
    );
    env.set_key("AIDA_HOME", root.join("home"));
    let principal = crate::gate::test_support::HERMETIC_TEST_USER;
    let reader_id = test_support::mint_grant_for(root, principal, "advisor", &["reviewer"]);
    env.set_key(GRANT_ENV, &reader_id);
    let mut reader = read_grant(&reader_id).unwrap();
    reader.expires_at = Utc::now() - Duration::seconds(1);
    write_grant(&reader).unwrap();
    let parent = test_support::mint_grant_for(root, principal, "advisor", &["reviewer"]);
    let foreign = test_support::mint_grant_for(root, "another-operator", "advisor", &[]);
    let inline = test_support::mint_grant_for(root, principal, "advisor", &["reviewer"]);
    let mut inline_record = read_grant(&inline).unwrap();
    inline_record.origin = Some(INLINE_ORIGIN.into());
    write_grant(&inline_record).unwrap();
    let inline_child = test_support::mint_grant_for(root, principal, "reviewer", &[]);
    let mut inline_child_record = read_grant(&inline_child).unwrap();
    inline_child_record.parent_grant_id = Some(inline.clone());
    inline_child_record.expires_at = inline_record.expires_at;
    write_grant(&inline_child_record).unwrap();
    std::fs::write(
        root.join(".aida/config.toml"),
        "store_path = \".aida-store\"\n[seat]\nmax_grant_hours = 12\n",
    )
    .unwrap();
    let now = Utc::now();
    let mut ids = Vec::new();
    for case in 0..4 {
        let id = test_support::mint_grant_for(root, principal, "reviewer", &[]);
        let mut g = read_grant(&id).unwrap();
        g.parent_grant_id = Some(parent.clone());
        g.expires_at = now + Duration::minutes(case + 1);
        match case {
            1 => g.parent_grant_id = Some(Uuid::new_v4().to_string()),
            2 => g.revoked_at = Some(now),
            3 => g.expires_at = now - Duration::seconds(1),
            _ => (),
        }
        write_grant(&g).unwrap();
        ids.push(id);
    }
    let before = std::fs::read(grant_path(&ids[0]).unwrap()).unwrap();
    let report = grant_inventory(root, root, Some(principal), now);
    assert!(!report
        .grants
        .iter()
        .any(|g| g.id == foreign || g.id == inline || g.id == inline_child));
    assert!(report
        .grants
        .iter()
        .all(|g| g.effective_cap_hours == 12 && g.config_origin.contains("project")));
    let find = |id: &str| report.grants.iter().find(|g| g.id == id).unwrap();
    assert!(find(&ids[0]).valid);
    assert!(find(&ids[1])
        .rejection
        .as_deref()
        .unwrap()
        .contains("delegated from"));
    assert!(find(&ids[2])
        .rejection
        .as_deref()
        .unwrap()
        .contains("revoked"));
    assert!(find(&ids[3])
        .rejection
        .as_deref()
        .unwrap()
        .contains("expired"));
    assert!(report
        .grants
        .windows(2)
        .all(|w| w[0].expires_at <= w[1].expires_at));
    let json = serde_json::to_value(&report).unwrap();
    let text = report.text();
    for (g, j) in report.grants.iter().zip(json["grants"].as_array().unwrap()) {
        assert_eq!(j["id"], g.id);
        assert_eq!(j["role"], g.role);
        assert_eq!(j["subject"], g.subject);
        assert_eq!(j["valid"], g.valid);
        assert_eq!(j["effective_cap_hours"], g.effective_cap_hours);
        assert_eq!(j["holders"], serde_json::json!(g.holders));
        assert_eq!(j["parent"], serde_json::json!(g.parent));
        assert_eq!(j["rejection"], serde_json::json!(g.rejection));
    }
    // trace:STORY-4456 | ai:claude — per-grant facts are the JSON's (above).
    for g in report.grants.iter().filter(|g| g.id != ids[2]) {
        assert!(text.contains(&format!("role={} holder={}:", g.role, g.subject)));
        if let Some(reason) = &g.rejection {
            assert!(text.contains(reason));
        }
    }
    assert_eq!(before, std::fs::read(grant_path(&ids[0]).unwrap()).unwrap());
    let mut parent_record = read_grant(&parent).unwrap();
    parent_record.revoked_at = Some(now);
    write_grant(&parent_record).unwrap();
    let report = grant_inventory(root, root, Some(principal), now);
    let child = report.grants.iter().find(|g| g.id == ids[0]).unwrap();
    assert!(!child.valid);
    assert!(child.rejection.as_deref().unwrap().contains("revoked"));
    parent_record.revoked_at = None;
    parent_record.expires_at = now;
    write_grant(&parent_record).unwrap();
    let report = grant_inventory(root, root, Some(principal), now);
    let child = report.grants.iter().find(|g| g.id == ids[0]).unwrap();
    assert!(!child.valid);
    assert!(child.rejection.as_deref().unwrap().contains("expired"));
}

/// The same pid integer bound in the host and in a sandbox's pid namespace
/// names two unrelated processes: the inventory's JSON must keep them distinct
/// instead of collapsing them into one bare host pid.
// trace:TASK-3816 | ai:claude
#[test]
fn task_3816_inventory_holders_keep_pid_namespace() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let _env = crate::gate::test_support::AmbientGuard::hermetic_and(
        root,
        None,
        &[("AIDA_HOME", root.to_str())],
    );
    let principal = crate::gate::test_support::HERMETIC_TEST_USER;
    let id = test_support::mint_grant_for(root, principal, "reviewer", &[]);
    let mut g = read_grant(&id).unwrap();
    g.binding = vec![
        "proc:1@111".into(),
        "proc:1@pidns-4026532999/222".into(),
        "sid:1@pidns-4026532999/222".into(),
    ];
    write_grant(&g).unwrap();
    let report = grant_inventory(root, root, Some(principal), Utc::now());
    let row = report.grants.iter().find(|g| g.id == id).unwrap();
    assert_eq!(
        row.holders,
        vec![
            InventoryHolder {
                pid: 1,
                pid_ns: None
            },
            InventoryHolder {
                pid: 1,
                pid_ns: Some("4026532999".into())
            },
        ]
    );
    let json = serde_json::to_value(&report).unwrap();
    let rows = json["grants"].as_array().unwrap();
    let j = rows.iter().find(|j| j["id"] == id.as_str()).unwrap();
    assert_eq!(j["holders"][0]["pid_ns"], serde_json::Value::Null);
    assert_eq!(j["holders"][1]["pid_ns"], "4026532999");
    // trace:STORY-4456 | ai:claude — holders are listed in the JSON only.
    assert!(report.text().contains("role=reviewer holder="));
}

// STORY-4456 slice 2: one line per role and holder, refusals counted per
// distinct reason, and the JSON form unchanged. trace:STORY-4456 | ai:claude
#[test]
fn story_4456_text_groups_grants_by_role_and_holder() {
    let at = |h: i64| {
        DateTime::parse_from_rfc3339("2026-01-02T12:00:00Z")
            .unwrap()
            .with_timezone(&Utc)
            + Duration::hours(h)
    };
    let grant =
        |id: &str, role: &str, subject: &str, h: i64, rejection: Option<&str>| InventoryGrant {
            id: id.into(),
            role: role.into(),
            subject: subject.into(),
            parent: None,
            holders: vec![InventoryHolder {
                pid: 7,
                pid_ns: None,
            }],
            expires_at: at(h),
            effective_cap_hours: 24,
            config_origin: "default".into(),
            valid: rejection.is_none(),
            rejection: rejection.map(Into::into),
            omit_from_text: false,
        };
    // trace:STORY-4456 | ai:codex
    // Neither holder-first nor first-seen order matches the expected output.
    let mut report = GrantInventory {
        grants: vec![
            grant("g7", "reviewer", "rev-b", 7, Some("it expired")),
            grant("g1", "reviewer", "rev-a", 1, None),
            grant("g2", "reviewer", "rev-a", 3, None),
            grant("g3", "reviewer", "rev-a", 0, Some("it expired")),
            grant("g4", "reviewer", "rev-a", 4, Some("it expired")),
            grant("g5", "reviewer", "rev-a", 5, Some("it was revoked")),
            grant("g6", "advisor", "seat-z", 6, None),
            InventoryGrant {
                omit_from_text: true,
                ..grant("g8", "advisor", "omitted-seat", -25, Some("it expired"))
            },
        ],
        diagnostics: vec![],
    };
    let first = at(1).to_rfc3339();
    assert_eq!(
        report.text(),
        format!(
            "Session grants by role and holder (read-only):\n  role=advisor holder=seat-z: 1 valid, earliest expiry {}\n  role=reviewer holder=rev-a: 2 valid, earliest expiry {first}; 3 refused: 2 it expired; 1 it was revoked\n  role=reviewer holder=rev-b: 0 valid; 1 refused: 1 it expired\n  Omitted 1 from text. See all with `aida mandate status --json --all`.\n  Each grant, with its id, holders and cap: `aida mandate status --json`.\n",
            at(6).to_rfc3339()
        )
    );
    let json = serde_json::to_string(&report.grants[1]).unwrap();
    assert_eq!(
        json,
        format!(
            r#"{{"id":"g1","role":"reviewer","subject":"rev-a","parent":null,"holders":[{{"pid":7,"pid_ns":null}}],"expires_at":"{}","effective_cap_hours":24,"config_origin":"default","valid":true,"rejection":null}}"#,
            serde_json::to_value(at(1)).unwrap().as_str().unwrap()
        )
    );

    report.grants.retain(|grant| grant.omit_from_text);
    assert_eq!(
        report.text(),
        "Session grants by role and holder (read-only):\n  Omitted 1 from text. See all with `aida mandate status --json --all`.\n"
    );
    assert_eq!(
        serde_json::to_value(&report).unwrap()["grants"][0]["id"],
        "g8"
    );
}

// trace:BUG-3035 | ai:codex
mod bug_3035 {
    use super::*;
    use crate::gate::test_support::{AmbientGuard, HERMETIC_TEST_USER as USER};

    fn id(n: u128) -> String {
        Uuid::from_u128(n).to_string()
    }

    #[test]
    fn mixed_report() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let _env = AmbientGuard::hermetic_and(root, None, &[("AIDA_HOME", root.to_str())]);
        let seed = test_support::mint_grant_for(root, USER, "advisor", &["advisor"]);
        let mut grant = read_grant(&seed).unwrap();
        std::fs::remove_file(grant_path(&seed).unwrap()).unwrap();
        let now = DateTime::parse_from_rfc3339("2026-01-02T12:00:00Z")
            .unwrap()
            .with_timezone(&Utc);
        grant.issued_at = now - Duration::hours(2);
        grant.expires_at = now + Duration::hours(1);
        grant.binding = vec!["proc:7@111".into()];
        for n in 1..=9 {
            let mut g = grant.clone();
            g.id = id(n);
            match n {
                2 => g.expires_at = now - Duration::hours(1),
                3 => g.revoked_at = Some(now),
                4 => g.principal = "foreign".into(),
                5 => g.parent_grant_id = Some(id(6)),
                6 => g.parent_grant_id = Some(id(5)),
                7 => g.parent_grant_id = Some(id(99)),
                8 => g.origin = Some(INLINE_ORIGIN.into()),
                9 => g.parent_grant_id = Some(id(8)),
                _ => (),
            }
            write_grant(&g).unwrap();
        }
        std::fs::create_dir(grant_path(&id(10)).unwrap()).unwrap();
        std::fs::write(grant_path(&id(11)).unwrap(), "{").unwrap();
        std::fs::write(grant_dir().unwrap().join("bad.json"), "{}").unwrap();
        GRANT_READS.set(0);
        let report = grant_inventory(root, root, Some(USER), now);
        assert_eq!(GRANT_READS.get(), 13);
        assert_eq!(
            report.text(),
            concat!(
                "Session grants by role and holder (read-only):\n",
                "  role=advisor holder=bug-1618-hermetic-test-user: 1 valid, earliest expiry 2026-01-02T13:00:00+00:00; 4 refused: 1 it expired at 2026-01-02T11:00Z; 3 the grant it was delegated from is invalid: no grant record exists for it on this machine\n",
                "  Omitted 1 from text. See all with `aida mandate status --json --all`.\n",
                "  Each grant, with its id, holders and cap: `aida mandate status --json`.\n",
                "  diagnostic: grant 00000000-0000-0000-0000-00000000000a: no grant record exists for it on this machine\n",
                "  diagnostic: grant 00000000-0000-0000-0000-00000000000b: its record is malformed\n",
                "  diagnostic: grant bad: the exported handle is not a grant id\n",
            )
        );
        let row = |n: u128, parent: Option<u128>, expiry: &str, reason: Option<&str>| {
            serde_json::json!({
                "id": id(n), "role": "advisor", "subject": "bug-1618-hermetic-test-user",
                "parent": parent.map(id), "holders": [{"pid": 7, "pid_ns": null}],
                "expires_at": expiry, "effective_cap_hours": 24,
                "config_origin": "the default; raise it with [seat] max_grant_hours in ~/.aida/config.toml, up to 168h",
                "valid": reason.is_none(), "rejection": reason
            })
        };
        let expiry = "2026-01-02T13:00:00Z";
        let broken = Some("the grant it was delegated from is invalid: no grant record exists for it on this machine");
        assert_eq!(
            serde_json::to_value(&report).unwrap(),
            serde_json::json!({
                "grants": [
                    row(2, None, "2026-01-02T11:00:00Z", Some("it expired at 2026-01-02T11:00Z")),
                    row(1, None, expiry, None),
                    row(3, None, expiry, Some("it was revoked at 2026-01-02T12:00Z")),
                    row(5, Some(6), expiry, broken),
                    row(6, Some(5), expiry, broken),
                    row(7, Some(99), expiry, broken)
                ],
                "diagnostics": [
                    "grant 00000000-0000-0000-0000-00000000000a: no grant record exists for it on this machine",
                    "grant 00000000-0000-0000-0000-00000000000b: its record is malformed",
                    "grant bad: the exported handle is not a grant id"
                ]
            })
        );
    }

    fn inventory_with_reads(root: &Path, expected: usize) -> GrantInventory {
        GRANT_READS.set(0);
        let report = operator_grant_inventory(root, root, Utc::now());
        assert_eq!(GRANT_READS.get(), expected);
        report
    }

    #[test]
    fn absent_and_empty() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let _env = AmbientGuard::hermetic_and(root, None, &[("AIDA_HOME", root.to_str())]);
        let dir = grant_dir().unwrap();
        assert!(!dir.exists());
        for _ in 0..2 {
            let report = inventory_with_reads(root, 0);
            assert!(report.grants.is_empty() && report.diagnostics.is_empty());
            std::fs::create_dir_all(&dir).unwrap();
        }
    }

    #[test]
    fn shared_parent_and_missing_parent() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let _env = AmbientGuard::hermetic_and(root, None, &[("AIDA_HOME", root.to_str())]);
        let parent = test_support::mint_grant_for(root, USER, "advisor", &["advisor"]);
        let mut child = read_grant(&parent).unwrap();
        child.parent_grant_id = Some(parent.clone());
        for n in 1..=1000 {
            child.id = id(n);
            write_grant(&child).unwrap();
            if n == 2 || n == 1000 {
                let report = inventory_with_reads(root, n as usize + 1);
                assert_eq!(report.grants.len(), n as usize + 1);
                assert!(report.grants.iter().all(|g| g.valid));
            }
        }
        std::fs::remove_file(grant_path(&parent).unwrap()).unwrap();
        let report = inventory_with_reads(root, 1001);
        assert_eq!(report.grants.len(), 1000);
        let reason = GrantRejection::Parent(Box::new(GrantRejection::Unreadable)).to_string();
        assert!(report
            .grants
            .iter()
            .all(|g| !g.valid && g.rejection.as_deref() == Some(&reason)));
    }

    #[test]
    fn chain_and_cycle() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let mut env =
            AmbientGuard::hermetic_and(root, Some("advisor"), &[("AIDA_HOME", root.to_str())]);
        let first = test_support::mint_grant_for(root, USER, "advisor", &["advisor"]);
        env.set_key(GRANT_ENV, &first);
        let mut grant = read_grant(&first).unwrap();
        for n in 1..=2 {
            grant.parent_grant_id = Some(grant.id);
            grant.id = id(n);
            write_grant(&grant).unwrap();
        }
        let report = inventory_with_reads(root, 3);
        assert_eq!(report.grants.len(), 3);
        assert!(report.grants.iter().all(|g| g.valid));
        test_support::rewrite_grant(&first, |g| g.parent_grant_id = Some(id(2)));
        let report = inventory_with_reads(root, 3);
        assert_eq!(report.grants.len(), 3);
        let reason = GrantRejection::Parent(Box::new(GrantRejection::Unreadable)).to_string();
        assert!(report
            .grants
            .iter()
            .all(|g| !g.valid && g.rejection.as_deref() == Some(&reason)));
    }

    #[test]
    fn grant_check_observes_revocation() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let mut env =
            AmbientGuard::hermetic_and(root, Some("advisor"), &[("AIDA_HOME", root.to_str())]);
        let id = test_support::mint_grant_for(root, USER, "advisor", &[]);
        env.set_key(GRANT_ENV, &id);
        assert!(matches!(grant_check(root), GrantCheck::Valid(_)));
        test_support::rewrite_grant(&id, |g| g.revoked_at = Some(Utc::now()));
        assert!(matches!(
            grant_check(root),
            GrantCheck::Rejected {
                reason: GrantRejection::Revoked { .. },
                ..
            }
        ));
    }
}
