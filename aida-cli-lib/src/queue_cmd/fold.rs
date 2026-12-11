//! `aida queue work SPEC --fold A,B`: an advisor-approved fold list recorded
//! on the lease this pickup writes. Record only: it reserves nothing yet.
// trace:TASK-3870 | ai:claude
use crate::gate::seat_authority::{GrantCheck, GrantRejection};
use crate::SessionLease;
use aida_core::RequirementStatus::{Approved, InProgress};
use aida_core::{Requirement, RequirementType, RequirementsStore};
use anyhow::{anyhow, bail, Result};
use std::borrow::Cow;
use std::cell::RefCell;
use std::path::{Path, PathBuf};

/// The most specs one lane may fold; keeps the lease and S2's binding small.
pub(crate) const MAX_FOLD: usize = 8;
/// Printed on success and in `--fold`'s help: the list claims nothing.
pub(crate) const RESERVES_NOTHING: &str =
    "recorded only; this reserves nothing yet, so other lanes can still pick them up";

/// Only an advisor or dispatch grant may fold specs. Returns its grant ID and
/// canonical seat.
pub(crate) fn require_fold_grant(check: GrantCheck) -> Result<(String, String)> {
    let grant = match check {
        GrantCheck::Valid(grant) => grant,
        GrantCheck::Absent => bail!("--fold needs an advisor or dispatch grant; none is held"),
        GrantCheck::Rejected { id, reason, .. } => {
            bail!("--fold needs an advisor or dispatch grant; grant {id} is refused: {reason:?}")
        }
    };
    let seat = crate::gate::dispatch_deps::canonical_role_name(&grant.seat);
    if seat != "advisor" && seat != "dispatch" {
        bail!("--fold needs an advisor or dispatch grant; this session holds a {seat} grant");
    }
    Ok((grant.id, seat))
}

#[derive(Default)]
struct State {
    lead: String,
    raw: Vec<String>,
    grant: String,
    seat: String,
    lead_key: Option<String>,
    keys: Vec<String>,
    shown: Vec<String>,
    consumed: bool,
}

thread_local! {
    static PENDING: RefCell<Option<State>> = const { RefCell::new(None) };
    /// Test hook: runs between staging the lease and the locked rename.
    #[cfg(test)]
    pub(crate) static BEFORE_WRITE: RefCell<Option<Box<dyn FnOnce()>>> = RefCell::new(None);
    /// Test hook: runs right after admission, before session start.
    #[cfg(test)]
    pub(crate) static AFTER_ADMIT: RefCell<Option<Box<dyn FnOnce()>>> = RefCell::new(None);
    /// Test hook: the session id the interactive resume picker would return.
    #[cfg(test)]
    pub(crate) static PICKED_RESUME: RefCell<Option<String>> = const { RefCell::new(None) };
    /// Test hook: runs right before session start takes the admission lock.
    #[cfg(test)]
    pub(crate) static BEFORE_LOCK: RefCell<Option<Box<dyn FnOnce()>>> = RefCell::new(None);
    /// Tests turn the check on here; nothing in production can yet.
    #[cfg(test)]
    pub(crate) static OWNERSHIP_ON: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    /// Every "could not be fully checked" warning this thread printed.
    #[cfg(test)]
    pub(crate) static WARNED: RefCell<Vec<String>> = const { RefCell::new(Vec::new()) };
}

/// `[lanes] fold_ownership` in the main checkout's config: whether a fold list
/// is checked at every lease write. `true` is refused until reviews and direct
/// launches check folds too.
pub(crate) fn ownership(root: &Path) -> Result<bool> {
    #[cfg(test)]
    if OWNERSHIP_ON.get() {
        return Ok(true);
    }
    let path = crate::config_init::config_path_for_project(&crate::main_worktree_root_from(root));
    let body = match std::fs::read_to_string(&path) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        body => body.map_err(|e| anyhow!("[lanes] fold_ownership: {}: {e}", path.display()))?,
    };
    let config: toml::Table = body.parse().map_err(|e| {
        let why = crate::config_init::config_parse_error_message(&path, &body, &e);
        anyhow!("[lanes] fold_ownership cannot be read: {why}")
    })?;
    let value = match config.get("lanes") {
        Some(toml::Value::Table(lanes)) => lanes.get("fold_ownership"),
        Some(_) => bail!("[lanes] fold_ownership cannot be read: `lanes` is not a table"),
        None => None,
    };
    match value {
        None | Some(toml::Value::Boolean(false)) => Ok(false),
        Some(toml::Value::Boolean(true)) => bail!("[lanes] fold_ownership = true is not available yet: reviews and direct launches do not check folds"),
        Some(other) => bail!("[lanes] fold_ownership = {other} is neither true nor false"),
    }
}

/// The wanted key `lease` also holds, and whether it holds it by folding it.
/// A lead that meets a lead is no match: the pickup gate judges that one.
fn shared_key(
    lease: &SessionLease,
    (lead, folded): (&str, &[String]),
    resolve: impl Fn(&str) -> String,
) -> Option<(String, bool)> {
    let wanted = |key: &&String| *key == lead || folded.contains(key);
    if let Some(key) = lease.folded.iter().find(wanted) {
        return Some((key.clone(), true));
    }
    let scope = (!folded.is_empty()).then(|| resolve(&lease.scope))?;
    folded.contains(&scope).then_some((scope, false))
}

/// The first retained lease, outside `exclude`, that shares a folded spec with
/// `wanted` (this pickup's lead key and folded keys). `retained` reads
/// processes, so it runs only on an overlap.
pub(crate) fn owner_of<'l>(
    leases: &'l [SessionLease],
    wanted: (&str, &[String]),
    resolve: impl Fn(&str) -> String,
    exclude: Option<&str>,
    retained: impl Fn(&SessionLease) -> bool,
) -> Option<&'l SessionLease> {
    leases.iter().find(|l| {
        exclude != Some(l.id.as_str()) && shared_key(l, wanted, &resolve).is_some() && retained(l)
    })
}

/// The fold ownership check of one lease write, its keys resolved before the
/// admission lock is taken.
pub(crate) struct Check<'a> {
    root: PathBuf,
    store: Option<Cow<'a, RequirementsStore>>,
    lead: String,
    folded: Vec<String>,
    own: Option<String>,
}

impl<'a> Check<'a> {
    /// `None` while ownership is off. A config that cannot be used counts as
    /// off, unless this pickup folds. `own` is the lease this write replaces.
    pub(crate) fn new(
        root: &Path,
        (lead, folded): (&str, &[String]),
        own: Option<&str>,
        load: impl FnOnce() -> Option<Cow<'a, RequirementsStore>>,
    ) -> Result<Option<Self>> {
        match ownership(root) {
            Ok(true) => {}
            Err(why) if !folded.is_empty() => return Err(why),
            _ => return Ok(None),
        }
        let mut check = Check {
            root: crate::main_worktree_root_from(root),
            store: load(),
            lead: String::new(),
            folded: folded.to_vec(),
            own: own.map(str::to_string),
        };
        check.lead = check.key(lead);
        Ok(Some(check))
    }

    fn spec(&self, id: &str) -> Option<&Requirement> {
        let store = self.store.as_deref()?;
        let i = store.resolve_unambiguous_index(id).ok()??;
        Some(&store.requirements[i])
    }

    /// The store key of `id`, or the lowercased text when it has none.
    fn key(&self, id: &str) -> String {
        let key = self.spec(id).map(|r| r.id.to_string());
        key.unwrap_or_else(|| id.trim().to_ascii_lowercase())
    }

    /// Refuse when another lane holds a folded spec in common. `deciding` is
    /// the run under the admission lock; only it warns about weak evidence.
    pub(crate) fn run(&self, deciding: bool) -> Result<()> {
        let listed = crate::leases::list_leases_strict_all(&self.root);
        let unsure = if crate::agent_launch::codex_bg_receipt::admission_dir(&self.root).is_none() {
            Some("there is no runtime directory to lock".to_string())
        } else if self.store.is_none() {
            Some("the requirement store cannot be read".to_string())
        } else {
            listed.as_ref().err().cloned()
        };
        if let (Some(why), false) = (&unsure, self.folded.is_empty()) {
            bail!("--fold: folds cannot be fully checked ({why}); no lease was written");
        }
        let leases = listed.unwrap_or_else(|_| crate::list_leases(&self.root));
        let (wanted, resolve) = ((&*self.lead, &*self.folded), |id: &str| self.key(id));
        let retained = |l: &SessionLease| crate::ownership::reader::lease_retained(&self.root, l);
        if let Some(owner) = owner_of(&leases, wanted, resolve, self.own.as_deref(), retained) {
            let (key, by_fold) = shared_key(owner, wanted, resolve).unwrap_or_default();
            let name = |id: &str| self.spec(id).map_or(id.to_string(), |r| r.friendly_id());
            let (spec, lane) = (name(&key), name(&owner.scope));
            let session: String = owner.id.chars().take(8).collect();
            if by_fold {
                bail!("{spec} is folded into {lane}'s lane (session {session}); end that session to free it");
            }
            bail!("--fold: {spec} is already held by session {session}");
        }
        if let (Some(why), true) = (unsure, deciding) {
            eprintln!("warning: folds could not be fully checked: {why}");
            #[cfg(test)]
            WARNED.with(|w| w.borrow_mut().push(why));
        }
        Ok(())
    }
}

/// A fold list this thread's pickup must record on a fresh lease for `lead`,
/// checked under `grant`; cleared on drop.
pub(crate) struct Pending;

impl Pending {
    pub(crate) fn install(lead: &str, raw: &[String], grant: (String, String)) -> Result<Self> {
        if raw.len() > MAX_FOLD {
            bail!(
                "--fold takes at most {MAX_FOLD} specs; {} were given",
                raw.len()
            );
        }
        let raw = raw.iter().map(|f| f.trim().to_string()).collect();
        let (lead, state) = (lead.to_string(), State::default());
        let state = State {
            lead,
            raw,
            grant: grant.0,
            seat: grant.1,
            ..state
        };
        PENDING.with(|p| *p.borrow_mut() = Some(state));
        Ok(Pending)
    }
}

impl Drop for Pending {
    fn drop(&mut self) {
        PENDING.with(|p| *p.borrow_mut() = None);
    }
}

fn with_state<T>(f: impl FnOnce(&mut State) -> Result<T>) -> Result<Option<T>> {
    PENDING.with(|p| p.borrow_mut().as_mut().map(f).transpose())
}

/// Admission against the store as loaded after the queue sync: every entry
/// resolves to its store key; the lead, duplicates, epics and specs not
/// Approved or In Progress are refused by name.
pub(crate) fn admit(load: impl FnOnce() -> Result<RequirementsStore>) -> Result<()> {
    with_state(|s| {
        let store = &load()?;
        let resolve = |id: &str| match store.resolve_unambiguous_index(id) {
            Ok(Some(i)) => Ok(&store.requirements[i]),
            _ => bail!("--fold: {id} is not a known spec"),
        };
        let lead = resolve(&s.lead)?;
        let (mut keys, mut shown) = (Vec::new(), Vec::new());
        for raw in &s.raw {
            let req = resolve(raw)?;
            let (key, name) = (req.id.to_string(), req.friendly_id());
            let why = match &req.status {
                _ if req.id == lead.id => "is the lease spec itself".to_string(),
                _ if keys.contains(&key) => "is listed more than once".into(),
                _ if req.req_type == RequirementType::Epic => "is an epic".into(),
                Approved | InProgress => {
                    keys.push(key);
                    shown.push(name);
                    continue;
                }
                other => format!("is {other:?}, not Approved or In Progress"),
            };
            bail!("--fold: {name} {why}");
        }
        (s.lead_key, s.keys, s.shown) = (Some(lead.id.to_string()), keys, shown);
        s.lead = lead.friendly_id();
        Ok(())
    })?;
    #[cfg(test)]
    if let Some(hook) = AFTER_ADMIT.with(|h| h.borrow_mut().take()) {
        hook();
    }
    Ok(())
}

/// Refuse when a fold list is pending but this exit writes no fresh lease;
/// `why` (empty, or starting with "; ") says which route wrote none.
pub(crate) fn refuse_unconsumed(why: &str) -> Result<()> {
    with_state(|s| match s.consumed {
        true => Ok(()),
        false => bail!("--fold needs a fresh lease for {}{why}", s.lead),
    })
    .map(drop)
}

/// The admitted fold list for a fresh lease scoped to `owns`, or empty when
/// none is pending. A pending list for another scope refuses.
pub(crate) fn take_for(store: Option<&RequirementsStore>, owns: &str) -> Result<Vec<String>> {
    let key = store.and_then(|st| {
        let i = st.resolve_unambiguous_index(owns).ok()??;
        Some(st.requirements[i].id.to_string())
    });
    let keys = with_state(|s| match (&s.lead_key, s.consumed) {
        (Some(lead), false) if key.as_ref() == Some(lead) => Ok(s.keys.clone()),
        _ => bail!(
            "--fold needs a fresh lease for {}; this lease is for {owns}",
            s.lead
        ),
    })?;
    Ok(keys.unwrap_or_default())
}

/// Publish the lease at `lease_file`, once `check` (if ownership is on) finds
/// no other lane on a folded spec. With no fold pending this is the
/// ordinary atomic write. With one, the bytes are staged first; then the grant
/// the fold was admitted under must still be the presented grant (same ID)
/// and, under its record lock (the one revocation takes), unrevoked,
/// unexpired and of the admitted advisor or dispatch seat, while the staged
/// file is renamed into place. Any refusal removes the staged file, so no
/// lease is written.
pub(crate) fn publish(
    check: Option<&Check>,
    root: &Path,
    lease_file: &Path,
    body: &str,
) -> Result<()> {
    check.map_or(Ok(()), |check| check.run(true))?;
    let Some((grant, seat)) = with_state(|s| Ok((s.grant.clone(), s.seat.clone())))? else {
        return aida_core::write_atomic(lease_file, body).map_err(Into::into);
    };
    let staged = lease_file.with_extension(format!("fold.{}.tmp", uuid::Uuid::new_v4()));
    std::fs::write(&staged, body)?;
    let published = (|| {
        #[cfg(test)]
        if let Some(hook) = BEFORE_WRITE.with(|h| h.borrow_mut().take()) {
            hook();
        }
        let prefix: String = grant.chars().take(8).collect();
        // The presented grant must be the admitted one. Its revocation and
        // expiry are judged under the record lock below, so a revocation
        // racing this check is still seen.
        let presented = match crate::gate::seat_authority::grant_check(root) {
            GrantCheck::Valid(held) => held.id,
            GrantCheck::Rejected {
                id,
                reason: GrantRejection::Revoked { .. } | GrantRejection::Expired { .. },
                ..
            } => id,
            other => {
                let why = require_fold_grant(other).err().map(|e| e.to_string());
                let why = why.unwrap_or_default();
                bail!("--fold: grant {prefix} no longer holds at the lease write ({why}); no lease was written")
            }
        };
        if presented != grant {
            let presented: String = presented.chars().take(8).collect();
            bail!("--fold: grant {prefix} was replaced by {presented} before the lease write; no lease was written");
        }
        crate::gate::seat_authority::with_live_grant_locked(&grant, &seat, || {
            std::fs::rename(&staged, lease_file).map_err(Into::into)
        })
        .map_err(|why| anyhow::anyhow!("--fold: grant {prefix} no longer holds at the lease write ({why:#}); no lease was written"))
    })();
    if published.is_err() {
        let _ = std::fs::remove_file(&staged);
    }
    published
}

/// After the lease write: mark the list recorded and say what that means.
pub(crate) fn consumed() {
    let _ = with_state(|s| {
        s.consumed = true;
        if !s.shown.is_empty() {
            let names = s.shown.join(", ");
            eprintln!("folded {names} into this lane's lease: {RESERVES_NOTHING}");
        }
        Ok(())
    });
}
