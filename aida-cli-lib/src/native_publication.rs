//! Native-seat publication declarations. The host owns the launch binding;
//! the seat writes only its requested subject and optional body, never Git metadata.
// trace:TASK-2902 | ai:codex
use anyhow::{Context, Result};
use std::path::{Path, PathBuf};

#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct Binding {
    version: u8,
    lease: String,
    spec: String,
    token: String,
}

#[derive(serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct Declaration {
    binding: Binding,
    subject: String,
    // trace:BUG-2493 | ai:codex
    #[serde(default, skip_serializing_if = "Option::is_none")]
    body: Option<String>,
    /// D1: whether this publication completes its spec. Absent or null
    /// reads as NOT completing (A2), and the host re-checks the slice plan
    /// whatever it says.
    // trace:BUG-2696 | ai:claude
    #[serde(default, skip_serializing_if = "Option::is_none")]
    completes_spec: Option<bool>,
}

// Never let a seat-written FIFO, link or oversized file stall the host.
pub(crate) fn read_json<T: serde::de::DeserializeOwned>(path: &Path) -> Result<T> {
    use std::io::Read;
    use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
    let mut file = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)?;
    let meta = file.metadata()?;
    anyhow::ensure!(
        meta.is_file() && meta.nlink() == 1 && meta.len() <= 16384,
        "invalid native publication file {}",
        path.display()
    );
    let mut bytes = Vec::new();
    file.by_ref().take(16385).read_to_end(&mut bytes)?;
    anyhow::ensure!(bytes.len() <= 16384, "native publication file too large");
    Ok(serde_json::from_slice(&bytes)?)
}

fn expected_path(main: &Path, lease: &str) -> PathBuf {
    // Lease IDs are opaque, but never allow them to supply path components.
    let safe: String = lease
        .chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .collect();
    main.join(".aida/native-publications")
        .join(format!("{safe}.json"))
}
fn declaration_path(tree: &Path) -> PathBuf {
    tree.join(".aida/native-publication.json")
}

/// Resolve the entire scope, not an ID extracted from its prefix.
pub(crate) fn resolve_scope(main: &Path, scope: &str) -> Result<String> {
    let store = crate::load_store_for_lookup(main).with_context(|| {
        format!("cannot resolve publication scope `{scope}`: store unavailable")
    })?;
    resolve_scope_in(&store, scope)
}

fn resolve_scope_in(store: &aida_core::RequirementsStore, scope: &str) -> Result<String> {
    Ok(resolve_requirement_in(store, scope)?.display_id()) // canonical-id: persisted publication scope and commit trailer
}

pub(crate) fn resolve_requirement_in<'a>(
    store: &'a aida_core::RequirementsStore,
    scope: &str,
) -> Result<&'a aida_core::Requirement> {
    let expanded = aida_core::node_alias::expand_or_keep(scope);
    let mut matches = store.requirements.iter().filter(|r| {
        [r.spec_id.as_deref(), r.agreed_id.as_deref()]
            .into_iter()
            .flatten()
            .any(|id| aida_core::id_identity::same_id(id, &expanded))
    });
    let req = matches.next().with_context(|| format!(
        "publication scope `{scope}` must name exactly one resolvable non-epic spec; multi-spec scopes are unsupported"))?;
    anyhow::ensure!(
        matches.next().is_none(),
        "publication scope `{scope}` is ambiguous"
    );
    anyhow::ensure!(
        req.req_type != aida_core::RequirementType::Epic,
        "publication scope `{scope}` names an epic; name one non-epic spec"
    );
    anyhow::ensure!(
        !req.archived && req.status != aida_core::RequirementStatus::Rejected,
        "publication scope `{scope}` is not live"
    );
    Ok(req)
}

fn lease_for_tree(main: &Path, tree: &Path) -> Result<Option<crate::SessionLease>> {
    let tree = tree.canonicalize()?;
    let mut leases = crate::list_leases(main).into_iter().filter(|l| {
        l.tree_kind == crate::seat_clone::TreeKind::Clone
            && l.worktree_path.canonicalize().is_ok_and(|p| p == tree)
    });
    let lease = leases.next();
    anyhow::ensure!(
        leases.next().is_none(),
        "multiple leases name publication seat {}",
        tree.display()
    );
    Ok(lease)
}

/// A rotation continues the same publication handshake. Only a new launch
/// (non-rotating or generation one) may replace its binding and intent.
// trace:TASK-2902 | ai:codex
pub(crate) fn prepare_generation(main: &Path, tree: &Path, generation: Option<u64>) -> Result<()> {
    if generation.is_none_or(|generation| generation == 1) {
        prepare(main, tree)?;
    }
    Ok(())
}

/// Release host-owned publication state with its lease. The seat's declaration
/// can remain as stale evidence; a fresh launch always clears it.
// trace:TASK-2902 | ai:codex
pub(crate) fn release(main: &Path, lease: &str) {
    let path = expected_path(main, lease);
    match std::fs::remove_file(&path) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => eprintln!(
            "Warning: cannot remove native publication binding {}: {e}",
            path.display()
        ),
    }
}

/// Clear the previous declaration and issue a fresh binding for each launch,
/// including reuse of the same lease, but not rotation generations.
/// No native write grants are added.
pub(crate) fn prepare(main: &Path, tree: &Path) -> Result<()> {
    let main = crate::main_worktree_root_from(main);
    let Some(lease) = lease_for_tree(&main, tree)? else {
        return Ok(());
    };
    let path = declaration_path(tree);
    match std::fs::remove_file(&path) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(e).context("cannot clear native publication declaration"),
    }
    let binding = Binding {
        version: 1,
        lease: lease.id.clone(),
        spec: lease.scope,
        token: uuid::Uuid::new_v4().to_string(),
    };
    let expected = expected_path(&main, &lease.id);
    std::fs::create_dir_all(expected.parent().unwrap())?;
    std::fs::write(expected, serde_json::to_vec(&binding)?)?;
    Ok(())
}

fn binding(main: &Path, lease: &crate::SessionLease) -> Result<Binding> {
    let b: Binding = read_json(&expected_path(main, &lease.id))?;
    anyhow::ensure!(
        b.version == 1 && b.lease == lease.id && b.spec == lease.scope,
        "stale or mismatched native publication binding for lease {}",
        lease.id
    );
    Ok(b)
}

/// Every ID `text`'s trailer groups name, each with whether a `Refs` names it.
// trace:TASK-3870 | ai:claude
fn named_ids(text: &str) -> Vec<(String, bool)> {
    let refs = crate::pr_lookup::refs_spec_ids_in_text(text);
    let mut ids = crate::pr_ship::extract_authorship_spec_ids_from_subject(text);
    ids.extend(refs.iter().cloned());
    let mut out: Vec<(String, bool)> = Vec::new();
    for id in ids {
        if !out.iter().any(|(seen, _)| *seen == id) {
            out.push((id.clone(), refs.contains(&id)));
        }
    }
    out
}

/// The canonical IDs of the one trailing group, lease spec first, each with
/// whether it is named as a reference. Besides the lease spec, only specs
/// folded into the lease (store keys) are allowed. trace:TASK-3870 | ai:claude
pub(crate) fn trailer_ids_in(
    store: &aida_core::RequirementsStore,
    spec: &str,
    folded: &[String],
    subject: &str,
) -> Result<Vec<(String, bool)>> {
    let subject = subject.trim_end();
    let ids = named_ids(subject.rfind('(').map_or("", |at| &subject[at..]));
    anyhow::ensure!(
        !ids.is_empty() && named_ids(subject).len() == ids.len(),
        "publication declaration must end in one `(ID)` or `(Refs ID)` group"
    );
    let mut out: Vec<(String, bool)> = Vec::new();
    for (id, named_ref) in ids {
        let req = resolve_requirement_in(store, &id)?;
        let canonical = req.display_id(); // canonical-id: persisted commit trailer
        anyhow::ensure!(
            canonical == spec || folded.contains(&req.id.to_string()),
            "publication declaration names `{id}`, which is neither lease spec `{spec}` nor a spec folded into this lane"
        );
        match out.iter_mut().find(|(seen, _)| *seen == canonical) {
            Some(seen) => seen.1 |= named_ref,
            None => out.push((canonical, named_ref)),
        }
    }
    let lead = out
        .iter()
        .position(|(id, _)| id == spec)
        .with_context(|| format!("publication declaration must name its lease spec `{spec}`"))?;
    out[..=lead].rotate_right(1);
    Ok(out)
}

/// Each ID with whether it completes: declared, not named as a reference,
/// and no outstanding slice. trace:TASK-3870 | ai:claude
pub(crate) fn completing_ids(
    store: Option<&aida_core::RequirementsStore>,
    ids: &[(String, bool)],
    declared: bool,
) -> Vec<(String, bool)> {
    let completes =
        |id: &str, r| declared && crate::publication_completion::completes_spec(store, id, r);
    ids.iter()
        .map(|(id, r)| (id.clone(), completes(id, *r)))
        .collect()
}

/// An unclean exit's subject: every ID is a reference. trace:TASK-3870 | ai:claude
pub(crate) fn salvage_subject(subject: &str) -> Result<String> {
    let refs = |(id, _): (String, bool)| (id, false);
    let ids: Vec<_> = named_ids(subject).into_iter().map(refs).collect();
    crate::publication_completion::derive_group(subject, &ids)
}

fn validate_subject(
    main: &Path,
    spec: &str,
    folded: &[String],
    subject: &str,
) -> Result<Vec<(String, bool)>> {
    anyhow::ensure!(
        !subject.is_empty() && !subject.contains(['\n', '\r', '\0']),
        "publication declaration must contain one nonempty subject line"
    );
    crate::ship_from_seat::pending_message_check(main, subject, None)?;
    // trace:BUG-2827 | ai:claude — compare the lease scope under the host's
    // alias map, the one the pending check just accepted the trailer with.
    let (store, _, _aliases) = crate::ship_from_seat::host_trailer_store(main);
    let store = store
        .with_context(|| format!("cannot resolve publication scope `{spec}`: store unavailable"))?;
    trailer_ids_in(&store, spec, folded, subject)
}

// trace:BUG-2493 | ai:codex
pub(crate) fn split_message(message: &str) -> (&str, Option<&str>) {
    match message.split_once("\n\n") {
        Some((subject, body)) => (subject, Some(body)),
        None => (message, None),
    }
}

// trace:BUG-2493 | ai:codex
pub(crate) fn join_message(subject: &str, body: Option<&str>) -> String {
    match body {
        Some(body) => format!("{subject}\n\n{body}"),
        None => subject.to_string(),
    }
}

/// Authoring surface for native `aida ship -m`: declaration only.
/// `partial` is the lane's explicit partial-slice declaration
/// (`--partial-slice`); the trailer the commit and PR title carry is derived
/// from the resulting `completes_spec`, never chosen by hand.
// trace:BUG-2696 | ai:claude
pub(crate) fn declare(
    tree: &Path,
    explicit: Option<&str>,
    subject: &str,
    partial: bool,
    dry_run: bool,
) -> Result<()> {
    use crate::seat_clone::{MainFor, UNVERIFIED_MAIN_SENTINEL};
    let main = match crate::seat_clone::main_for(tree) {
        MainFor::Verified(main) => main,
        MainFor::Unverified(_) => PathBuf::from(UNVERIFIED_MAIN_SENTINEL),
        MainFor::NotAClone => crate::main_worktree_root_from(tree),
    };
    let lease = lease_for_tree(&main, tree)?.with_context(|| {
        format!(
            "no native publication lease for this seat. Nothing was recorded and your edits are untouched. {}",
            crate::codex_native_sandbox::normal_terminal_publication(tree, false)
        )
    })?;
    // trace:BUG-3105 | ai:codex
    let _publication = crate::ship_from_seat::publication_lock(&main, &lease.id, false)?;
    // trace:BUG-2827 | ai:codex
    let (store, _, _aliases) = crate::ship_from_seat::host_trailer_store(&main);
    let scope = &lease.scope;
    let store = store.with_context(|| {
        format!("cannot resolve publication scope `{scope}`: store unavailable")
    })?;
    let spec = resolve_scope_in(&store, scope)?;
    if let Some(scope) = explicit {
        anyhow::ensure!(
            resolve_scope_in(&store, scope)? == spec,
            "publication scope `{scope}` does not belong to lease `{}`",
            lease.scope
        );
    }
    // trace:BUG-2493 | ai:codex
    let (subject, body) = split_message(subject);
    let ids = validate_subject(&main, &spec, &lease.folded, subject)?;
    anyhow::ensure!(
        !body.unwrap_or("").contains('\0'),
        "commit body contains NUL"
    );
    // A hand-written `(Refs ID)` is the legacy partial-slice declaration:
    // honor it (never complete against the author's stated intent), and
    // point at the explicit flag. trace:BUG-2696 | ai:claude
    // trace:TASK-3870 | ai:claude — per ID: `(A Refs B)` still completes A.
    let hand_refs = ids[0].1;
    if hand_refs && !partial {
        eprintln!(
            "note: a hand-written `(Refs ID)` trailer is read as a partial-slice declaration. \
             Write `(ID)` and pass --partial-slice instead; the trailer is derived from the \
             declaration."
        );
    }
    let ids = completing_ids(Some(&store), &ids, !partial);
    let completes = ids.iter().any(|(_, completes)| *completes);
    let derived = crate::publication_completion::derive_group(subject, &ids)?;
    let declaration = Declaration {
        binding: binding(&main, &lease)?,
        subject: subject.to_string(),
        body: body.map(str::to_string),
        completes_spec: Some(completes),
    };
    let bytes = serde_json::to_vec(&declaration)?;
    anyhow::ensure!(bytes.len() <= 16384, "native publication file too large");
    if !dry_run {
        let path = declaration_path(tree);
        std::fs::create_dir_all(path.parent().unwrap())?;
        let mut file = tempfile::NamedTempFile::new_in(path.parent().unwrap())?;
        use std::io::Write;
        file.write_all(&bytes)?;
        file.persist(&path).map_err(|e| e.error)?;
    }
    println!(
        "{}native publication declaration (completes_spec={completes}): {derived}",
        if dry_run {
            "Would record "
        } else {
            "Recorded "
        }
    );
    // trace:BUG-3122 | ai:codex
    if body.unwrap_or("").trim().is_empty()
        && !crate::seat_clone::has_tracking_ref(tree, &lease.branch)
    {
        eprintln!("note: no text for the pull request was given. Write it to a UTF-8 file outside the checkout and repeat this command with --commit-body-file <file>.");
    }
    Ok(())
}

/// Absence permits a local commit. A clean native launch with work needs a
/// declaration to publish. Malformed or stale declarations refuse.
pub(crate) fn read(main: &Path, tree: &Path, spec: &str) -> Result<Option<String>> {
    let Some(lease) = lease_for_tree(main, tree)? else {
        return Ok(None);
    };
    anyhow::ensure!(
        resolve_scope(main, &lease.scope)? == spec,
        "publication scope `{spec}` does not belong to lease `{}`",
        lease.scope
    );
    let d: Declaration = match read_json(&declaration_path(tree)) {
        Ok(d) => d,
        Err(e)
            if e.downcast_ref::<std::io::Error>()
                .is_some_and(|e| e.kind() == std::io::ErrorKind::NotFound) =>
        {
            return Ok(None)
        }
        Err(e) => return Err(e).context("invalid native publication declaration"),
    };
    anyhow::ensure!(
        d.binding == binding(main, &lease)?,
        "stale or mismatched native publication declaration"
    );
    let ids = validate_subject(main, spec, &lease.folded, &d.subject)?;
    // Persist canonical display IDs even when the author used an origin ID.
    // D2: the trailer derives from the declared completeness. A2: the host
    // decides, failing closed. It completes only when the seat positively
    // declared `completes_spec: true` with a completing subject AND the host,
    // reading the store itself, finds no outstanding child slice. A missing
    // or null field, a Refs subject or an unreadable store means partial; the
    // seat owns this file, so nothing in it can lift the host's veto.
    // trace:BUG-2696 | ai:claude
    // trace:TASK-3870 | ai:claude — decided per ID: one that does not
    // complete moves into the `Refs` part of the group.
    let store = crate::load_store_for_lookup(main);
    let ids = completing_ids(store.as_ref(), &ids, d.completes_spec == Some(true));
    let subject = crate::publication_completion::derive_group(&d.subject, &ids)?;
    anyhow::ensure!(
        !d.body.as_deref().unwrap_or("").contains('\0'),
        "commit body contains NUL"
    );
    // Completion authority comes from the validated subject alone. Body
    // trailers must stay references even when the forge appends a squash ID.
    // trace:TASK-3736 | ai:codex
    let body = d
        .body
        .as_deref()
        .map(|body| crate::trailer_coverage::rewrite_body_trailers(body, |_| Some(())));
    Ok(Some(join_message(&subject, body.as_deref())))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn task_2902_scope_is_exact_live_non_epic_and_canonical() {
        let mut store = aida_core::RequirementsStore::new();
        let mut req = aida_core::Requirement::new("single task".into(), String::new());
        req.spec_id = Some("TASK-b6b1278890774ef993d2ebc327862470-021".into());
        req.agreed_id = Some("TASK-2902".into());
        req.req_type = aida_core::RequirementType::Task;
        store.requirements.push(req.clone());
        for id in [req.spec_id.as_deref().unwrap(), "TASK-2902", "task-02902"] {
            assert_eq!(resolve_scope_in(&store, id).unwrap(), "TASK-2902");
        }
        for scope in [
            "TASK-2902 TASK-2903",
            "TASK-2902,TASK-2903",
            "epic:all",
            "unknown",
        ] {
            let error = resolve_scope_in(&store, scope).unwrap_err().to_string();
            assert!(error.contains(scope), "{error}");
        }
        store.requirements[0].req_type = aida_core::RequirementType::Epic;
        assert!(resolve_scope_in(&store, "TASK-2902")
            .unwrap_err()
            .to_string()
            .contains("epic"));
        store.requirements[0].req_type = aida_core::RequirementType::Task;
        store.requirements[0].archived = true;
        assert!(resolve_scope_in(&store, "TASK-2902").is_err());
        store.requirements[0].archived = false;
        store.requirements[0].status = aida_core::RequirementStatus::Rejected;
        assert!(resolve_scope_in(&store, "TASK-2902").is_err());
    }

    // trace:TASK-3870 | ai:claude
    fn folded() -> (aida_core::RequirementsStore, Vec<String>) {
        let mut store = aida_core::RequirementsStore::new();
        for id in ["BUG-1", "BUG-2", "BUG-3"] {
            let mut req = aida_core::Requirement::new(id.into(), String::new());
            (req.spec_id, req.req_type) = (Some(id.into()), aida_core::RequirementType::Bug);
            req.status = aida_core::RequirementStatus::InProgress;
            store.requirements.push(req);
        }
        let folded = vec![store.requirements[1].id.to_string()];
        (store, folded)
    }

    fn derived(store: &aida_core::RequirementsStore, folded: &[String], s: &str) -> String {
        let ids = trailer_ids_in(store, "BUG-1", folded, s).unwrap();
        let ids = completing_ids(Some(store), &ids, true);
        crate::publication_completion::derive_group(s, &ids).unwrap()
    }

    // T1 (AC2): `(A B)` publishes as `(A B)`; reconciling its squash completes both.
    #[test]
    fn task_3870_folded_declaration_completes_every_spec_at_merge() {
        let (store, folded) = folded();
        let title = derived(&store, &folded, "feat: x (BUG-1 BUG-2)");
        assert_eq!(title, "feat: x (BUG-1 BUG-2)");
        let tmp = tempfile::TempDir::new().unwrap();
        let git = |args: &[&str]| {
            let mut git = crate::test_git::git_command();
            let out = git.current_dir(&tmp).args(args).output().unwrap();
            assert!(out.status.success(), "{out:?}");
            String::from_utf8_lossy(&out.stdout).trim().to_string()
        };
        git(&["init", "--initial-branch=main", "--quiet"]);
        git(&["config", "user.email", "t@example.com"]);
        git(&["config", "user.name", "T"]);
        git(&["commit", "--allow-empty", "-m", "chore: init"]);
        let (path, pre) = (tmp.path().join("r.yaml"), git(&["rev-parse", "HEAD"]));
        let storage = aida_core::Storage::new(&path);
        storage.save(&store).unwrap();
        git(&["commit", "--allow-empty", "-m", &format!("{title} (#77)")]);
        let bump = crate::db_reconcile::auto_bump_done_to_completed;
        let flips = bump(tmp.path(), &path, Some(&pre), &storage).unwrap();
        assert_eq!(flips.len(), 2, "{flips:?}");
        for req in &storage.load().unwrap().requirements[..2] {
            assert_eq!(req.status, aida_core::RequirementStatus::Completed);
        }
    }

    // T2 + T4: an ID off the fold list is refused by name; no fold list keeps one ID.
    #[test]
    fn task_3870_unlisted_ids_are_refused_by_name() {
        let (store, f) = folded();
        for (folded, subject, named) in [
            (&f[..], "x (BUG-1 BUG-3)", "`BUG-3`, which is neither"),
            (&[][..], "x (BUG-1 BUG-2)", "`BUG-2`, which is neither"),
            (&f[..], "x (BUG-2)", "must name its lease spec `BUG-1`"),
            (&f[..], "x (Refs BUG-2) (BUG-1)", "must end in one"),
        ] {
            let error = trailer_ids_in(&store, "BUG-1", folded, subject).unwrap_err();
            assert!(error.to_string().contains(named), "{subject}: {error}");
        }
        assert_eq!(derived(&store, &[], "x (Refs BUG-1)"), "x (Refs BUG-1)");
    }

    // T3: a hand-written Refs, or an outstanding slice, keeps an ID a reference.
    #[test]
    fn task_3870_an_id_that_is_not_done_stays_a_reference() {
        let (mut store, folded) = folded();
        assert_eq!(
            derived(&store, &folded, "x (BUG-1 Refs BUG-2)"),
            "x (BUG-1 Refs BUG-2)"
        );
        let target_id = uuid::Uuid::new_v4();
        let rel_type = aida_core::RelationshipType::Parent;
        let edge = aida_core::Relationship {
            rel_type,
            target_id,
            created_at: None,
            created_by: None,
        };
        store.requirements[1].relationships.push(edge);
        assert_eq!(
            derived(&store, &folded, "x (BUG-2 BUG-1)"),
            "x (BUG-1 Refs BUG-2)"
        );
    }

    // T5: an unclean exit turns every ID of the group into a reference.
    #[test]
    fn task_3870_unclean_exit_refs_every_id() {
        for subject in ["x (BUG-1 BUG-2)", "x (BUG-1 Refs BUG-2)"] {
            assert_eq!(salvage_subject(subject).unwrap(), "x (Refs BUG-1 BUG-2)");
        }
    }
}
