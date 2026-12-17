//! Preserve retry evidence without claiming completion or releasing leases.
// trace:BUG-2549 | ai:codex
use crate::gate::canon::{Resolution, Snapshot, SnapshotError};
use aida_core::conflict::{set_status_recorded, LANE_RECOVERY_AUTHOR};
use aida_core::id_identity::id_key;
use aida_core::node_alias::resolve_literal_first_opt;
use aida_core::{Comment, RequirementStatus, Storage};
use anyhow::{Context, Result};
use std::cell::OnceCell;
use std::path::Path;

type ClaimSnapshot = OnceCell<Result<Snapshot, SnapshotError>>;

pub(crate) fn reconcile(root: &Path, spec: &str, branch: &str, head: Option<&str>) -> Result<()> {
    let storage = storage_for(root)?;
    reconcile_in(root, &storage, spec, branch, head)
}

// Queue callers already selected their store (including an explicit --file).
// trace:BUG-2549 | ai:codex
pub(crate) fn reconcile_in(
    root: &Path,
    storage: &Storage,
    spec: &str,
    branch: &str,
    head: Option<&str>,
) -> Result<()> {
    let leases = crate::leases::list_leases_strict_all(root).map_err(anyhow::Error::msg)?;
    let observed_head = match head {
        Some(head) => Some(head.to_owned()),
        None => exit_head(root, branch, &leases)?,
    };
    reconcile_observed_in(root, storage, spec, branch, observed_head.as_deref())
}

// An explicit unknown head must stay unknown after the source tree is gone.
// trace:BUG-2549 | ai:codex
pub(crate) fn reconcile_observed(
    root: &Path,
    spec: &str,
    branch: &str,
    head: Option<&str>,
) -> Result<()> {
    let storage = storage_for(root)?;
    reconcile_observed_in(root, &storage, spec, branch, head)
}

// trace:BUG-2549 | ai:codex
fn reconcile_observed_in(
    root: &Path,
    storage: &Storage,
    spec: &str,
    branch: &str,
    head: Option<&str>,
) -> Result<()> {
    // Exit facts must survive unavailable forge evidence and source teardown.
    storage
        .update_atomically(|store| {
            if let Ok(Some(req)) = store.get_requirement_unambiguous_mut(spec) {
                let note = format!(
                    "Lane exit evidence: retained branch `{branch}` at head `{}`.",
                    head.unwrap_or("unavailable")
                );
                if !req.comments.iter().any(|comment| comment.content == note) {
                    req.add_comment(Comment::new(LANE_RECOVERY_AUTHOR.into(), note));
                }
            }
        })
        .context("failed to persist captured lane exit evidence before forge discovery")?;
    let forge = crate::forge::forge_for_open_change(root);
    // Failed/unknown forge observations must never be treated as absence.
    if !forge.open_changes_for_spec(spec)?.is_empty()
        || !matches!(
            forge.change_for_branch(branch)?,
            crate::forge::ChangeLookup::NoChange
        )
    {
        return Ok(());
    }
    let veto = crate::punt::signal_path(root, spec).try_exists()?
        || crate::punt::hold_signal_path(root, spec).try_exists()?;
    storage.update_atomically(|store| {
        // Re-read under the store writer lock: a new launch persists its lease
        // before claiming In Progress, so a completed claim cannot be reset
        // using the earlier head-discovery snapshot.
        let leases = match crate::leases::list_leases_strict_all(root) {
            Ok(leases) => leases,
            Err(error) => {
                eprintln!("warning: lane recovery retained {spec}: {error}");
                return;
            }
        };
        let claim_snapshot = ClaimSnapshot::new();
        let held = shared_claim_holds(root, storage, store, spec, &claim_snapshot).unwrap_or(true)
            || veto
            || leases.iter().any(|lease| {
                lease.branch == branch
                    || store
                        .get_requirement_by_spec_id(&lease.scope)
                        .zip(store.get_requirement_by_spec_id(spec))
                        .is_some_and(|(a, b)| a.id == b.id)
                    || lease.scope.eq_ignore_ascii_case(spec)
            });
        if let Ok(Some(req)) = store.get_requirement_unambiguous_mut(spec) {
            apply(req, branch, head, held);
        }
    })?;
    Ok(())
}

// Refs merges can arrive through an ordinary pull, with their head branch
// already deleted. Record the merge evidence without inventing a branch/head.
// trace:BUG-2549 | ai:codex
pub(crate) fn reconcile_reference(root: &Path, spec: &str, merge: &str) -> Result<()> {
    let storage = storage_for(root)?;
    reconcile_reference_in(root, &storage, spec, merge)
}

// Pull already pins the selected store, including legacy YAML stores.
// trace:BUG-2549 | ai:codex
pub(crate) fn reconcile_reference_in(
    root: &Path,
    storage: &Storage,
    spec: &str,
    merge: &str,
) -> Result<()> {
    // trace:BUG-2593 | ai:codex
    let load_phase = crate::store_push_pull::PullPhase::start("Refs recovery load");
    let snapshot = storage.load()?;
    drop(load_phase);
    reconcile_references_in(
        root,
        storage,
        &snapshot,
        &[(spec.to_string(), merge.to_string())]
            .into_iter()
            .collect(),
    )
}

// One snapshot, one forge collection and one writer transaction per scan.
// Live lease/claim/status checks remain inside the writer boundary.
// trace:BUG-2593 | ai:codex
pub(crate) fn reconcile_references_in(
    root: &Path,
    storage: &Storage,
    snapshot: &aida_core::RequirementsStore,
    references: &std::collections::BTreeMap<String, String>,
) -> Result<()> {
    let mut eligible = Vec::new();
    for (spec, merge) in references {
        if let Some(req) = snapshot.get_requirement_unambiguous(spec)? {
            if req.status == RequirementStatus::InProgress {
                eligible.push((spec.clone(), merge.clone(), req.id));
            }
        }
    }
    if eligible.is_empty() {
        return Ok(());
    }
    let _phase = crate::store_push_pull::PullPhase::start("completion Refs recovery");
    let forge_phase = crate::store_push_pull::PullPhase::start("Refs recovery forge");
    let forge = crate::forge::forge_for_open_change(root);
    let specs: Vec<_> = eligible.iter().map(|(spec, _, _)| spec.clone()).collect();
    let open = if forge.kind() == crate::forge::ForgeKind::GitHub {
        crate::pr_lookup::reference_specs_with_open_prs(root, &specs, snapshot)?
    } else {
        let mut open = std::collections::HashSet::new();
        for spec in &specs {
            if !forge.open_changes_for_spec(spec)?.is_empty() {
                open.insert(spec.clone());
            }
        }
        open
    };
    drop(forge_phase);
    let mut ready = Vec::new();
    for (spec, merge, id) in eligible {
        if !open.contains(&spec) {
            let veto = crate::punt::signal_path(root, &spec).try_exists()?
                || crate::punt::hold_signal_path(root, &spec).try_exists()?;
            if !veto {
                ready.push((spec, merge, id));
            }
        }
    }
    if ready.is_empty() {
        return Ok(());
    }
    let _update_phase = crate::store_push_pull::PullPhase::start(
        "Refs recovery update_atomically (including writer-lock wait)",
    );
    let wait_phase = crate::store_push_pull::PullPhase::start(
        "Refs recovery writer-lock wait/store preparation",
    );
    storage.update_atomically(|store| {
        drop(wait_phase);
        let leases = match crate::leases::list_leases_strict_all(root) {
            Ok(leases) => leases,
            Err(error) => {
                eprintln!("warning: lane recovery retained references: {error}");
                return;
            }
        };
        let claim_snapshot = ClaimSnapshot::new();
        for (spec, merge, id) in &ready {
            let held = shared_claim_holds(root, storage, store, spec, &claim_snapshot).unwrap_or(true)
                || crate::punt::signal_path(root, spec).try_exists().unwrap_or(true)
                || crate::punt::hold_signal_path(root, spec).try_exists().unwrap_or(true)
                || local_lease_holds(store, spec, id, leases.iter().map(|lease| lease.scope.as_str()));
            if let Ok(Some(req)) = store.get_requirement_unambiguous_mut(spec) {
                if req.id == *id && req.status == RequirementStatus::InProgress && !held {
                    let note = format!("Reference merge `{merge}` left unfinished work with no lease or open PR; returned to Approved.");
                    req.add_comment(Comment::new(LANE_RECOVERY_AUTHOR.into(), note));
                    set_status_recorded(req, RequirementStatus::Approved, LANE_RECOVERY_AUTHOR);
                }
            }
        }
    })?;
    Ok(())
}

// Use the root-scoped legacy resolver; a missing store must not create a new
// .aida-store beside an existing YAML/SQLite store.
// trace:BUG-2549 | ai:codex
pub(crate) fn storage_for(root: &Path) -> Result<Storage> {
    let path = match crate::detect_distributed_store_from(root) {
        Some(path) => path,
        None => aida_core::resolve_requirements_path_in(root, None, None, Path::new(""))?,
    };
    Ok(Storage::new(path))
}

// The store decides which owner wins when a literal or expanded scope may match.
// trace:BUG-2861 | ai:codex
fn scope_keys(store: &aida_core::RequirementsStore, spec: &str, id: uuid::Uuid) -> Vec<String> {
    let row_ids = store
        .requirements
        .iter()
        .filter(|r| r.id == id)
        .flat_map(|r| [r.spec_id.as_deref(), r.agreed_id.as_deref()])
        .flatten();
    std::iter::once(spec).chain(row_ids).map(id_key).collect()
}

fn scope_can_name(scope: &str, keys: &[String]) -> bool {
    resolve_literal_first_opt(scope, |id| keys.contains(&id_key(id)).then_some(())).is_some()
}

fn local_lease_holds<'a>(
    store: &aida_core::RequirementsStore,
    spec: &str,
    id: &uuid::Uuid,
    mut scopes: impl Iterator<Item = &'a str>,
) -> bool {
    let keys = scope_keys(store, spec, *id);
    scopes.any(|scope| {
        scope.eq_ignore_ascii_case(spec)
            || (scope_can_name(scope, &keys)
                && store
                    .get_requirement_by_spec_id(scope)
                    .is_some_and(|r| r.id == *id))
    })
}

#[cfg(test)]
thread_local! {
    static CLAIM_LOOKUPS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

// Recovery requires release or exact local end evidence before returning work to Approved.
// Read every claim so display/origin aliases and malformed records fail safe.
// trace:BUG-2549 | ai:codex
// trace:BUG-2970 | ai:codex
fn shared_claim_holds(
    root: &Path,
    storage: &Storage,
    store: &aida_core::RequirementsStore,
    spec: &str,
    claim_snapshot: &ClaimSnapshot,
) -> Result<bool> {
    let store_root = crate::detect_distributed_store_from(root).unwrap_or_else(|| {
        if storage.path().is_dir() {
            storage.path().to_path_buf()
        } else {
            root.join(".aida-store")
        }
    });
    let dir = store_root.join("coordination/leases");
    let entries = match std::fs::read_dir(&dir) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(error) => return Err(error.into()),
    };
    let wanted = store
        .get_requirement_unambiguous(spec)?
        .map(|r| (r.id, scope_keys(store, spec, r.id)));
    for entry in entries {
        let path = entry?.path();
        if path.extension().and_then(|s| s.to_str()) != Some("toml") {
            continue;
        }
        let claim: crate::coordination::Claim = toml::from_str(&std::fs::read_to_string(path)?)?;
        if claim.scope.eq_ignore_ascii_case(spec)
            || wanted.as_ref().is_some_and(|(id, keys)| {
                if !scope_can_name(&claim.scope, keys) {
                    return false;
                }
                #[cfg(test)]
                CLAIM_LOOKUPS.with(|count| count.set(count.get() + 1));
                store
                    .get_requirement_by_spec_id(&claim.scope)
                    .is_some_and(|r| r.id == *id)
            })
        {
            if let Some((id, _)) = &wanted {
                let folded_id = id.to_string();
                let snapshot = || {
                    claim_snapshot
                        .get_or_init(|| Snapshot::of_store(&store_root))
                        .as_ref()
                        .map_err(|error| anyhow::anyhow!("{error}"))
                };
                let same_spec =
                    |label: &str| crate::coordination::same_spec(snapshot()?, &claim.scope, label);
                if crate::claim_record::ended_here(root, &claim, same_spec, &mut None)? {
                    anyhow::ensure!(
                        matches!(snapshot()?.resolve_one(&claim.scope), Resolution::Hit(key) if key.0 == *id),
                        "shared claim scope does not resolve to the recovered spec"
                    );
                    if !crate::leases::list_leases_strict_all(root)
                        .map_err(anyhow::Error::msg)?
                        .iter()
                        .any(|lease| lease.folded.contains(&folded_id))
                        && crate::coordination::fetched_claim_allows_recovery(&store_root, &claim)?
                    {
                        continue;
                    }
                }
            }
            return Ok(true);
        }
    }
    Ok(false)
}

// Never execute host Git against seat-controlled config. The existing probe
// contains Git and its descendants; an unreadable clone leaves head unknown.
// trace:BUG-2549 | ai:codex
pub(crate) fn exit_head(
    root: &Path,
    branch: &str,
    leases: &[crate::SessionLease],
) -> Result<Option<String>> {
    if let Some(lease) = leases.iter().find(|lease| lease.branch == branch) {
        if lease.tree_kind == crate::seat_clone::TreeKind::Clone {
            return Ok(match crate::seat_clone::probe(root, &lease.worktree_path) {
                crate::seat_clone::Probe::Known(facts) => facts.head,
                _ => None,
            });
        }
        if lease.worktree_path.try_exists()? {
            // The lease branch may no longer describe this tree (detached HEAD
            // or a branch switch). A failed live probe must stay unknown rather
            // than attributing the recorded branch's unrelated tip to the exit.
            return Ok(aida_core::git_ops::worktree_head_sha(&lease.worktree_path));
        }
    }
    let output = aida_core::git_ops::host_git_command(root)
        .args([
            "rev-parse",
            "--verify",
            &format!("refs/heads/{branch}^{{commit}}"),
        ])
        .output()?;
    Ok(output
        .status
        .success()
        .then(|| String::from_utf8_lossy(&output.stdout).trim().to_owned()))
}

fn apply(req: &mut aida_core::Requirement, branch: &str, head: Option<&str>, held: bool) {
    let note = format!(
        "Lane recovery: no open PR; retained branch `{branch}` at head `{}`.",
        head.unwrap_or("unavailable")
    );
    if !req.comments.iter().any(|comment| comment.content == note) {
        req.add_comment(Comment::new(LANE_RECOVERY_AUTHOR.into(), note));
    }
    if !held && req.status == RequirementStatus::InProgress {
        set_status_recorded(req, RequirementStatus::Approved, LANE_RECOVERY_AUTHOR);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use aida_core::{Requirement, RequirementsStore};

    fn claim_record(scope: &str) -> String {
        format!(
            "scope = {scope:?}\nnode_id = 'test'\nclone_path = '/test'\nhost = 'test'\n\
             pid = 1\nagent = 'test'\nstarted_at = ''\nheartbeat_at = ''\nttl_secs = 1\n"
        )
    }

    fn claim_fixture() -> (tempfile::TempDir, Storage, std::path::PathBuf) {
        let root = tempfile::tempdir().unwrap();
        let storage = Storage::new(root.path().join(".aida-store"));
        let dir = storage.path().join("coordination/leases");
        std::fs::create_dir_all(&dir).unwrap();
        (root, storage, dir)
    }

    fn full_claim_lookup(store: &RequirementsStore, id: uuid::Uuid, raw: &str) -> bool {
        toml::from_str::<crate::coordination::Claim>(raw).map_or(true, |claim| {
            store.get_requirement_by_spec_id(&claim.scope).map(|r| r.id) == Some(id)
        })
    }

    fn requirement(id: String) -> Requirement {
        let mut req = Requirement::new(String::new(), String::new());
        req.spec_id = Some(id);
        req
    }

    #[test]
    fn bug_2861_claim_lookup_matches_full_scan() {
        let snapshot = ClaimSnapshot::new();
        let (root, storage, dir) = claim_fixture();
        let node = "0123456789abcdef0123456789abcdef";
        let mut aliases = aida_core::node_alias::NodeAliasMap::default();
        aliases.set("laptop", node).unwrap();
        let _aliases = aida_core::node_alias::install_for_thread(aliases);
        let long = format!("TASK-{node}-003");
        let collision = format!("TASK-{node}-0003");
        let mut store = RequirementsStore::new();
        store.requirements = [long.clone(), collision.clone(), "TASK-99".into()]
            .map(requirement)
            .into();
        store.requirements[0].agreed_id = Some("TASK-42".into());
        let id = store.requirements[0].id;
        let spec = id.to_string();
        let display = ["TASK-42", "task-42", "TASK-00042", " TASK-42 "];
        let other = ["TASK-LAPTOP-3", &long, &collision, "TASK-99"];
        let records = display.into_iter().chain(other).map(claim_record);
        for raw in records.chain(["[".into()]) {
            std::fs::write(dir.join("claim.toml"), &raw).unwrap();
            let held = shared_claim_holds(root.path(), &storage, &store, &spec, &snapshot);
            let expected = full_claim_lookup(&store, id, &raw);
            assert_eq!(held.unwrap_or(true), expected, "{raw:?}");
        }

        store.requirements.remove(1);
        store.requirements[1].id = id;
        let scope = "TASK-99";
        std::fs::write(dir.join("claim.toml"), claim_record(scope)).unwrap();
        let shared = shared_claim_holds(root.path(), &storage, &store, &spec, &snapshot).unwrap();
        let local = local_lease_holds(&store, &spec, &id, std::iter::once(scope));
        assert_eq!((shared, local), (true, true), "(shared claim, local lease)");
    }

    #[test]
    fn bug_2861_claim_lookup_count() {
        let snapshot = ClaimSnapshot::new();
        let (root, storage, dir) = claim_fixture();
        let mut store = RequirementsStore::new();
        store.requirements = (0..10_000)
            .map(|i| requirement(format!("TASK-{i}")))
            .collect();
        let held =
            || shared_claim_holds(root.path(), &storage, &store, "TASK-0", &snapshot).unwrap();
        let mut first_count = 0;
        for i in 1..=2_500 {
            let prefix = if i <= 250 { "TASK" } else { "pr" };
            let raw = claim_record(&format!("{prefix}-{i}"));
            std::fs::write(dir.join(format!("{i}.toml")), raw).unwrap();
            if i == 200 {
                assert!(!held());
                first_count = CLAIM_LOOKUPS.with(|count| count.replace(0));
            }
        }
        let start = std::time::Instant::now();
        assert!(!held());
        eprintln!("10,000 specs / 2,500 mixed claims: {:?}", start.elapsed());
        assert_eq!(
            [first_count, CLAIM_LOOKUPS.with(|count| count.get())],
            [0, 0]
        );
        std::fs::write(dir.join("held.toml"), claim_record("task-000")).unwrap();
        assert!(held());
        assert_eq!(CLAIM_LOOKUPS.with(|count| count.get()), 1);
    }

    #[test]
    fn bug_2549_prless_exit_preserves_head_and_returns_unheld_work() {
        let mut req = aida_core::Requirement::new("retry".into(), String::new());
        req.status = RequirementStatus::InProgress;
        apply(&mut req, "bug-2549", Some("abc123"), false);
        assert_eq!(req.status, RequirementStatus::Approved);
        assert!(req.comments[0]
            .content
            .contains("bug-2549` at head `abc123"));
        apply(&mut req, "bug-2549", Some("abc123"), false);
        assert_eq!(req.comments.len(), 1);
    }

    #[test]
    fn bug_2549_retained_lease_blocks_reset_but_keeps_evidence() {
        let mut req = aida_core::Requirement::new("retry".into(), String::new());
        req.status = RequirementStatus::InProgress;
        apply(&mut req, "bug-2549", Some("abc123"), true);
        assert_eq!(req.status, RequirementStatus::InProgress);
        assert_eq!(req.comments.len(), 1);
        apply(&mut req, "bug-2549", Some("abc123"), false);
        assert_eq!(req.status, RequirementStatus::Approved);
    }

    #[test]
    fn bug_2549_recovery_preserves_manual_and_terminal_states() {
        for status in [
            RequirementStatus::NeedsAttention,
            RequirementStatus::Completed,
            RequirementStatus::Rejected,
            RequirementStatus::Draft,
        ] {
            let mut req = aida_core::Requirement::new("retry".into(), String::new());
            req.status = status.clone();
            apply(&mut req, "bug-2549", None, false);
            assert_eq!(req.status, status);
        }
    }
}
