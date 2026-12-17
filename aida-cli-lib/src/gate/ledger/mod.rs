//! M1: one append-only gate ledger per change (PR/MR), in the primary
//! checkout's shared state — `<main>/.aida/gate-ledger/PR-<N>.jsonl`.
//!
//! The change is the only primary key. A spec ID is an index to changes
//! (`by-spec/<SPEC>.json`, a derived cache), never a second place state lives.
//! Every event names the head it was recorded at and the change's patch
//! identity, so a gate can tell "the same change on a moved base" from "new
//! code".
//!
//! One writer kind: uncontained AIDA on the primary side ([`store::append`]).
//! A contained seat cannot write `<main>/.aida/` (BUG-1929 / BUG-2218) and has
//! no route to the ledger of its own: a mailbox submission cannot prove which
//! seat sent it, since grant files are readable from every seat. Its verdict
//! stays in its seat clone until the uncontained launcher that started it
//! collects it ([`crate::gate::review_verdict::collect_standalone_verdict`]),
//! checking the PR binding and that launch's own child grant, and appends it
//! here. No verdict or hold state persists in a seat clone after collection.
//!
//! Slice 1 carried review verdicts; slice 2 makes the ledger their only
//! writer and adds merge holds ([`hold`]). The legacy `.aida/review-verdicts/`
//! and `.aida/merge-holds/` files are read through ([`legacy`]) and preserved
//! verbatim in a `legacy-imported` event on a change's first ledger write;
//! nothing here writes or deletes them.
// trace:STORY-b6b1278890774ef993d2ebc327862470-080 | ai:claude
// mandate-gate

// trace:BUG-2531 | ai:claude — write-ahead spec-to-change bindings.
pub(crate) mod bindings;
// trace:BUG-2403 | ai:claude
pub(crate) mod checked;
pub(crate) mod event;
pub(crate) mod head_moves;
pub(crate) mod hold;
pub(crate) mod legacy;
// trace:STORY-2324 | ai:claude — the one-time spec_key rewrite.
pub(crate) mod migrate;
pub(crate) mod project;
pub(crate) mod store;

use std::path::{Path, PathBuf};

pub(crate) use crate::gate::canon::GateSpec;
pub(crate) use event::{EventBody, GateEvent};

/// The forge's name for a change: a GitHub pull request or a GitLab merge
/// request.
// trace:STORY-b6b1278890774ef993d2ebc327862470-080 | ai:claude
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum ChangeForge {
    Pr,
    Mr,
}

/// The ledger's primary key: forge kind plus number, spelled `PR-<N>` /
/// `MR-<N>`.
// trace:STORY-b6b1278890774ef993d2ebc327862470-080 | ai:claude
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) struct ChangeKey {
    pub forge: ChangeForge,
    pub number: u64,
}

impl From<u64> for ChangeKey {
    fn from(number: u64) -> Self {
        Self::pr(number)
    }
}

impl ChangeKey {
    pub(crate) fn pr(number: u64) -> Self {
        Self {
            forge: ChangeForge::Pr,
            number,
        }
    }

    /// `PR-7` / `pr-7` / `MR-7`; anything else (a spec ID) is not a change.
    pub(crate) fn parse(raw: &str) -> Option<Self> {
        let raw = raw.trim().to_ascii_uppercase();
        let (forge, digits) = if let Some(d) = raw.strip_prefix("PR-") {
            (ChangeForge::Pr, d)
        } else if let Some(d) = raw.strip_prefix("MR-") {
            (ChangeForge::Mr, d)
        } else {
            return None;
        };
        if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        Some(Self {
            forge,
            number: digits.parse().ok()?,
        })
    }

    pub(crate) fn as_key(&self) -> String {
        let prefix = match self.forge {
            ChangeForge::Pr => "PR",
            ChangeForge::Mr => "MR",
        };
        format!("{prefix}-{}", self.number)
    }
}

/// `<root>/.aida/gate-ledger`.
pub(crate) fn ledger_dir(root: &Path) -> PathBuf {
    root.join(".aida").join("gate-ledger")
}

/// The checkout whose ledger `start` shares: the main checkout of a linked
/// worktree (read from git's files, no subprocess) or of a verified seat
/// clone. An unverified seat clone is refused rather than given a ledger of
/// its own: a worktree-local gate store is exactly what AC5 removes.
///
/// Memoised per process like `hold_store_root`: readers call this inside
/// per-spec loops, and resolving a seat clone lists leases. A refusal is
/// never memoised, so a clone resolves afresh once its lease verifies.
// trace:STORY-b6b1278890774ef993d2ebc327862470-080 | ai:claude
pub(crate) fn store_root(start: &Path) -> std::io::Result<PathBuf> {
    use std::collections::HashMap;
    use std::sync::{Mutex, OnceLock};
    static MEMO: OnceLock<Mutex<HashMap<PathBuf, PathBuf>>> = OnceLock::new();
    let memo = MEMO.get_or_init(Default::default);
    if let Some(hit) = memo.lock().ok().and_then(|m| m.get(start).cloned()) {
        return Ok(hit);
    }
    let resolved = match crate::seat_clone::main_for(start) {
        crate::seat_clone::MainFor::Unverified(clone) => {
            return Err(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                format!(
                    "{} is a seat clone that does not verify against its main checkout; refusing to resolve its gate ledger",
                    clone.display()
                ),
            ))
        }
        crate::seat_clone::MainFor::Verified(main) => main,
        // A root with no `.git` stays unmemoised, as in `hold_store_root`.
        crate::seat_clone::MainFor::NotAClone
            if std::fs::symlink_metadata(start.join(".git")).is_err() =>
        {
            return Ok(start.to_path_buf())
        }
        crate::seat_clone::MainFor::NotAClone => {
            crate::gate::merge_hold_core::hold_store_root(start)
        }
    };
    if let Ok(mut m) = memo.lock() {
        m.insert(start.to_path_buf(), resolved.clone());
    }
    Ok(resolved)
}

/// Whether this process runs in a contained seat, which never writes the
/// gate ledger (its launcher collects what it records). The gate's verdict
/// writer asks here, beside the rule it enforces.
// trace:STORY-b6b1278890774ef993d2ebc327862470-080 | ai:claude
pub(crate) fn contained() -> bool {
    crate::session::process_contained()
}

/// What recording an event did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Delivered {
    /// Appended to the ledger.
    Appended,
    /// The ledger already held this record.
    Unchanged,
}

/// Record one event from `start` (any checkout sharing the ledger). A
/// contained caller is refused: only uncontained primary-side code writes
/// the ledger.
// trace:STORY-b6b1278890774ef993d2ebc327862470-080 | ai:claude
pub(crate) fn record_event(start: &Path, event: GateEvent) -> std::io::Result<Delivered> {
    if crate::session::process_contained() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            "a contained seat cannot write the gate ledger; the launcher that started it collects its verdict",
        ));
    }
    store::append_one(&store_root(start)?, event)
}

#[cfg(test)]
thread_local! {
    /// BUG-2564 test seam: fail the next deferred-finding delivery on this
    /// thread after its pending barrier is written.
    // trace:BUG-2564 | ai:claude
    pub(crate) static FAIL_NEXT_FINDING_DELIVERY: std::cell::Cell<bool> =
        const { std::cell::Cell::new(false) };
}

/// The single verdict writer (M1 slice 2): append `record` to the gate
/// ledger for the key its canonical path names
/// (`<root>/.aida/review-verdicts/<KEY>.json`). A change key lands on that
/// change, indexed by `spec` when given. A spec key lands on the spec's most
/// recent indexed change; a spec no change has been recorded against yet
/// lands on its unbound entry ([`store::append_unbound`]), read with the
/// spec's change-bound records. No legacy file is written. A spec key read
/// from the path is resolved here, the one place it enters (STORY-2324 E2).
// trace:STORY-b6b1278890774ef993d2ebc327862470-080 | ai:claude
// trace:STORY-2324 | ai:claude
pub(crate) fn record_verdict_at(
    path: &Path,
    record: &crate::gate::review_verdict::JsonObj,
    spec: Option<&GateSpec>,
) -> std::io::Result<Delivered> {
    use crate::findings_gate::FindingsDelivery;
    // trace:STORY-2698 | ai:codex
    // Persist the complete retry payload before touching the sweep. A crash or
    // failed store transaction leaves a delivery-pending barrier (not a review
    // refusal); repeating the record retries
    // delivery using the sink's locked source/hash deduplication.
    let mut normalized = record.clone();
    if let Some(word) = crate::gate::review_verdict::disposition_verdict(record).canonical() {
        normalized.insert("verdict".into(), word.into());
    }
    let record = &normalized;
    let parsed = crate::gate::review_verdict::parse_recorded_verdict(
        &serde_json::Value::Object(record.clone()).to_string(),
    );
    // trace:TASK-3814 | ai:codex
    // A mixed review still files its deferred observations. Persist the refusal
    // first; a failed delivery must never expose an approval or lose its retry input.
    let (root, key) = crate::gate::review_verdict::canonical_verdict_key(path)
        .ok_or_else(|| std::io::Error::other("review has no canonical verdict key"))?;
    let policy = crate::gate::kernel_deps::review_blocking::findings_delivery(&root);
    let pending_error = |e| {
        std::io::Error::other(format!(
            "deferred findings pending: {e:#}; retry review record"
        ))
    };
    if !matches!(policy, Ok((false, false))) {
        if let Some(verdict) = parsed.as_ref().filter(|v| !v.kind.approves()) {
            let metadata = record
                .get("finding_dispositions")
                .and_then(|v| v.as_array());
            let deferred: Vec<String> = verdict
                .findings
                .iter()
                .enumerate()
                .filter(|(i, _)| {
                    metadata
                        .and_then(|m| m.get(*i))
                        .is_some_and(crate::gate::review_verdict::finding_is_deferred)
                })
                .map(|(_, text)| text.clone())
                .collect();
            if !deferred.is_empty() {
                let delivered = record_verdict_at_inner(path, record, spec, None)?;
                let policy = policy.map_err(pending_error)?;
                let store_path = crate::detect_distributed_store_from(&root).ok_or_else(|| {
                    std::io::Error::other("deferred findings pending: no canonical store")
                })?;
                let mut followups = verdict.clone();
                followups.kind = crate::gate::review_verdict::VerdictKind::Approved;
                followups.findings = deferred;
                followups.inherited_findings = false;
                crate::findings_gate::emit_verdict_findings(
                    &root,
                    &store_path,
                    spec.map(|s| s.label.as_str()).unwrap_or(&key),
                    FindingsDelivery::Resolved(policy),
                    None,
                    &followups,
                )
                .map_err(pending_error)?;
                return Ok(delivered);
            }
        }
    }
    if let Some(mut verdict) = parsed.filter(|v| v.kind.approves() && !v.findings.is_empty()) {
        // Inherited deferred findings still need durable delivery if an earlier
        // approval attempt failed. Hash deduplication makes retries harmless.
        verdict.inherited_findings = false;
        let (root, key) = crate::gate::review_verdict::canonical_verdict_key(path)
            .ok_or_else(|| std::io::Error::other("approval has no canonical verdict key"))?;
        let source = spec.map(|s| s.label.as_str()).unwrap_or(&key);
        let mut pending = record.clone();
        // Explicit delivery state: readiness blocks, refusal history skips it.
        pending.insert("sweep_pending".into(), true.into());
        pending.insert("verdict".into(), "request-changes".into());
        record_verdict_at_inner(path, &pending, spec, None)?;
        // trace:BUG-2564 | ai:claude — a one-shot, thread-local test fault:
        // the barrier is durable and the delivery fails, as in production.
        #[cfg(test)]
        if FAIL_NEXT_FINDING_DELIVERY.with(|f| f.replace(false)) {
            return Err(std::io::Error::other(
                "deferred findings pending: injected test failure; retry review record after recovery",
            ));
        }
        let store = crate::detect_distributed_store_from(&root).ok_or_else(|| {
            std::io::Error::other(
                "deferred findings pending: no canonical store; retry review record after recovery",
            )
        })?;
        let route = FindingsDelivery::Resolved(policy.map_err(pending_error)?);
        crate::findings_gate::emit_verdict_findings(&root, &store, source, route, None, &verdict)
            .map_err(pending_error)?;
        let mut delivered = record.clone();
        delivered.insert("sweep_pending".into(), false.into());
        delivered.insert("verdict".into(), "approved".into());
        return record_verdict_at_inner(path, &delivered, spec, Some(&pending));
    }
    record_verdict_at_inner(path, record, spec, None)
}

// trace:STORY-2698 | ai:codex
fn append_review_delivery(
    root: &Path,
    change: ChangeKey,
    record: &crate::gate::review_verdict::JsonObj,
    spec: Option<&GateSpec>,
    pending: Option<&crate::gate::review_verdict::JsonObj>,
) -> std::io::Result<Delivered> {
    let event = event::verdict_event(root, change, record, spec);
    if let Some(pending) = pending {
        let pending = event::verdict_event(root, change, pending, spec);
        let appended = store::append_delivered(root, change, vec![event], &[pending])?;
        Ok(if appended.is_empty() {
            Delivered::Unchanged
        } else {
            Delivered::Appended
        })
    } else {
        store::append_one(root, event)
    }
}

// trace:STORY-2698 | ai:codex
fn record_verdict_at_inner(
    path: &Path,
    record: &crate::gate::review_verdict::JsonObj,
    spec: Option<&GateSpec>,
    pending: Option<&crate::gate::review_verdict::JsonObj>,
) -> std::io::Result<Delivered> {
    let (root, key) =
        crate::gate::review_verdict::canonical_verdict_key(path).ok_or_else(|| {
            std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                format!("{} is not a verdict key path", path.display()),
            )
        })?;
    if crate::session::process_contained() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            "a contained seat cannot write the gate ledger; the launcher that started it collects its verdict",
        ));
    }
    let store = store_root(&root)?;
    if let Some(change) = ChangeKey::parse(&key) {
        if let Some(spec) = spec {
            store::bind_unbound(&store, spec, change)?;
        }
        let delivered = append_review_delivery(&store, change, record, spec, pending)?;
        // trace:STORY-2492 | ai:codex
        // The verdict is durable: publication failure is a reported pending state.
        let labels = spec.map(|s| vec![s.label.clone()]).unwrap_or_default();
        if record.get("sweep_pending").and_then(|v| v.as_bool()) != Some(true) {
            super::review_publication::publish_reported(&store, change, record, &labels);
        }
        return Ok(delivered);
    }
    let spec = GateSpec::resolve(&root, &key);
    // trace:BUG-2517 | ai:codex
    let changes = if record.get("change_binding").and_then(|v| v.as_str()) == Some("unbound") {
        Vec::new()
    } else {
        project::changes_for_spec(&store, &spec.label)
    };
    match changes.last() {
        Some(change) => {
            let result = append_review_delivery(&store, *change, record, Some(&spec), pending)?;
            if record.get("sweep_pending").and_then(|v| v.as_bool()) != Some(true) {
                super::review_publication::publish_reported(
                    &store,
                    *change,
                    record,
                    &[spec.label.clone()],
                );
            }
            Ok(result)
        }
        None => match pending {
            Some(pending) => store::append_unbound_expected(&store, &spec, record, Some(pending)),
            None => store::append_unbound(&store, &spec, record),
        },
    }
}

/// A verdict file written outside the record path (the review skill's
/// heredoc) at a canonical verdict path: append it to the ledger as it
/// stands ([`record_verdict_at`]). The file is the skill's hand-off and is
/// left as written. A contained caller records nothing: its launcher collects.
// trace:STORY-b6b1278890774ef993d2ebc327862470-080 | ai:claude
pub(crate) fn adopt_verdict_file(
    path: &Path,
    record: &crate::gate::review_verdict::JsonObj,
) -> std::io::Result<()> {
    if crate::session::process_contained()
        || crate::gate::review_verdict::canonical_verdict_key(path).is_none()
    {
        return Ok(());
    }
    record_verdict_at(path, record, None).map(|_| ())
}

/// A collected standalone verdict: the reviewer's record for `change`, then
/// one record per spec the PR credits, appended from the launcher's side in
/// one locked write. Returns how many events were new.
// trace:STORY-b6b1278890774ef993d2ebc327862470-080 | ai:claude
// trace:STORY-2324 | ai:claude
pub(crate) fn record_collected_verdict(
    launcher_root: &Path,
    change: ChangeKey,
    record: &crate::gate::review_verdict::JsonObj,
    spec_records: &[(GateSpec, crate::gate::review_verdict::JsonObj)],
) -> std::io::Result<usize> {
    if crate::session::process_contained() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            "a contained seat cannot collect a verdict onto the gate ledger",
        ));
    }
    let root = store_root(launcher_root)?;
    // trace:STORY-2698 | ai:codex
    let normalize = |body: &crate::gate::review_verdict::JsonObj| {
        let mut body = body.clone();
        if let Some(word) = super::review_verdict::disposition_verdict(&body).canonical() {
            body.insert("verdict".into(), word.into());
        }
        body
    };
    let record = normalize(record);
    let spec_records: Vec<_> = spec_records
        .iter()
        .map(|(spec, body)| (spec.clone(), normalize(body)))
        .collect();
    let policy = crate::gate::kernel_deps::review_blocking::findings_delivery(launcher_root);
    let consider_deferred = !matches!(policy, Ok((false, false)));
    let needs_delivery = |body: &crate::gate::review_verdict::JsonObj| {
        super::review_verdict::parse_recorded_verdict(
            &serde_json::Value::Object(body.clone()).to_string(),
        )
        .and_then(|mut v| {
            if consider_deferred && !v.kind.approves() {
                let metadata = body.get("finding_dispositions").and_then(|v| v.as_array());
                v.findings = v
                    .findings
                    .into_iter()
                    .enumerate()
                    .filter(|(i, _)| {
                        metadata
                            .and_then(|m| m.get(*i))
                            .is_some_and(super::review_verdict::finding_is_deferred)
                    })
                    .map(|(_, text)| text)
                    .collect();
                v.kind = super::review_verdict::VerdictKind::Approved;
            }
            v.inherited_findings = false;
            (v.kind.approves() && !v.findings.is_empty()).then_some(v)
        })
    };
    let mut pending_events = None;
    if needs_delivery(&record).is_some()
        || spec_records
            .iter()
            .any(|(_, b)| needs_delivery(b).is_some())
    {
        let pending = |body: &crate::gate::review_verdict::JsonObj| {
            let mut body = body.clone();
            // Explicit delivery state, including the same handoff origin.
            body.insert("sweep_pending".into(), true.into());
            body.insert("verdict".into(), "request-changes".into());
            body
        };
        let mut events = vec![event::verdict_event(&root, change, &pending(&record), None)];
        for (spec, body) in &spec_records {
            events.push(event::verdict_event(
                &root,
                change,
                &pending(body),
                Some(spec),
            ));
        }
        store::append(&root, change, events.clone())?;
        pending_events = Some(events);
        let policy = policy.map_err(|e| {
            std::io::Error::other(format!(
                "deferred findings pending: {e:#}; retry collection"
            ))
        })?;
        let store_path = crate::detect_distributed_store_from(launcher_root).ok_or_else(|| {
            std::io::Error::other(
                "deferred findings pending: canonical store unavailable; retry collection",
            )
        })?;
        // Change-keyed evidence is retained too: source-specific findings can
        // differ from the overall PR record.
        let overall_source = if consider_deferred {
            spec_records
                .first()
                .map(|(s, _)| s.label.clone())
                .unwrap_or_else(|| change.as_key())
        } else {
            change.as_key()
        };
        let sources = std::iter::once((overall_source, &record)).chain(
            spec_records
                .iter()
                .map(|(spec, body)| (spec.label.clone(), body)),
        );
        for (source, body) in sources {
            if let Some(verdict) = needs_delivery(body) {
                crate::findings_gate::emit_verdict_findings(
                    launcher_root,
                    &store_path,
                    &source,
                    crate::findings_gate::FindingsDelivery::Resolved(policy),
                    None,
                    &verdict,
                )
                .map_err(|e| {
                    std::io::Error::other(format!(
                        "deferred findings pending: {e:#}; retry collection"
                    ))
                })?;
            }
        }
    }
    let record = &record;
    let spec_records = &spec_records;
    for (spec, _) in spec_records {
        store::bind_unbound(&root, spec, change)?;
    }
    let mut events = vec![event::verdict_event(&root, change, record, None)];
    for (spec, body) in spec_records {
        events.push(event::verdict_event(&root, change, body, Some(spec)));
    }
    let appended = match pending_events {
        Some(pending) => store::append_delivered(&root, change, events, &pending)?,
        None => store::append(&root, change, events)?,
    };
    // trace:STORY-2492 | ai:codex — collector publishes only after its local checks;
    // the appended verdict stands even when the publication stays pending.
    super::review_publication::publish_reported(
        &root,
        change,
        record,
        &spec_records
            .iter()
            .map(|(spec, _)| spec.label.clone())
            .collect::<Vec<_>>(),
    );

    Ok(appended
        .iter()
        .filter(|e| e.verdict_record().is_some())
        .count())
}

/// AC2: a change was opened for `specs`: bind each spec's unbound
/// (pre-change) verdicts to it ([`store::bind_unbound`]), so the change is
/// the one key that answers for them. Best effort, from `start` (any
/// checkout sharing the ledger); a contained seat binds nothing.
// trace:STORY-b6b1278890774ef993d2ebc327862470-080 | ai:claude
// trace:STORY-2324 | ai:claude
pub(crate) fn bind_specs(start: &Path, change: ChangeKey, specs: &[GateSpec]) {
    if crate::session::process_contained() {
        return;
    }
    let Ok(root) = store_root(start) else {
        return;
    };
    for spec in specs {
        if let Err(e) = store::bind_unbound(&root, spec, change) {
            eprintln!(
                "warning: could not bind {}'s recorded verdicts to {}: {e}",
                spec.label,
                change.as_key()
            );
        }
    }
}

/// AC2's open-change hook, the one way production code opens a change: open
/// `req` through `forge`, then bind `specs`' pre-change verdicts to the
/// opened change ([`bind_specs`], from `start`). A forge that opens no
/// numbered change (`id == 0`) binds nothing. Ship, the orchestrator, the
/// drain cluster, the train and queue recover all open through here, so a
/// spec verdict recorded before the PR reads under the PR whichever path
/// opened it.
// trace:STORY-b6b1278890774ef993d2ebc327862470-080 | ai:claude
pub(crate) fn open_change_bound(
    forge: &dyn crate::forge::Forge,
    start: &Path,
    req: crate::forge::OpenChange,
    specs: &[String],
) -> anyhow::Result<crate::forge::ChangeRef> {
    open_change_bound_with_riders(forge, start, req, specs, &[], &mut || Ok(()), &mut |_| {
        Ok(())
    })
}

/// The open changes that count as `ids`' spec, each with the field that made
/// it count. A change stacked on the branch of a rider or of another listed
/// change that claims the spec is dropped, unless it sits in a base cycle;
/// so is one whose title claims other specs only. Without a title claim group
/// the branch name decides; a change with neither title nor branch counts as
/// `unknown`. The change on `published` is never dropped. `ids: None` (the
/// spec's IDs could not be read) counts every change.
// trace:BUG-2852 | ai:claude
fn counted_open_changes(
    changes: &[crate::forge::ChangeRef],
    ids: Option<&[String]>,
    published: &str,
    riders: &[u64],
) -> Vec<(crate::forge::ChangeRef, &'static str)> {
    let Some(ids) = ids else {
        return changes.iter().map(|c| (c.clone(), "unknown")).collect();
    };
    let names = |id: &String| {
        ids.iter()
            .any(|own| aida_core::id_identity::same_id(own, id))
    };
    let claim = |c: &crate::forge::ChangeRef| {
        let title = c.title.as_deref().filter(|t| !t.trim().is_empty());
        let mut claimed = Vec::new();
        if let Some(title) = title {
            crate::pr_lookup::push_paren_spec_ids_from_line(title, &mut claimed);
            claimed.extend(crate::pr_lookup::refs_spec_ids_in_text(title));
        }
        if !claimed.is_empty() {
            return claimed.iter().any(names).then_some("title");
        }
        if ids
            .iter()
            .any(|id| crate::pr_lookup::branch_name_references_spec(&c.branch, id))
        {
            return Some("branch");
        }
        title.is_none().then_some("unknown")
    };
    // A child is stacked only on a parent that is itself this spec's change:
    // a rider, or a change whose title or branch claims the spec. A parent
    // that merely mentions the spec (or claims nothing) does not hide it.
    // trace:BUG-2852 | ai:claude
    let ours = |o: &crate::forge::ChangeRef| {
        riders.contains(&o.id) || matches!(claim(o), Some("title" | "branch"))
    };
    let parent = |c: &crate::forge::ChangeRef| {
        changes
            .iter()
            .find(|o| !c.base.is_empty() && o.id != c.id && o.branch == c.base && ours(o))
    };
    // A child is dropped only when its parent chain reaches a counted root: a
    // change of this spec with no such parent, a rider or the published
    // branch, or a cycle it is not part of. A change inside a base cycle
    // counts. trace:BUG-2852 | ai:claude
    let stacked = |c: &crate::forge::ChangeRef| {
        let (mut seen, mut cur) = (std::collections::HashSet::from([c.id]), c);
        while let Some(p) = parent(cur) {
            if !seen.insert(p.id) {
                return p.id != c.id; // a cycle: stacked only when `c` is outside it
            }
            if riders.contains(&p.id) || p.branch == published {
                return true;
            }
            cur = p;
        }
        cur.id != c.id
    };
    changes
        .iter()
        .filter_map(|c| {
            let field = claim(c);
            if c.branch == published {
                return Some((c.clone(), field.unwrap_or("branch")));
            }
            field.filter(|_| !stacked(c)).map(|f| (c.clone(), f))
        })
        .collect()
}

// trace:BUG-2451 | ai:codex — train riders remain open until the train lands.
pub(crate) fn open_change_bound_with_riders(
    forge: &dyn crate::forge::Forge,
    start: &Path,
    req: crate::forge::OpenChange,
    specs: &[String],
    riders: &[u64],
    before_create: &mut dyn FnMut() -> anyhow::Result<()>,
    // Runs once the change exists, before the binding calls below touch the
    // forge, so a caller can make the opened number durable first.
    // trace:BUG-2789 | ai:claude
    on_opened: &mut dyn FnMut(&crate::forge::ChangeRef) -> anyhow::Result<()>,
) -> anyhow::Result<crate::forge::ChangeRef> {
    // trace:BUG-2451 | ai:codex — all AIDA publication paths use this boundary.
    let branch = req.branch.clone();
    let mut existing = None;
    for spec in specs {
        // trace:BUG-2852 | ai:claude — count claims and non-stacked changes only.
        let ids = crate::pr_lookup::pr_spec_association_ids(start, spec)
            .ok()
            .filter(|ids| !ids.is_empty());
        let found = forge.open_changes_for_spec(spec)?;
        let changes: Vec<_> = counted_open_changes(&found, ids.as_deref(), &req.branch, riders)
            .into_iter()
            .filter(|(change, _)| change.branch == req.branch || !riders.contains(&change.id))
            .collect();
        let named = |(c, field): &(crate::forge::ChangeRef, &str)| {
            format!("#{} on `{}` (matched by {field})", c.id, c.branch)
        };
        if changes.len() > 1 {
            anyhow::bail!(
                "{spec} has multiple open changes: {}; resolve duplicates before publication",
                changes.iter().map(named).collect::<Vec<_>>().join(", ")
            );
        }
        for entry in changes {
            let change = entry.0.clone();
            if change.branch != req.branch {
                anyhow::bail!("{spec} already has open change {}; refusing a second change from `{}`. Continue the existing branch.", named(&entry), req.branch);
            }
            if existing
                .as_ref()
                .is_some_and(|prior: &crate::forge::ChangeRef| prior.id != change.id)
            {
                anyhow::bail!(
                    "credited specs belong to different open changes; refusing publication"
                );
            }
            existing = Some(change);
        }
    }
    let change = match existing {
        Some(change) => change,
        None => {
            // trace:BUG-2847 | ai:codex
            before_create()?;
            forge.open_change(req)?
        }
    };
    let recorded = on_opened(&change);
    if change.id != 0 {
        bind_specs(
            start,
            ChangeKey::pr(change.id),
            &GateSpec::resolve_all(start, specs),
        );
        // trace:STORY-2492 | ai:claude — author sessions bind to the opened
        // branch's pushed tip (not `start`'s HEAD); a failure is reported,
        // never a failed open, because the PR already exists.
        super::review_publication::publish_change_authorship(
            start,
            ChangeKey::pr(change.id),
            &branch,
            specs,
        );
    }
    recorded?;
    Ok(change)
}

/// AC2's adopt hook: a change opened outside aida (`gh pr create`, or a
/// raced drive) and adopted by number binds `specs`' pre-change verdicts
/// exactly as [`open_change_bound`] would have. Binding is idempotent, so
/// adopting a change aida already bound adds nothing.
// trace:STORY-b6b1278890774ef993d2ebc327862470-080 | ai:claude
pub(crate) fn adopt_change_bound(start: &Path, id: u64, branch: &str, specs: &[String]) -> u64 {
    if id != 0 {
        bind_specs(
            start,
            ChangeKey::pr(id),
            &GateSpec::resolve_all(start, specs),
        );
        // trace:STORY-2492 | ai:claude — a push to an adopted change is a new head.
        super::review_publication::publish_change_authorship(
            start,
            ChangeKey::pr(id),
            branch,
            specs,
        );
    }
    id
}

#[cfg(test)]
#[path = "tests.rs"]
mod tests;
