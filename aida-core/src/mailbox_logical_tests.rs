//! STORY-1843 B1 conformance: one real common-Git repository with main,
//! sibling and pooled worktrees, a canonical store worktree and an unrelated
//! clone. No real mailboxes, recipients or vendors.
// trace:STORY-1843 | ai:claude
use super::*;
use std::process::Command;

fn git(cwd: &Path, args: &[&str]) {
    let out = Command::new("git")
        .current_dir(cwd)
        .args([
            "-c",
            "commit.gpgsign=false",
            "-c",
            "core.hooksPath=/dev/null",
            "-c",
            "maintenance.auto=false",
            "-c",
            "gc.auto=0",
        ])
        .args(args)
        .env("GIT_AUTHOR_NAME", "t")
        .env("GIT_AUTHOR_EMAIL", "t@t.t")
        .env("GIT_COMMITTER_NAME", "t")
        .env("GIT_COMMITTER_EMAIL", "t@t.t")
        .output()
        .unwrap();
    assert!(out.status.success(), "git {args:?}: {out:?}");
}

fn init(path: &Path) {
    std::fs::create_dir_all(path).unwrap();
    git(path, &["init", "-q", "-b", "main"]);
    std::fs::write(path.join("README.md"), "seed").unwrap();
    git(path, &["add", "-A"]);
    git(path, &["commit", "-qm", "seed"]);
}

struct Repo {
    _dir: tempfile::TempDir,
    main: PathBuf,
    sib_a: PathBuf,
    sib_b: PathBuf,
    pool0: PathBuf,
    store: PathBuf,
    clone: PathBuf,
}

/// main, two branch siblings, a detached pooled checkout with no
/// `.aida-store` alias, the store worktree at `main/.aida-store` on the
/// store branch, and an unrelated repository next to them.
fn repo() -> Repo {
    let dir = tempfile::tempdir().unwrap();
    let base = std::fs::canonicalize(dir.path()).unwrap();
    let main = base.join("main");
    init(&main);
    let sib_a = base.join("sib-a");
    let sib_b = base.join("sib-b");
    let pool0 = base.join("pool0");
    let store = main.join(".aida-store");
    git(
        &main,
        &["worktree", "add", "-q", "-b", "a", sib_a.to_str().unwrap()],
    );
    git(
        &main,
        &["worktree", "add", "-q", "-b", "b", sib_b.to_str().unwrap()],
    );
    git(
        &main,
        &["worktree", "add", "-q", "--detach", pool0.to_str().unwrap()],
    );
    git(&main, &["branch", "aida-store"]);
    git(
        &main,
        &[
            "worktree",
            "add",
            "-q",
            store.to_str().unwrap(),
            "aida-store",
        ],
    );
    // Sibling worktrees commonly alias the store; the canonical layer must
    // still be read once.
    std::os::unix::fs::symlink(&store, sib_a.join(".aida-store")).unwrap();
    let clone = base.join("unrelated");
    init(&clone);
    Repo {
        _dir: dir,
        main,
        sib_a,
        sib_b,
        pool0,
        store,
        clone,
    }
}

fn message(id: &str, thread: &str, to: &str, ts: i64) -> serde_json::Value {
    serde_json::json!({
        "id": id, "thread_id": thread, "from": "sender",
        "to": {"kind": "agent", "agent": to},
        "timestamp": ts, "body": format!("body of {id}"),
    })
}

fn put_in(dir: &Path, value: &serde_json::Value) {
    std::fs::create_dir_all(dir).unwrap();
    let id = value["id"].as_str().unwrap();
    std::fs::write(
        dir.join(format!("{id}.json")),
        serde_json::to_vec(value).unwrap(),
    )
    .unwrap();
}

fn put(root: &Path, value: &serde_json::Value) {
    put_in(&root.join(".aida/mailbox"), value);
}

fn put_canonical(store: &Path, value: &serde_json::Value) {
    put_in(&store.join("mailbox"), value);
}

fn advisor() -> ResolvedAudience {
    ResolvedAudience::from_identity_policy(vec![], vec![], vec!["advisor".into()]).unwrap()
}

fn snap(from: &Path, store: Option<&Path>, query: Query) -> LogicalSnapshot {
    let ctx = MailboxContext::resolve(from, store).unwrap();
    logical_snapshot(&ctx, &advisor(), &query, &ReadLimits::explicit_read())
}

fn ids(s: &LogicalSnapshot) -> Vec<&str> {
    s.records.iter().map(|r| r.message.id.as_str()).collect()
}

fn status_of<'a>(s: &'a LogicalSnapshot, root: &Path) -> &'a SourceStatus {
    &s.sources
        .iter()
        .find(|r| r.kind == SourceKind::Local(root.to_path_buf()))
        .unwrap_or_else(|| panic!("no source {root:?} in {:?}", s.sources))
        .status
}

fn tree_listing(root: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        for entry in std::fs::read_dir(&dir).unwrap() {
            let path = entry.unwrap().path();
            if path.file_name().is_some_and(|n| n == ".git") {
                continue;
            }
            if path.is_dir() && !path.is_symlink() {
                stack.push(path.clone());
            }
            out.push(path);
        }
    }
    out.sort();
    out
}

#[test]
fn story1843_logical_inbox_conformance_sibling_only_mail_is_found_everywhere() {
    let r = repo();
    put(&r.sib_a, &message("sibling-only", "t1", "advisor", 10));
    put_canonical(&r.store, &message("canonical-1", "t2", "advisor", 20));
    put(&r.clone, &message("other-repo", "t3", "advisor", 30));

    for from in [&r.main, &r.pool0, &r.sib_b] {
        let s = snap(from, Some(&r.store), Query::Inbox);
        assert_eq!(
            ids(&s),
            vec!["sibling-only", "canonical-1"],
            "from {from:?}"
        );
        assert!(s.complete(), "{:?}", s.sources);
        assert_eq!(s.caught_up(), Some(false));
        assert_eq!(s.retention, RetentionCoverage::Unestablished);
        let canonical: Vec<_> = s
            .sources
            .iter()
            .filter(|x| matches!(x.kind, SourceKind::Canonical(_)))
            .collect();
        assert_eq!(canonical.len(), 1, "canonical read exactly once");
        assert!(s
            .sources
            .iter()
            .all(|x| x.kind != SourceKind::Local(r.store.clone())));
        assert!(s
            .sources
            .iter()
            .all(|x| x.kind != SourceKind::Local(r.clone.clone())));
        assert_eq!(s.sources[0].kind, SourceKind::Local(from.to_path_buf()));
    }
}

#[test]
fn story1843_context_keeps_requested_checkout_and_refuses_foreign_store() {
    let r = repo();
    put(&r.pool0, &message("pool-local", "t", "advisor", 1));
    let ctx = MailboxContext::resolve(&r.pool0, Some(&r.store)).unwrap();
    assert_eq!(ctx.requested_checkout().path(), r.pool0);
    assert_eq!(
        ctx.canonical(),
        &CanonicalCoverage::Store(StoreRoot(r.store.clone()))
    );

    let foreign = MailboxContext::resolve(&r.pool0, Some(&r.clone)).unwrap();
    assert_eq!(
        foreign.canonical(),
        &CanonicalCoverage::Refused(SourceErrorCode::CommonGitMismatch)
    );
    let s = logical_snapshot(
        &foreign,
        &advisor(),
        &Query::Inbox,
        &ReadLimits::explicit_read(),
    );
    assert_eq!(ids(&s), vec!["pool-local"]);
    assert!(!s.complete());
    assert_eq!(s.caught_up(), None);

    // No store at all is ordinary, not an error.
    let none = snap(&r.pool0, None, Query::Inbox);
    assert!(none.complete());
    assert_eq!(none.canonical, CanonicalCoverage::NotConfigured);
    assert_eq!(
        MailboxContext::resolve(&r.main.join("README.md"), None).unwrap_err(),
        SourceErrorCode::NotAGitCheckout
    );
}

#[test]
fn story1843_reconcile_by_id_rank_canonical_preference_and_conflicts() {
    let r = repo();
    // A delete marker in a sibling suppresses the main replica.
    put(&r.main, &message("deleted", "t", "advisor", 1));
    let mut marker = message("deleted", "t", "advisor", 1);
    marker["deleted"] = true.into();
    put(&r.sib_a, &marker);
    // Identical replicas collapse to one record with both provenances.
    put(&r.main, &message("same", "t", "advisor", 2));
    put_canonical(&r.store, &message("same", "t", "advisor", 2));
    // Equal-rank divergent payload is a conflict.
    put(&r.main, &message("diverged", "t", "advisor", 3));
    let mut other = message("diverged", "t", "advisor", 3);
    other["body"] = "different".into();
    put(&r.sib_b, &other);
    // Audience disagreement is a conflict whatever the rank.
    put(&r.main, &message("moved", "t", "advisor", 4));
    let mut moved = message("moved", "t", "someone", 4);
    moved["archived"] = true.into();
    put(&r.sib_b, &moved);

    let s = snap(&r.main, Some(&r.store), Query::Inbox);
    assert_eq!(ids(&s), vec!["same"]);
    let same = &s.records[0];
    assert_eq!(same.provenance.len(), 2);
    assert_eq!(
        same.provenance[0].fingerprint,
        same.provenance[1].fingerprint
    );
    assert_eq!(s.conflicts, vec!["diverged", "moved"]);
    assert!(!s.complete());
    assert_eq!(s.caught_up(), None);
    let exact = snap(&r.main, Some(&r.store), Query::ExactId("diverged".into()));
    assert!(exact.records.is_empty());
    assert_eq!(exact.exact_found, Some(true));
}

#[test]
fn story1843_read_evidence_is_id_scoped_and_watermarks_stay_legacy() {
    let r = repo();
    put(&r.main, &message("replicated", "t", "advisor", 10));
    put(&r.sib_a, &message("replicated", "t", "advisor", 10));
    put(&r.sib_a, &message("private-unseen", "t", "advisor", 5));
    put_canonical(&r.store, &message("canonical-late", "t", "advisor", 5));
    // Arrived in main after its watermark was set, with an older timestamp.
    put(&r.main, &message("late-local", "late", "advisor", 7));
    let read = r.main.join(".aida/mailbox/.read");
    std::fs::create_dir_all(&read).unwrap();
    std::fs::write(read.join("advisor.txt"), "100").unwrap();
    let before = tree_listing(r.main.parent().unwrap());

    let s = snap(&r.main, Some(&r.store), Query::Inbox);
    let evidence: BTreeMap<_, _> = s
        .records
        .iter()
        .map(|x| (x.message.id.as_str(), &x.read))
        .collect();
    let main_source = ReadEvidence::LegacyWatermark {
        source: 0,
        key: "advisor".into(),
    };
    assert_eq!(evidence["replicated"], &main_source);
    assert_eq!(
        evidence["late-local"], &main_source,
        "legacy, never Acknowledged"
    );
    assert_eq!(evidence["private-unseen"], &ReadEvidence::Unread);
    assert_eq!(evidence["canonical-late"], &ReadEvidence::Unread);
    // Existing inbox order: timestamp, then ID.
    assert_eq!(s.unread_ids(), vec!["canonical-late", "private-unseen"]);
    assert_eq!(s.legacy_watermark_ids(), vec!["late-local", "replicated"]);
    assert_eq!(s.caught_up(), Some(false));
    // A legacy watermark alone is unread-compatible: the late, old-timestamp
    // arrival keeps the view from being caught up even with nothing Unread.
    let late = snap(&r.main, Some(&r.store), Query::Thread("late".into()));
    assert_eq!(ids(&late), vec!["late-local"]);
    assert!(late.unread_ids().is_empty());
    // ...and says why: the record is legacy, neither unread nor acknowledged.
    assert_eq!(late.legacy_watermark_ids(), vec!["late-local"]);
    assert!(late.complete());
    assert_eq!(late.caught_up(), Some(false));
    assert_eq!(
        before,
        tree_listing(r.main.parent().unwrap()),
        "snapshot wrote nothing"
    );

    // An explicit per-ID receipt in any local source acknowledges that ID.
    let receipts = r.sib_a.join(".aida/mailbox/.read-receipts/advisor");
    std::fs::create_dir_all(&receipts).unwrap();
    std::fs::write(receipts.join("private-unseen.txt"), "120").unwrap();
    let s = snap(&r.main, Some(&r.store), Query::Inbox);
    let unseen = s
        .records
        .iter()
        .find(|x| x.message.id == "private-unseen")
        .unwrap();
    let sib_a = s
        .sources
        .iter()
        .position(|x| x.kind == SourceKind::Local(r.sib_a.clone()))
        .unwrap();
    assert_eq!(
        unseen.read,
        ReadEvidence::Acknowledged {
            origin: AckOrigin::Source(sib_a),
            key: "advisor".into(),
            at: 120
        }
    );
    // Explicit receipts for every visible ID are what make a view caught up.
    let receipts_main = r.main.join(".aida/mailbox/.read-receipts/advisor");
    std::fs::create_dir_all(&receipts_main).unwrap();
    std::fs::write(receipts_main.join("late-local.txt"), "130").unwrap();
    let late = snap(&r.main, Some(&r.store), Query::Thread("late".into()));
    assert_eq!(late.caught_up(), Some(true));

    // A corrupt receipt is an incomplete source, not "unread" or "read".
    std::fs::write(receipts.join("private-unseen.txt"), "garbage").unwrap();
    let s = snap(&r.main, Some(&r.store), Query::Inbox);
    assert_eq!(
        status_of(&s, &r.sib_a),
        &SourceStatus::Error(SourceErrorCode::CorruptReceipt)
    );
    assert_eq!(s.caught_up(), None);
}

#[test]
fn story1843_unsafe_or_partial_sources_are_typed_incomplete() {
    let cases: [(&str, SourceErrorCode); 5] = [
        ("symlink-dir", SourceErrorCode::UnsafeEntry),
        ("symlink-file", SourceErrorCode::UnsafeEntry),
        ("hardlink", SourceErrorCode::UnsafeEntry),
        ("fifo", SourceErrorCode::UnsafeEntry),
        ("corrupt", SourceErrorCode::CorruptMessage),
    ];
    for (case, code) in cases {
        let r = repo();
        put(&r.main, &message("main-ok", "t", "advisor", 1));
        let mail = r.sib_a.join(".aida/mailbox");
        let outside = r.sib_a.join("outside");
        std::fs::create_dir_all(r.sib_a.join(".aida")).unwrap();
        match case {
            "symlink-dir" => {
                put_in(&outside, &message("hidden", "t", "advisor", 2));
                std::os::unix::fs::symlink(&outside, &mail).unwrap();
            }
            "symlink-file" => {
                std::fs::create_dir_all(&mail).unwrap();
                std::fs::write(&outside, "{}").unwrap();
                std::os::unix::fs::symlink(&outside, mail.join("x.json")).unwrap();
            }
            "hardlink" => {
                std::fs::create_dir_all(&mail).unwrap();
                std::fs::write(&outside, "{}").unwrap();
                std::fs::hard_link(&outside, mail.join("x.json")).unwrap();
            }
            "fifo" => {
                std::fs::create_dir_all(&mail).unwrap();
                let c = CString::new(mail.join("x.json").as_os_str().as_bytes()).unwrap();
                assert_eq!(unsafe { libc::mkfifo(c.as_ptr(), 0o600) }, 0);
            }
            _ => {
                std::fs::create_dir_all(&mail).unwrap();
                std::fs::write(mail.join("x.json"), "not json").unwrap();
            }
        }
        let started = Instant::now();
        let s = snap(&r.main, Some(&r.store), Query::Inbox);
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "{case} must not block"
        );
        assert_eq!(
            status_of(&s, &r.sib_a),
            &SourceStatus::Error(code),
            "{case}"
        );
        // Healthy-source mail is still served from the partial view, except
        // when the failed source's `.deliveries/` itself cannot be read (a
        // symlinked mailbox is never followed): it may hold the sidecar of
        // any role message, so sidecar-less role mail fails closed
        // (STORY-1843 D1 ruling F2).
        let served: &[&str] = if case == "symlink-dir" {
            &[]
        } else {
            &["main-ok"]
        };
        assert_eq!(ids(&s), served, "{case}");
        assert!(!s.complete(), "{case}");
        assert_eq!(s.caught_up(), None, "{case}");
        let missing = snap(&r.main, Some(&r.store), Query::ExactId("hidden".into()));
        assert_eq!(
            missing.exact_found, None,
            "{case}: not-found is not conclusive"
        );
    }
}

#[test]
fn story1843_budget_layout_and_missing_worktree_are_reported() {
    let r = repo();
    put(&r.sib_a, &message("big", "t", "advisor", 1));
    let ctx = MailboxContext::resolve(&r.main, Some(&r.store)).unwrap();
    // The inventory output draws from the same byte budget as the mail.
    let inventory_bytes = list_worktrees(&r.main, &mut Budget::new(&ReadLimits::explicit_read()))
        .unwrap()
        .len() as u64;
    let mut limits = ReadLimits::explicit_read();
    limits.max_discovery_bytes = inventory_bytes - 1;
    let s = logical_snapshot(&ctx, &advisor(), &Query::Inbox, &limits);
    assert_eq!(
        s.inventory_error,
        Some(SourceErrorCode::InventoryOverBudget)
    );
    limits.max_discovery_bytes = inventory_bytes + 8;
    let s = logical_snapshot(&ctx, &advisor(), &Query::Inbox, &limits);
    assert_eq!(s.inventory_error, None);
    assert_eq!(
        status_of(&s, &r.sib_a),
        &SourceStatus::Error(SourceErrorCode::OverBudget)
    );
    assert_eq!(s.caught_up(), None);

    // The entry budget is aggregate across sources, not per directory.
    put(&r.main, &message("main-one", "t", "advisor", 2));
    let mut limits = ReadLimits::explicit_read();
    limits.max_entries = 1;
    let s = logical_snapshot(&ctx, &advisor(), &Query::Inbox, &limits);
    assert_eq!(
        status_of(&s, &r.main),
        &SourceStatus::Observed { messages: 1 }
    );
    assert_eq!(
        status_of(&s, &r.sib_a),
        &SourceStatus::Error(SourceErrorCode::OverBudget)
    );
    assert_eq!(s.caught_up(), None);

    let expired = ReadLimits::with_deadline(Instant::now());
    let s = logical_snapshot(&ctx, &advisor(), &Query::Inbox, &expired);
    assert_eq!(
        s.inventory_error,
        Some(SourceErrorCode::InventoryOverBudget)
    );
    assert_eq!(s.caught_up(), None);

    // A layout manifest in place of the mailbox directory.
    std::fs::create_dir_all(r.sib_b.join(".aida")).unwrap();
    std::fs::write(
        r.sib_b.join(".aida/mailbox"),
        "# aida-mailbox-layout-manifest\nlayout = 2\n",
    )
    .unwrap();
    // A registered worktree deleted from disk.
    std::fs::remove_dir_all(&r.pool0).unwrap();
    let s = snap(&r.main, Some(&r.store), Query::Inbox);
    assert_eq!(
        status_of(&s, &r.sib_b),
        &SourceStatus::Error(SourceErrorCode::LayoutUnsupported)
    );
    let pool0 = s
        .sources
        .iter()
        .find(|x| x.kind == SourceKind::Local(r.pool0.clone()))
        .unwrap();
    assert!(matches!(
        pool0.status,
        SourceStatus::Error(SourceErrorCode::WorktreeMissing | SourceErrorCode::WorktreePrunable)
    ));
    assert_eq!(s.caught_up(), None);
}

#[test]
fn story1843_audience_filter_precedes_projection() {
    let r = repo();
    put(&r.sib_a, &message("mine", "shared-thread", "advisor", 1));
    put(
        &r.sib_a,
        &message("theirs", "shared-thread", "someone-else", 2),
    );
    let mut sent = message("own-sent", "shared-thread", "advisor", 3);
    sent["from"] = "advisor".into();
    put(&r.main, &sent);
    // A divergent private message for another recipient stays invisible,
    // even as a conflict ID.
    put(&r.main, &message("their-conflict", "x", "someone-else", 4));
    let mut div = message("their-conflict", "x", "someone-else", 4);
    div["body"] = "changed".into();
    put(&r.sib_b, &div);

    let thread = snap(
        &r.main,
        Some(&r.store),
        Query::Thread("shared-thread".into()),
    );
    assert_eq!(ids(&thread), vec!["mine"]);
    let inbox = snap(&r.main, Some(&r.store), Query::Inbox);
    assert_eq!(ids(&inbox), vec!["mine"]);
    assert!(inbox.conflicts.is_empty());
    assert!(inbox.complete());
    let exact = snap(&r.main, Some(&r.store), Query::ExactId("theirs".into()));
    assert!(exact.records.is_empty());
    assert_eq!(exact.exact_found, Some(false));

    assert!(ResolvedAudience::from_identity_policy(vec!["../x".into()], vec![], vec![]).is_err());
    assert!(ResolvedAudience::from_identity_policy(vec![String::new()], vec![], vec![]).is_err());
}

#[test]
fn story1843_worktree_porcelain_z_parser() {
    let raw = b"worktree /a\0HEAD 1\0branch refs/heads/main\0\0worktree /s\0HEAD 2\0branch refs/heads/aida-store\0\0worktree /p\0HEAD 3\0detached\0prunable gitdir file points to non-existent location\0\0";
    let recs = parse_worktree_porcelain_z(raw).unwrap();
    assert_eq!(recs.len(), 3);
    assert_eq!(recs[0].path, PathBuf::from("/a"));
    assert_eq!(recs[1].branch.as_deref(), Some(STORE_BRANCH));
    assert!(recs[2].prunable);
    assert_eq!(
        parse_worktree_porcelain_z(b"HEAD 1\0\0"),
        Err(SourceErrorCode::InventoryFailed)
    );
}

#[test]
fn bug2839_session_stamp_byte_limits() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = MailboxContext::resolve_or_local(dir.path(), None).unwrap();
    let mut limits = ReadLimits::with_deadline(Instant::now() + Duration::from_secs(10));
    let mut old: Message = serde_json::from_value(message("old", "t", "advisor", 1)).unwrap();
    old.archived = true;
    let plain = serde_json::to_vec_pretty(&old).unwrap().len();
    limits.max_discovery_bytes = 2 * plain as u64;
    limits.max_total_bytes = 2 * serde_json::to_vec(&old).unwrap().len() as u64;
    old.from_session = Some(format!("session:{}", "a".repeat(64)));
    let extra = serde_json::to_vec_pretty(&old).unwrap().len() - plain;
    assert_eq!(extra, SESSION_STAMP_BYTES);
    let mut new = old.clone();
    new.id = "new".into();
    new.timestamp += 1;
    let write = |mail: &Message| crate::mailbox::write_local_message(dir.path(), mail).unwrap();
    write(&old);
    write(&new);
    let snapshot = |limits: &ReadLimits| logical_snapshot(&ctx, &advisor(), &Query::Inbox, limits);
    let over_budget =
        |limits| assert_eq!(snapshot(limits).sources[0].limit, Some(ReadLimit::Bytes));
    assert_eq!(ids(&snapshot(&limits)), ["old", "new"]);
    let stamp = old.from_session.replace("malformed".into());
    write(&old);
    over_budget(&limits);
    old.from_session = stamp;
    old.body.push('x');
    write(&old);
    over_budget(&limits);
    limits.max_discovery_bytes += 1;
    assert_eq!(ids(&snapshot(&limits)), ["new"]);
}

#[test]
fn bug2839_malformed_session_stamp_keeps_source_readable() {
    let r = repo();
    put(&r.main, &message("peer", "t", "advisor", 1));
    for invalid in [42.into(), serde_json::json!({}), "session:BAD".into()] {
        let mut mail = message("invalid", "t", "advisor", 2);
        mail["from_session"] = invalid;
        put(&r.main, &mail);
        let s = snap(&r.main, Some(&r.store), Query::Inbox);
        assert_eq!(ids(&s), ["peer", "invalid"]);
        assert!(s.records[1].message.from_session.is_none());
    }
}

#[test]
fn bug2839_conflicting_session_stamps_keep_message_visible() {
    let r = repo();
    let mut a = message("replicated", "t", "advisor", 1);
    a["from_session"] = format!("session:{}", "a".repeat(64)).into();
    let mut b = a.clone();
    b["from_session"] = format!("session:{}", "b".repeat(64)).into();
    for (first, second, third) in [(&a, &b, None), (&a, &b, Some(&a)), (&b, &a, Some(&a))] {
        put(&r.main, first);
        put_canonical(&r.store, second);
        if let Some(third) = third {
            put(&r.sib_a, third);
        }
        let s = snap(&r.main, Some(&r.store), Query::Inbox);
        assert_eq!(ids(&s), ["replicated"]);
        assert!(s.conflicts.is_empty());
        let copies = s.records[0].provenance.len();
        assert_eq!(copies, 2 + usize::from(third.is_some()));
        assert!(s.records[0].message.from_session.is_none());
    }
}

#[test]
fn bug2839_retirement_accepts_preservation_without_stamp() {
    let r = repo();
    let mut mail = message("retiring", "t", "advisor", 1);
    put_canonical(&r.store, &mail);
    mail["from_session"] = format!("session:{}", "a".repeat(64)).into();
    put(&r.sib_a, &mail);
    let verify = || retirement_message_state(&r.main.join(".git"), &r.sib_a.join(".aida/mailbox"));
    verify().unwrap();
    mail["body"] = "different".into();
    put(&r.sib_a, &mail);
    assert!(verify().is_err());
}

#[test]
fn bug2839_writer_keeps_stamp_only_when_envelope_fits() {
    let r = repo();
    let cap = ReadLimits::explicit_read().max_message_bytes as usize;
    let mut mail: Message = serde_json::from_value(message("large", "t", "advisor", 1)).unwrap();
    mail.from_session = Some(format!("session:{}", "a".repeat(64)));
    mail.body
        .push_str(&"x".repeat(cap - serde_json::to_vec_pretty(&mail).unwrap().len()));
    for expected in [mail.from_session.clone(), None] {
        crate::mailbox::write_local_message(&r.main, &mail).unwrap();
        let s = snap(&r.main, Some(&r.store), Query::Inbox);
        assert_eq!(ids(&s), ["large"]);
        assert_eq!(s.records[0].message.from_session, expected);
        assert_eq!(s.records[0].message.body, mail.body);
        mail.body.push('x');
    }
}

#[test]
fn story1843_older_writer_replica_merges_optional_metadata() {
    let r = repo();
    // The canonical copy came from an older writer that dropped the
    // optional, writer-enriched fields; the local copy carries them.
    let lean = message("enriched", "t", "advisor", 1);
    put_canonical(&r.store, &lean);
    let legacy = snap(&r.main, Some(&r.store), Query::Inbox);
    let legacy_json = serde_json::to_value(&legacy.records[0].message).unwrap();
    assert!(legacy_json.get("from_session").is_none());
    let mut rich = lean.clone();
    rich["subject"] = "Subject line".into();
    rich["from_source"] = "agent_name".into();
    rich["from_role"] = "implementer".into();
    rich["from_vendor"] = "codex".into();
    rich["urgent"] = true.into();
    rich["from_session"] = format!("session:{}", "a".repeat(64)).into(); // trace:BUG-2839 | ai:codex
    put(&r.main, &rich);
    put_canonical(&r.store, &lean);
    // Two writers that recorded DIFFERENT values contradict each other.
    let mut a = message("two-subjects", "t", "advisor", 2);
    a["subject"] = "one".into();
    let mut b = a.clone();
    b["subject"] = "two".into();
    put(&r.main, &a);
    put_canonical(&r.store, &b);

    let s = snap(&r.main, Some(&r.store), Query::Inbox);
    assert_eq!(ids(&s), vec!["enriched"]);
    assert_eq!(s.unread_ids(), legacy.unread_ids());
    let m = &s.records[0].message;
    assert_eq!(s.records[0].provenance.len(), 2);
    assert_eq!(m.subject.as_deref(), Some("Subject line"));
    assert_eq!(m.from_role.as_deref(), Some("implementer"));
    assert_eq!(m.from_session.as_deref(), rich["from_session"].as_str());
    assert_eq!(m.from_source, crate::mailbox::SenderSource::AgentName);
    assert_eq!(m.from_vendor.as_deref(), Some("codex"));
    assert!(m.urgent);
    assert_eq!(s.conflicts, vec!["two-subjects"]);
}

/// #2944 review N4: an explicitly written default is a recorded value, so it
/// contradicts a different recorded value instead of being overwritten.
#[test]
fn story1843_explicit_default_metadata_conflicts_with_a_recorded_value() {
    let r = repo();
    let mut fyi = message("fyi-vs-request", "t", "advisor", 1);
    fyi["intent"] = "fyi".into();
    let mut request = fyi.clone();
    request["intent"] = "request".into();
    put(&r.main, &fyi);
    put_canonical(&r.store, &request);
    let mut calm = message("calm-vs-urgent", "t", "advisor", 2);
    calm["urgent"] = false.into();
    let mut urgent = calm.clone();
    urgent["urgent"] = true.into();
    put(&r.sib_a, &calm);
    put_canonical(&r.store, &urgent);
    // An omitted key (older writer) or an explicit null is still unrecorded.
    let mut lean = message("lean", "t", "advisor", 3);
    lean["subject"] = serde_json::Value::Null;
    let mut rich = message("lean", "t", "advisor", 3);
    rich["intent"] = "request".into();
    rich["subject"] = "kept".into();
    put(&r.main, &lean);
    put_canonical(&r.store, &rich);

    let s = snap(&r.main, Some(&r.store), Query::Inbox);
    assert_eq!(s.conflicts, vec!["calm-vs-urgent", "fyi-vs-request"]);
    assert_eq!(ids(&s), vec!["lean"]);
    let m = &s.records[0].message;
    assert_eq!(m.intent, crate::mailbox::Intent::Request);
    assert_eq!(m.subject.as_deref(), Some("kept"));
}

#[test]
fn story1843_conflicts_are_scoped_to_the_query() {
    let r = repo();
    put(&r.main, &message("healthy", "good", "advisor", 1));
    put(&r.main, &message("split", "bad", "advisor", 2));
    let mut other = message("split", "bad", "advisor", 2);
    other["body"] = "different".into();
    put(&r.sib_b, &other);

    let thread = snap(&r.main, Some(&r.store), Query::Thread("good".into()));
    assert_eq!(ids(&thread), vec!["healthy"]);
    assert!(thread.conflicts.is_empty());
    assert!(thread.complete());
    let missing = snap(&r.main, Some(&r.store), Query::ExactId("nope".into()));
    assert!(missing.conflicts.is_empty());
    assert_eq!(missing.exact_found, Some(false));
    let bad = snap(&r.main, Some(&r.store), Query::Thread("bad".into()));
    assert_eq!(bad.conflicts, vec!["split"]);
    assert_eq!(bad.caught_up(), None);
}

#[test]
fn story1843_retracted_records_are_redacted_and_sources_carry_identity() {
    let r = repo();
    let mut withdrawn = message("withdrawn", "t", "advisor", 1);
    withdrawn["retracted"] = true.into();
    withdrawn["subject"] = "secret subject".into();
    put(&r.sib_a, &withdrawn);

    let s = snap(&r.main, Some(&r.store), Query::Inbox);
    assert_eq!(ids(&s), vec!["withdrawn"]);
    assert!(s.records[0].message.retracted);
    assert!(s.records[0].message.body.is_empty());
    assert_eq!(s.records[0].message.subject, None);

    assert!(s.observed_at_ms > 0);
    let sib_a = s
        .sources
        .iter()
        .find(|x| x.kind == SourceKind::Local(r.sib_a.clone()))
        .unwrap();
    let meta = std::fs::metadata(r.sib_a.join(".aida/mailbox")).unwrap();
    let identity = sib_a.identity.expect("observed source is pinned");
    assert_eq!((identity.dev, identity.ino), (meta.dev(), meta.ino()));
    let main = s
        .sources
        .iter()
        .find(|x| x.kind == SourceKind::Local(r.main.clone()))
        .unwrap();
    assert_eq!(main.status, SourceStatus::Absent);
    assert_eq!(main.identity, None);
}

/// #2944 review N3: the recipient archived its copy in main (the archive
/// marker keeps the body, and outranks a retraction) while the sender
/// retracted in a sibling. The union must not hand back the body.
#[test]
fn story1843_retraction_is_monotone_across_replicas() {
    let r = repo();
    let mut archived = message("archived-then-retracted", "t", "advisor", 1);
    archived["archived"] = true.into();
    archived["subject"] = "secret subject".into();
    let mut retracted = message("archived-then-retracted", "t", "advisor", 1);
    retracted["retracted"] = true.into();
    put(&r.main, &archived);
    put(&r.sib_a, &retracted);

    let s = snap(&r.main, Some(&r.store), Query::Inbox);
    assert!(s.conflicts.is_empty());
    assert_eq!(ids(&s), vec!["archived-then-retracted"]);
    let m = &s.records[0].message;
    assert!(m.archived && m.retracted);
    assert!(m.body.is_empty(), "retracted body never resurfaces");
    assert_eq!(m.subject, None);
    assert_eq!(s.records[0].provenance.len(), 2);
}

#[test]
fn story1843_readdir_error_is_never_a_complete_listing() {
    assert_eq!(readdir_end(Some(0)), Ok(()));
    assert_eq!(readdir_end(None), Ok(()));
    assert_eq!(
        readdir_end(Some(libc::EIO)),
        Err(SourceErrorCode::Unreadable)
    );
    assert_eq!(
        readdir_end(Some(libc::EBADF)),
        Err(SourceErrorCode::Unreadable)
    );
}

#[test]
fn bug2893_empty_git_parent_preserves_local_mailbox() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir(dir.path().join(".git")).unwrap();
    let root = dir.path().join("project");
    put(&root, &message("local-1", "t", "advisor", 1));
    let ctx = MailboxContext::resolve_or_local(&root, None).unwrap();
    assert!(ctx.repository().is_none());
    let limits = ReadLimits::explicit_read();
    let snap = logical_snapshot(&ctx, &advisor(), &Query::Inbox, &limits);
    assert_eq!(ids(&snap), ["local-1"]);
}

#[test]
fn bug2893_git_ancestors_still_refuse_local_mailbox() {
    use std::fs::{self, Permissions};
    use std::os::unix::fs::{symlink, PermissionsExt};
    for case in ["file", "symlink", "nonempty", "unreadable", "repository"] {
        if case == "unreadable" && unsafe { libc::geteuid() } == 0 {
            continue;
        }
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("parent/project");
        fs::create_dir_all(&root).unwrap();
        let dotgit = dir.path().join("parent/.git");
        if !matches!(case, "file" | "symlink") {
            fs::create_dir(&dotgit).unwrap();
        }
        match case {
            "file" => fs::write(&dotgit, "").unwrap(),
            "symlink" => symlink(&root, &dotgit).unwrap(),
            "nonempty" => fs::write(dotgit.join("marker"), "").unwrap(),
            "unreadable" => fs::set_permissions(&dotgit, Permissions::from_mode(0o000)).unwrap(),
            "repository" => git(dir.path(), &["init", "-q"]),
            _ => unreachable!(),
        }
        let result = MailboxContext::resolve_or_local(&root, None);
        if case == "unreadable" {
            fs::set_permissions(&dotgit, Permissions::from_mode(0o700)).unwrap();
        }
        assert_eq!(result, Err(SourceErrorCode::NotAGitCheckout), "{case}");
    }
}

/// A non-Git project still reads its own local mailbox, but the view is
/// typed partial: no siblings, no store (it could belong to any repository),
/// never complete or caught up. A path inside a Git checkout is not
/// downgraded to local-only.
// trace:STORY-1843 | ai:claude
#[test]
fn story1843_local_only_context_is_partial_and_reads_no_store() {
    let dir = tempfile::tempdir().unwrap();
    let root = std::fs::canonicalize(dir.path()).unwrap();
    let store = root.join(".aida-store");
    put(&root, &message("local-1", "t", "advisor", 1));
    put_canonical(&store, &message("store-1", "t", "advisor", 2));
    let ctx = MailboxContext::resolve_or_local(&root, Some(&store)).unwrap();
    assert!(ctx.repository().is_none());
    let s = logical_snapshot(
        &ctx,
        &advisor(),
        &Query::Inbox,
        &ReadLimits::explicit_read(),
    );
    assert_eq!(ids(&s), vec!["local-1"]);
    assert_eq!(s.inventory_error, Some(SourceErrorCode::NotAGitCheckout));
    assert!(!s.complete());
    assert_eq!(s.caught_up(), None);

    let r = repo();
    assert!(MailboxContext::resolve_or_local(&r.main, None)
        .unwrap()
        .repository()
        .is_some());
    std::fs::create_dir_all(r.main.join("sub")).unwrap();
    assert_eq!(
        MailboxContext::resolve_or_local(&r.main.join("sub"), None).unwrap_err(),
        SourceErrorCode::NotAGitCheckout,
        "a directory inside a checkout is not a local-only project"
    );
}

/// A lookup by ID or thread, and the addressable set the follow-up verbs
/// resolve against, include the audience's own sent mail wherever it lives;
/// the inbox never lists it. Shared keys never claim a send.
#[test]
fn lookups_include_own_sent_mail_and_the_inbox_does_not() {
    let r = repo();
    let me = ResolvedAudience::from_identity_policy(
        vec!["seat-a".into()],
        vec![],
        vec!["advisor".into()],
    )
    .unwrap();
    let mut sent = message("sent-by-me", "conv", "someone", 10);
    sent["from"] = "seat-a".into();
    put(&r.sib_b, &sent);
    put(&r.sib_b, &message("reply", "conv", "seat-a", 20));
    let mut role_sent = message("role-sent", "role", "someone", 30);
    role_sent["from"] = "advisor".into();
    put(&r.sib_b, &role_sent);
    put(&r.sib_b, &message("stranger", "other", "someone", 40));
    let ctx = MailboxContext::resolve(&r.main, Some(&r.store)).unwrap();
    let take = |q: Query| {
        let s = logical_snapshot(&ctx, &me, &q, &ReadLimits::explicit_read());
        s.records
            .iter()
            .map(|r| r.message.id.clone())
            .collect::<Vec<_>>()
    };
    assert_eq!(take(Query::Inbox), vec!["reply"]);
    assert_eq!(take(Query::Addressable), vec!["sent-by-me", "reply"]);
    assert_eq!(
        take(Query::Thread("conv".into())),
        vec!["sent-by-me", "reply"]
    );
    assert_eq!(
        take(Query::ExactId("sent-by-me".into())),
        vec!["sent-by-me"]
    );
    assert!(take(Query::ExactId("role-sent".into())).is_empty());
    assert!(take(Query::ExactId("stranger".into())).is_empty());
}

fn receipt(root: &Path, key: &str, id: &str, at: i64) {
    let dir = root.join(".aida/mailbox/.read-receipts").join(key);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join(format!("{id}.txt")), at.to_string()).unwrap();
}

fn inspector(r: &Repo, limits: &ReadLimits) -> ReceiptInspector {
    let ctx = MailboxContext::resolve(&r.main, Some(&r.store)).unwrap();
    ReceiptInspector::new(&ctx, limits)
}

/// R3-F1: a receipt tree far larger than the snapshot listing budget is never
/// listed; exact per-ID lookups still find the receipt in any worktree, and
/// an exact miss is a complete "not found".
#[test]
fn story1843_receipt_lookups_are_exact_per_id_at_scale() {
    let r = repo();
    // More receipt entries than the whole listing budget, spread over keys
    // and worktrees.
    let per_key = ReadLimits::explicit_read().max_entries / 4 + 1;
    for (n, root) in [&r.main, &r.sib_a, &r.sib_b, &r.pool0].iter().enumerate() {
        for k in 0..2 {
            let dir = root
                .join(".aida/mailbox/.read-receipts")
                .join(format!("seat-{n}-{k}"));
            std::fs::create_dir_all(&dir).unwrap();
            for i in 0..per_key {
                std::fs::write(dir.join(format!("filler-{i}.txt")), "1").unwrap();
            }
        }
    }
    receipt(&r.pool0, "advisor", "wanted", 42);
    // trace:STORY-2697 | ai:codex — fixture writes do not consume the read budget.
    let started = Instant::now();
    let limits = ReadLimits::explicit_read();
    let inspect = inspector(&r, &limits);
    assert_eq!(
        inspect.lookup("advisor", "wanted"),
        ReceiptLookup::Read { at: 42 }
    );
    assert_eq!(
        inspect.lookup("seat-3-1", &format!("filler-{}", per_key - 1)),
        ReceiptLookup::Read { at: 1 }
    );
    assert_eq!(
        inspect.lookup("advisor", "never-read"),
        ReceiptLookup::NotFound
    );
    assert_eq!(inspect.lookup("nobody", "wanted"), ReceiptLookup::NotFound);
    assert!(!inspect.partial(), "exact lookups answered every source");
    assert!(started.elapsed() < Duration::from_secs(2));
}

/// R3-F1: a lookup the deadline cuts off is a typed partial, never "no
/// receipt"; a receipt already found still counts.
#[test]
fn story1843_receipt_lookup_past_the_deadline_is_unknown() {
    let r = repo();
    receipt(&r.sib_b, "advisor", "seen", 7);
    let inspect = inspector(&r, &ReadLimits::with_deadline(Instant::now()));
    assert_eq!(inspect.lookup("advisor", "seen"), ReceiptLookup::Unknown);
    assert_eq!(inspect.lookup("advisor", "other"), ReceiptLookup::Unknown);
    assert!(inspect.partial());
    assert_eq!(
        ReceiptInspector::unavailable().lookup("advisor", "seen"),
        ReceiptLookup::Unknown
    );
}

/// R3-F3: a stray regular file or symlink where a key directory belongs is
/// skipped; it neither aborts its worktree's other receipts nor makes the
/// lookup partial. A corrupt receipt is unknown, not absent.
#[test]
fn story1843_unusable_receipt_entries_are_skipped() {
    let r = repo();
    let receipts = r.sib_a.join(".aida/mailbox/.read-receipts");
    std::fs::create_dir_all(&receipts).unwrap();
    std::fs::write(receipts.join("stray"), "not a directory").unwrap();
    std::os::unix::fs::symlink(r.sib_b.join("elsewhere"), receipts.join("linked")).unwrap();
    receipt(&r.sib_a, "advisor", "kept", 9);
    receipt(&r.sib_b, "corrupt", "bad", 0);
    std::fs::write(
        r.sib_b.join(".aida/mailbox/.read-receipts/corrupt/bad.txt"),
        "garbage",
    )
    .unwrap();
    let inspect = inspector(&r, &ReadLimits::explicit_read());
    assert_eq!(
        inspect.lookup("advisor", "kept"),
        ReceiptLookup::Read { at: 9 }
    );
    assert_eq!(inspect.lookup("stray", "kept"), ReceiptLookup::NotFound);
    assert_eq!(inspect.lookup("linked", "kept"), ReceiptLookup::NotFound);
    assert!(!inspect.partial());
    assert_eq!(inspect.lookup("corrupt", "bad"), ReceiptLookup::Unknown);
    assert!(inspect.partial());
}

/// R4-N1: an unsafe receipt FILE (a symlink, or hard-linked) is evidence
/// that could not be read — a typed partial in both scopes, never "not
/// found" for the fleet counters while the snapshot reports a source error.
#[test]
fn story1843_unsafe_receipt_files_are_partial_in_both_scopes() {
    for link in ["symlink", "hardlink"] {
        let r = repo();
        put(&r.sib_a, &message("linked", "t", "advisor", 1));
        let dir = r.sib_a.join(".aida/mailbox/.read-receipts/advisor");
        std::fs::create_dir_all(&dir).unwrap();
        let target = r.sib_a.join("receipt-target.txt");
        std::fs::write(&target, "5").unwrap();
        if link == "symlink" {
            std::os::unix::fs::symlink(&target, dir.join("linked.txt")).unwrap();
        } else {
            std::fs::hard_link(&target, dir.join("linked.txt")).unwrap();
        }

        let inspect = inspector(&r, &ReadLimits::explicit_read());
        assert_eq!(
            inspect.lookup("advisor", "linked"),
            ReceiptLookup::Unknown,
            "{link}"
        );
        assert!(inspect.partial(), "{link}");

        let s = snap(&r.main, Some(&r.store), Query::Inbox);
        assert!(
            matches!(status_of(&s, &r.sib_a), SourceStatus::Error(_)),
            "{link}: {:?}",
            status_of(&s, &r.sib_a)
        );
        assert_eq!(s.caught_up(), None, "{link}");
    }
}

/// A bounded/failed anchor read is unknown, never a mass of unread mail.
/// Switching worktrees must continue using the same durable receipts.
// trace:BUG-2449 | ai:codex
#[test]
fn bug2449_receipt_anchor_failure_does_not_establish_unread() {
    let r = repo();
    put(&r.main, &message("seen", "t", "advisor", 1));
    let common = r.main.join(".git");
    let dir = RECEIPT_ANCHOR_PATH.iter().fold(common, |p, c| p.join(c));
    std::fs::create_dir_all(&dir).unwrap();
    let ledger = ReceiptLedger {
        schema: RECEIPT_LEDGER_SCHEMA,
        key: "advisor".into(),
        receipts: BTreeMap::from([("seen".into(), 2)]),
        ..Default::default()
    };
    let path = dir.join(receipt_ledger_name("advisor"));
    let bytes = serde_json::to_vec(&ledger).unwrap();
    for (bad, expected) in [
        (b"{broken".to_vec(), SourceErrorCode::CorruptReceipt),
        (
            vec![b' '; RECEIPT_LEDGER_CAP as usize + 1],
            SourceErrorCode::OverBudget,
        ),
    ] {
        std::fs::write(&path, bad).unwrap();
        let failed = snap(&r.sib_a, Some(&r.store), Query::Inbox);
        assert_eq!(failed.anchor_error, Some(expected));
        assert_eq!(ids(&failed), ["seen"], "raw mail remains addressable");
        assert_eq!(failed.inspection_unknown_ids, ["seen"]);
        assert!(failed.unread_ids().is_empty());
        assert!(!failed.complete());
        assert!(!failed.ack_eligible());
        assert_eq!(failed.caught_up(), None);
        std::fs::write(&path, &bytes).unwrap();
        for root in [&r.main, &r.sib_a, &r.pool0] {
            let recovered = snap(root, Some(&r.store), Query::Inbox);
            assert!(recovered.complete());
            assert!(recovered.inspection_unknown_ids.is_empty());
            assert!(recovered.unread_ids().is_empty());
            assert_eq!(recovered.caught_up(), Some(true));
        }
    }
}

/// A source that failed its message read may still hold the only receipt.
/// It cannot establish that another source's replica is unread.
// trace:BUG-2449 | ai:codex
#[test]
fn bug2449_failed_local_source_leaves_receipt_state_unknown() {
    let r = repo();
    let audience =
        ResolvedAudience::from_identity_policy(vec!["reader".into()], vec![], vec![]).unwrap();
    let ctx = MailboxContext::resolve(&r.main, Some(&r.store)).unwrap();
    put(&r.main, &message("seen", "t", "reader", 1));
    receipt(&r.sib_a, "reader", "seen", 2);
    let original = r.sib_a.join(".aida/mailbox");
    let saved = r.sib_a.join("saved-mailbox");
    std::fs::rename(&original, &saved).unwrap();
    std::os::unix::fs::symlink(&saved, &original).unwrap();
    let failed = logical_snapshot(&ctx, &audience, &Query::Inbox, &ReadLimits::explicit_read());
    assert!(!failed.complete());
    assert_eq!(ids(&failed), ["seen"]);
    assert_eq!(failed.inspection_unknown_ids, ["seen"]);
    assert!(failed.unread_ids().is_empty());
    std::fs::remove_file(&original).unwrap();
    std::fs::rename(saved, original).unwrap();
    let recovered = logical_snapshot(&ctx, &audience, &Query::Inbox, &ReadLimits::explicit_read());
    assert_eq!(recovered.caught_up(), Some(true));
}

/// Bad message rows do not erase readable receipts or hide new mail. A bad
/// per-ID receipt still withholds only its affected message.
// trace:BUG-2449 | ai:codex
#[test]
fn bug2449_corrupt_message_source_salvages_receipts() {
    let r = repo();
    let audience =
        ResolvedAudience::from_identity_policy(vec!["reader".into()], vec![], vec![]).unwrap();
    let ctx = MailboxContext::resolve(&r.main, Some(&r.store)).unwrap();
    for id in ["seen", "new", "unknown"] {
        put(&r.main, &message(id, "t", "reader", 1));
    }
    receipt(&r.sib_a, "reader", "seen", 2);
    receipt(&r.sib_a, "reader", "unknown", 2);
    std::fs::write(r.sib_a.join(".aida/mailbox/broken.json"), "{broken").unwrap();
    std::fs::write(
        r.sib_a
            .join(".aida/mailbox/.read-receipts/reader/unknown.txt"),
        "bad receipt",
    )
    .unwrap();
    let snapshot = logical_snapshot(&ctx, &audience, &Query::Inbox, &ReadLimits::explicit_read());
    assert!(!snapshot.complete());
    assert!(!snapshot.ack_eligible());
    assert_eq!(snapshot.caught_up(), None);
    assert_eq!(snapshot.unread_ids(), ["new"]);
    assert_eq!(snapshot.inspection_unknown_ids, ["unknown"]);
    assert_eq!(
        status_of(&snapshot, &r.sib_a),
        &SourceStatus::Error(SourceErrorCode::CorruptMessage),
        "receipt salvage preserves the original source diagnostic"
    );
    assert!(matches!(
        snapshot
            .records
            .iter()
            .find(|r| r.message.id == "seen")
            .unwrap()
            .read,
        ReadEvidence::Acknowledged { .. }
    ));
}

/// Inventory failure is a coverage warning, not a failed receipt read for
/// every message. Newly observed private mail remains visible; ACK refuses.
// trace:BUG-2449 | ai:codex
#[test]
fn bug2449_inventory_gap_preserves_independently_readable_mail() {
    let r = repo();
    let audience =
        ResolvedAudience::from_identity_policy(vec!["reader".into()], vec![], vec![]).unwrap();
    put(&r.main, &message("new", "t", "reader", 1));
    let ctx = MailboxContext::resolve(&r.main, Some(&r.store)).unwrap();
    let mut limits = ReadLimits::explicit_read();
    limits.max_roots = 1;
    let snapshot = logical_snapshot(&ctx, &audience, &Query::Inbox, &limits);
    assert_eq!(
        snapshot.inventory_error,
        Some(SourceErrorCode::InventoryOverBudget)
    );
    assert_eq!(snapshot.unread_ids(), ["new"]);
    assert!(snapshot.inspection_unknown_ids.is_empty());
    assert!(!snapshot.complete());
    assert!(!snapshot.ack_eligible());
    assert_eq!(snapshot.caught_up(), None);
}

#[test]
fn bug2892_mailbox_read_profiles() {
    let explicit = ReadLimits::explicit_read();
    assert!(explicit.deadline <= Instant::now() + Duration::from_secs(2));
    for limits in [explicit, ReadLimits::with_deadline(Instant::now())] {
        assert_eq!(limits.max_entries, 65_536);
        assert_eq!(limits.max_retained_entries, None);
        assert_eq!(limits.max_roots, 512);
        assert_eq!(limits.receipt_reserve_bytes, 0);
    }
}

/// A short read once stopped at 16,384 entries and then showed no mail of the
/// folder. The entries here are no mails, so only their number counts.
// trace:BUG-3047 | ai:claude
#[test]
fn bug_3047_short_read_shows_mail_among_more_than_16384_entries() {
    let r = repo();
    let mailbox = r.main.join(".aida/mailbox");
    put(&r.main, &message("new", "t", "advisor", 1));
    let mut made = 0;
    for count in [0, 2, 16_400] {
        while made < count {
            std::fs::File::create(mailbox.join(format!("{made}.tmp"))).unwrap();
            made += 1;
        }
        let snapshot = snap(&r.main, Some(&r.store), Query::Inbox);
        assert_eq!(snapshot.unread_ids(), ["new"], "with {count} more entries");
        assert!(snapshot.complete(), "with {count} more entries");
    }
}

#[test]
fn bug2892_receipt_reserve_with_shared_budget_fallback() {
    let r = repo();
    let local = message("direct", "t", "me", 1);
    let stored = message("seen", "t", "other", 2);
    put(&r.main, &local);
    put_canonical(&r.store, &stored);
    let ctx = MailboxContext::resolve(&r.main, Some(&r.store)).unwrap();
    let audience =
        ResolvedAudience::from_identity_policy(vec!["me".into(), "other".into()], vec![], vec![])
            .unwrap();
    let mut limits = ReadLimits::explicit_read();
    let inventory = list_worktrees(&r.main, &mut Budget::new(&limits)).unwrap();
    limits.max_discovery_bytes = (inventory.len()
        + serde_json::to_vec(&local).unwrap().len()
        + serde_json::to_vec(&stored).unwrap().len()) as u64;
    let dir = RECEIPT_ANCHOR_PATH
        .iter()
        .fold(r.main.join(".git"), |p, c| p.join(c));
    std::fs::create_dir_all(&dir).unwrap();
    let mut ledger_bytes = 0;
    for (key, id) in [("me", "previous"), ("other", "seen")] {
        let bytes = serde_json::to_vec(&ReceiptLedger {
            schema: RECEIPT_LEDGER_SCHEMA,
            key: key.into(),
            receipts: BTreeMap::from([(id.into(), 3)]),
            ..Default::default()
        })
        .unwrap();
        ledger_bytes += bytes.len() as u64;
        std::fs::write(dir.join(receipt_ledger_name(key)), bytes).unwrap();
    }
    let snapshot = |limits| logical_snapshot(&ctx, &audience, &Query::Inbox, &limits);
    let exhausted = snapshot(limits);
    assert_eq!(exhausted.anchor_error, Some(SourceErrorCode::OverBudget));
    assert_eq!(exhausted.anchor_limit, Some(ReadLimit::Bytes));
    assert!(exhausted.unread_ids().is_empty());
    limits.receipt_reserve_bytes = ledger_bytes;
    let reserved = snapshot(limits);
    assert!(reserved.complete());
    assert_eq!(reserved.unread_ids(), ["direct"]);
    limits.receipt_reserve_bytes /= 2;
    limits.max_discovery_bytes += ledger_bytes - limits.receipt_reserve_bytes;
    let shared = snapshot(limits);
    assert!(shared.complete());
    assert_eq!(shared.unread_ids(), ["direct"]);
}

#[test]
fn bug2892_mailbox_and_retained_entry_limits_are_independent() {
    let r = repo();
    put(&r.main, &message("role", "t", "advisor", 1));
    for id in ["store-one", "store-two"] {
        put_canonical(&r.store, &message(id, "t", "advisor", 2));
    }
    let common = r.main.join(".git");
    let key = common.join("aida/mail-lifecycle/retained/key");
    for generation in ["first", "second"] {
        std::fs::create_dir_all(key.join(generation)).unwrap();
    }
    let ctx = MailboxContext::resolve(&r.main, Some(&r.store)).unwrap();
    let snapshot = |limits| logical_snapshot(&ctx, &advisor(), &Query::Inbox, &limits);
    let mut limits = ReadLimits::explicit_read();
    limits.max_entries = 4;
    limits.max_retained_entries = Some(4);
    limits.max_roots = 5;
    let complete = snapshot(limits);
    assert!(complete.complete() && complete.ack_eligible());
    limits.max_entries = 2;
    let partial = snapshot(limits);
    assert_eq!(partial.retained_open_error, None);
    let expected = SourceStatus::Error(SourceErrorCode::OverBudget);
    let canonical = partial.sources.last().unwrap();
    assert_eq!(canonical.status, expected);
    assert_eq!(canonical.limit, Some(ReadLimit::Entries));
    limits.max_entries = 4;
    limits.max_retained_entries = Some(2);
    let partial = snapshot(limits);
    let over_budget = Some(SourceErrorCode::OverBudget);
    assert_eq!(partial.retained_open_error, over_budget);
    assert_eq!(partial.retained_limit, Some(ReadLimit::Entries));
    let observed = SourceStatus::Observed { messages: 2 };
    assert_eq!(partial.sources.last().unwrap().status, observed);
    assert!(!partial.ack_eligible());
    limits.max_retained_entries = Some(3);
    let mut budget = Budget::new(&limits);
    assert!(RetainedDeliveries::open(&common, &mut budget).is_ok());
    assert_eq!(budget.retained_entries_left, Some(0));
    assert!(read_source(&r.store, &["mailbox"], Some(&mut budget)).is_ok());
    // Without its own count the retained listing stops where the shared one
    // ends, so receipts are still checked.
    put(&r.main, &message("direct", "t", "me", 3));
    (limits.max_entries, limits.max_retained_entries) = (5, None);
    let me =
        ResolvedAudience::from_identity_policy(vec!["me".into()], vec![], vec!["advisor".into()])
            .unwrap();
    let shared = logical_snapshot(&ctx, &me, &Query::Inbox, &limits);
    assert_eq!(shared.retained_open_error, over_budget);
    assert_eq!(shared.unread_ids(), ["direct"]);
    put_canonical(
        &r.store,
        &serde_json::json!({"id": "store-one", "body": "x".repeat(512)}),
    );
    (limits.max_retained_entries, limits.max_message_bytes) = (Some(2), 256);
    let mixed = snapshot(limits);
    assert_eq!(mixed.retained_limit, Some(ReadLimit::Entries));
    let canonical = mixed.sources.last().unwrap();
    assert_eq!(canonical.limit, Some(ReadLimit::Bytes));
    assert_eq!(canonical.status, expected);
    limits.max_roots = 3;
    let root_cap = snapshot(limits);
    let inventory_budget = Some(SourceErrorCode::InventoryOverBudget);
    assert_eq!(root_cap.inventory_error, inventory_budget);
    assert_eq!(root_cap.inventory_limit, Some(ReadLimit::Worktrees));
    limits.deadline = Instant::now();
    let expired = snapshot(limits);
    assert_eq!(expired.inventory_error, root_cap.inventory_error);
    assert_eq!(expired.inventory_limit, Some(ReadLimit::Time));
}

#[test]
fn bug2892_history_distinguishes_archived_from_acknowledged() {
    let r = repo();
    let ctx = MailboxContext::resolve(&r.main, Some(&r.store)).unwrap();
    let mut limits = ReadLimits::explicit_read();
    limits.max_total_bytes = 0;
    let snapshot = || logical_snapshot(&ctx, &advisor(), &Query::Inbox, &limits);
    let mut archived = message("archived", "t", "advisor", 1);
    archived["archived"] = true.into();
    put(&r.main, &archived);
    let cut = snapshot();
    assert!(cut.history_truncated && !cut.non_archived_history_truncated);
    put(&r.main, &message("read", "t", "advisor", 2));
    receipt(&r.main, "advisor", "read", 3);
    assert!(snapshot().non_archived_history_truncated);
}

// trace:TASK-3851 | ai:codex
#[test]
fn task3851_retained_deadline_rejects_late_generation_and_final_probe() {
    let root = tempfile::tempdir().unwrap();
    let key = root.path().join("aida/mail-lifecycle/retained/key");
    for generation in ["first", "second"] {
        std::fs::create_dir_all(key.join(generation).join("data").join(DELIVERIES_DIR)).unwrap();
    }
    let mut budget = Budget::new(&ReadLimits::explicit_read());
    budget.expire_at_retained_checkpoint = Some(1);
    assert!(matches!(
        RetainedDeliveries::open_generations(root.path(), &mut budget),
        Err(SourceErrorCode::OverBudget)
    ));

    let mut budget = Budget::new(&ReadLimits::explicit_read());
    let retained = RetainedDeliveries::open(root.path(), &mut budget).unwrap();
    budget.expire_at_retained_checkpoint = Some(0);
    let before = budget.retained_probes_left;
    assert!(matches!(
        retained.lookup("absent", &mut budget),
        Err(SourceErrorCode::OverBudget)
    ));
    assert_eq!(before - budget.retained_probes_left, 2);
}

// trace:TASK-3851 | ai:codex
#[test]
fn task3851_inspection_expires_on_the_final_retained_probe() {
    let r = repo();
    put(&r.main, &message("last", "t", "seat:advisor", 1));
    let ctx = MailboxContext::resolve(&r.main, Some(&r.store)).unwrap();
    let mut limits = ReadLimits::explicit_read();
    // Opening the empty retained inventory succeeds. Its sole lookup expires on return.
    limits.expire_at_retained_checkpoint = Some(1);
    let (complete, issues) = inspect_seat_sidecars(&ctx, &limits);
    assert!(!complete);
    assert_eq!(issues.len(), 1);
    assert_eq!((&*issues[0].id, issues[0].reason), ("last", "UNEXAMINED"));
}

// trace:BUG-3032 | ai:claude
#[test]
fn bug_3032_only_an_absent_ascii_name_is_ruled_out() {
    let names = |names: &[&str]| lower_case_names(names.iter().map(|n| n.to_string()).collect());
    let listed = names(&["G1", "g2"]);
    for (id, needed) in [("g1", true), ("G2", true), ("g3", false), ("é", true)] {
        assert_eq!(may_be_retained(listed.as_ref(), id), needed, "{id}");
    }
    for (file, stem) in [
        ("G1.JSON", Some("G1")),
        ("g1.json", Some("g1")),
        ("g1", None),
    ] {
        assert_eq!(
            record_stem(file.as_bytes()),
            stem.map(str::as_bytes),
            "{file}"
        );
    }
    // The Kelvin sign is a `k` to a folder that ignores case.
    assert!(may_be_retained(names(&["\u{212a}1"]).as_ref(), "k1"));
    assert!(may_be_retained(None, "g3"), "no complete listing");
}

// trace:TASK-3851 | ai:codex
#[test]
fn task3851_oversized_retained_sidecar_isolates_ack_and_relay_evidence() {
    let r = repo();
    let label = "seat:advisor";
    let run = RecipientUuid::parse("12345678-1234-1234-1234-123456789abc").unwrap();
    for id in ["bad", "good"] {
        put(&r.main, &message(id, "t", label, 1));
    }
    let retained = r
        .main
        .join(".git/aida/mail-lifecycle/retained/k/g/data")
        .join(DELIVERIES_DIR);
    std::fs::create_dir_all(&retained).unwrap();
    std::fs::File::create(retained.join("bad.json"))
        .unwrap()
        .set_len(DELIVERY_FILE_CAP + 1)
        .unwrap();
    let live = r.main.join(".aida/mailbox").join(DELIVERIES_DIR);
    std::fs::create_dir_all(&live).unwrap();
    std::fs::write(
        live.join("good.json"),
        serde_json::to_vec(&DeliverySidecar::relay("good", &run)).unwrap(),
    )
    .unwrap();
    let ctx = MailboxContext::resolve(&r.main, Some(&r.store)).unwrap();
    let limits = ReadLimits::explicit_read();
    let snapshot = logical_snapshot(
        &ctx,
        &relay_run_audience(label, &run).unwrap(),
        &Query::Inbox,
        &limits,
    );
    assert!(!snapshot.complete());
    assert_eq!(snapshot.inspection_unknown_ids, ["bad"]);
    assert_eq!(ids(&snapshot), ["good"]);
    // A listing past its allowance leaves the note to the failed lookup.
    // trace:BUG-3032 | ai:claude
    let mut short = limits;
    short.max_retained_entries = Some(2); // the folders `k` and `g`
    let audience = relay_run_audience(label, &run).unwrap();
    let partial = logical_snapshot(&ctx, &audience, &Query::Inbox, &short);
    assert_eq!(partial.retained_limit, Some(ReadLimit::Bytes));
    assert!(snapshot.record_ack_complete(&snapshot.records[0]));
    let relay = relay_run_unread_deliveries(&ctx, label, &run, &limits);
    assert!(!relay.complete);
    assert!(!relay.receipts_unknown);
    assert_eq!(relay.unread.len(), 1);
    assert_eq!(relay.unread[0].message_id, "good");

    // A failed inventory open vetoes explicit ACK even for the live sidecar.
    use crate::mailbox_lifecycle::ack::{AckError, AckPlan};
    let common = r.main.join(".git");
    std::fs::File::create(common.join("aida/mail-lifecycle/retained/k2")).unwrap();
    let audience = relay_run_audience(label, &run).unwrap();
    let failed = logical_snapshot(&ctx, &audience, &Query::Inbox, &limits);
    assert!(failed.retained_open_error.is_some());
    assert_eq!(ids(&failed), ["good"]);
    assert!(matches!(
        AckPlan::prepare(&failed, Some(&common), &audience, &[&failed.records[0]]),
        Err(AckError::Partial)
    ));
}

// A retained folder whose names cannot be listed leaves the list partial.
// trace:BUG-2986 | ai:claude
#[test]
fn bug2986_an_unlistable_retained_folder_is_partial() {
    let r = repo();
    let folder = r.main.join(".git/aida/mail-lifecycle/retained/k/g/data");
    std::fs::create_dir_all(folder.join(DELIVERIES_DIR)).unwrap();
    let ctx = MailboxContext::resolve(&r.main, Some(&r.store)).unwrap();
    let limits = ReadLimits::explicit_read();
    let list = || seat_list_reads(&ctx, [("old", "advisor")].into(), &limits);
    assert!(!list().1, "listed");
    FAIL_RETAINED_LISTING.set(true);
    assert!(list().1, "d) a listing that failed");
}

// trace:BUG-3032 | ai:codex
fn bug_3032_put(root: &Path, n: usize, file_time: u64) {
    let id = format!("m{n}");
    put(
        root,
        &message(&id, "t", "advisor", 1_700_000_000_000 + n as i64 * 1000),
    );
    let path = root.join(format!(".aida/mailbox/{id}.json"));
    File::open(path)
        .unwrap()
        .set_modified(std::time::UNIX_EPOCH + Duration::from_secs(file_time))
        .unwrap();
}

fn bug_3032_limits(count: usize) -> ReadLimits {
    let mut limits = ReadLimits::passive(Duration::from_secs(60));
    limits.passive.as_mut().unwrap().files_left = count;
    limits
}

// trace:BUG-3032 | ai:codex
#[test]
fn bug_3032_late_retained_discovery_uses_full_deadline() {
    let r = repo();
    bug_3032_put(&r.main, 1, 1_700_000_000);
    let ctx = MailboxContext::resolve(&r.main, None).unwrap();
    let mut limits = bug_3032_limits(1);
    // Simulate 410 ms into the 500 ms window, then its exact endpoint.
    let passive = limits.passive.as_mut().unwrap();
    passive.cutoff = limits.deadline - Duration::from_millis(200);
    passive.retained_now = Some(limits.deadline - Duration::from_millis(90));
    let late = logical_snapshot(&ctx, &advisor(), &Query::Inbox, &limits);
    assert_eq!(late.unread_ids(), ["m1"]);
    limits.passive.as_mut().unwrap().retained_now = Some(limits.deadline);
    let expired = logical_snapshot(&ctx, &advisor(), &Query::Inbox, &limits);
    assert_eq!(expired.inspection_unknown_ids, ["m1"]);
    assert_eq!(expired.omission_note().as_deref(), Some("1 not checked"));
    assert!(expired.records.is_empty() && expired.unread_ids().is_empty());
    assert!(!expired.ack_eligible());
}

#[test]
fn bug_3032_salvage_unrelated_corruption() {
    let r = repo();
    bug_3032_put(&r.main, 1, 1_700_000_000);
    let dir = r.sib_a.join(".aida/mailbox");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("unrelated.json"), "bad").unwrap();
    let ctx = MailboxContext::resolve(&r.main, None).unwrap();
    let read = || logical_snapshot(&ctx, &advisor(), &Query::Inbox, &bug_3032_limits(2));
    assert_eq!(read().unread_ids(), ["m1"]);
    assert!(!read().complete());
    std::fs::create_dir(dir.join(".deliveries")).unwrap();
    std::fs::write(dir.join(".deliveries/m1.json"), "bad").unwrap();
    assert!(read().unread_ids().is_empty());
}

#[test]
fn bug_3032_skipped_replica_state() {
    let r = repo();
    let mut mail = message("m", "t", "advisor", 10);
    mail["subject"] = "original".into();
    put(&r.main, &mail);
    let ctx = MailboxContext::resolve(&r.main, Some(&r.store)).unwrap();
    let read = || logical_snapshot(&ctx, &advisor(), &Query::Inbox, &bug_3032_limits(1));
    mail["retracted"] = true.into();
    put(&r.sib_a, &mail);
    let redacted = read();
    assert_eq!(
        redacted.records,
        snap(&r.main, Some(&r.store), Query::Inbox).records
    );
    let visible = &redacted.records[0].message;
    assert!(visible.retracted && visible.body.is_empty() && visible.subject.is_none());
    assert_eq!(redacted.not_read, 0);
    mail["deleted"] = true.into();
    put_canonical(&r.store, &mail);
    assert!(read().records.is_empty());
    std::fs::write(r.sib_a.join(".aida/mailbox/m.json"), "bad").unwrap();
    std::fs::remove_file(r.store.join("mailbox/m.json")).unwrap();
    let failed = read();
    assert!(failed.records.is_empty());
    assert_eq!(failed.omission_note().as_deref(), Some("1 not read"));
}

#[test]
fn bug_3032_cutoff_keeps_newest_and_refuses_ack() {
    use crate::mailbox_lifecycle::ack::{AckError, AckPlan};
    let r = repo();
    for n in 0..10 {
        bug_3032_put(&r.main, n, 1_700_000_000 + n as u64);
    }
    let ctx = MailboxContext::resolve(&r.main, None).unwrap();
    let before = tree_listing(&r.main);
    let short = logical_snapshot(&ctx, &advisor(), &Query::Inbox, &bug_3032_limits(3));
    assert_eq!(ids(&short), ["m7", "m8", "m9"]);
    assert_eq!(short.unread_ids(), ["m7", "m8", "m9"]);
    assert_eq!(short.omission_note().as_deref(), Some("7 older not read"));
    assert!(!short.complete());
    assert_eq!(short.caught_up(), None);
    assert!(!short.live_sources_observed());
    assert!(matches!(
        AckPlan::prepare(
            &short,
            ctx.repository().map(|r| r.path()),
            &advisor(),
            &[&short.records[0]]
        ),
        Err(AckError::Partial)
    ));
    let full = snap(&r.main, None, Query::Inbox);
    assert!(full.complete());
    assert_eq!(full.unread_ids().len(), 10);
    assert_eq!(tree_listing(&r.main), before);

    // A future mtime sorts first, but cannot make an older envelope new.
    for n in [0, 1] {
        bug_3032_put(&r.main, n, 2_000_000_000);
    }
    let future = logical_snapshot(&ctx, &advisor(), &Query::Inbox, &bug_3032_limits(3));
    assert_eq!(ids(&future), ["m0", "m1", "m9"]);
    assert_eq!(future.omission_note().as_deref(), Some("7 not read"));
    let empty = logical_snapshot(&ctx, &advisor(), &Query::Inbox, &bug_3032_limits(0));
    assert_eq!(empty.omission_note().as_deref(), Some("10 not read"));
    assert_eq!(empty.caught_up(), None);
}

#[test]
fn bug_3032_unknown_time_first_and_equal_times_by_name() {
    let r = repo();
    for n in [2, 1] {
        bug_3032_put(&r.main, n, 1_700_000_000);
    }
    let dir = PinnedDir::open_root(&r.main.join(".aida/mailbox")).unwrap();
    // A listed name disappeared before its stat.
    let names = ["m2.json", "m1.json", "missing.json"].map(|n| n.as_bytes().to_vec());
    let files = message_files(&dir, names.to_vec(), true);
    assert_eq!(files[0].1, b"missing.json");
    assert_eq!(files[1].1, b"m1.json");
    let ctx = MailboxContext::resolve(&r.main, None).unwrap();
    let one = logical_snapshot(&ctx, &advisor(), &Query::Inbox, &bug_3032_limits(1));
    assert_eq!(ids(&one), ["m1"]);
    assert_eq!(one.omission_note().as_deref(), Some("1 older not read"));
}

#[test]
fn bug_3032_passive_matches_explicit_with_room() {
    let r = repo();
    let ctx = MailboxContext::resolve(&r.main, None).unwrap();
    let mut limits = bug_3032_limits(1000);
    limits.max_entries = 1000;
    for n in 0..2 {
        std::fs::create_dir_all(
            r.main
                .join(format!(".git/aida/mail-lifecycle/retained/k/g{n}/data")),
        )
        .unwrap();
    }
    let mut written = 0;
    for count in [0, 2, 1000] {
        for n in written..count {
            bug_3032_put(&r.main, n, 1_700_000_000 + n as u64);
        }
        written = count;
        let short = logical_snapshot(&ctx, &advisor(), &Query::Inbox, &limits);
        let full = snap(&r.main, None, Query::Inbox);
        assert!(short.complete() && full.complete(), "of {count}");
        assert_eq!(short.records, full.records);
        assert_eq!(short.unread_ids().len(), count);
        assert_eq!(short.omission_note(), None);
    }
}

#[test]
fn bug_3032_only_observed_deliveries_and_newest_receipts() {
    let r = repo();
    for n in 0..3 {
        bug_3032_put(&r.main, n, 1_700_000_000 + n as u64);
    }
    let sidecars = r.sib_a.join(".aida/mailbox/.deliveries");
    std::fs::create_dir_all(&sidecars).unwrap();
    std::fs::write(sidecars.join("m0.json"), b"bad").unwrap();
    let ctx = MailboxContext::resolve(&r.main, None).unwrap();
    let mut limits = bug_3032_limits(2);
    let short = logical_snapshot(&ctx, &advisor(), &Query::Inbox, &limits);
    assert_eq!(short.unread_ids(), ["m1", "m2"]);
    let recipient = RecipientUuid::parse("00000000-0000-0000-0000-000000000001").unwrap();
    let sidecar = DeliverySidecar::cohort("m1", "advisor", 10, &[recipient]);
    std::fs::write(
        sidecars.join("m1.json"),
        serde_json::to_vec(&sidecar).unwrap(),
    )
    .unwrap();
    let short = logical_snapshot(&ctx, &advisor(), &Query::Inbox, &limits);
    assert_eq!(short.unread_ids(), ["m2"]);

    // Only one receipt fits. The newest must get it.
    std::fs::remove_file(sidecars.join("m1.json")).unwrap();
    for id in ["m1", "m2"] {
        receipt(&r.main, "advisor", id, 9);
    }
    let inventory = list_worktrees(&r.main, &mut Budget::new(&limits)).unwrap();
    limits.max_discovery_bytes = inventory.len() as u64 + 1;
    for id in ["m1", "m2"] {
        limits.max_discovery_bytes +=
            std::fs::metadata(r.main.join(format!(".aida/mailbox/{id}.json")))
                .unwrap()
                .len();
    }
    let short = logical_snapshot(&ctx, &advisor(), &Query::Inbox, &limits);
    assert_eq!(ids(&short), ["m1", "m2"]);
    assert_eq!(short.inspection_unknown_ids, ["m1"]);
    assert!(matches!(
        short.records[1].read,
        ReadEvidence::Acknowledged { .. }
    ));
    assert!(short.unread_ids().is_empty());
}
