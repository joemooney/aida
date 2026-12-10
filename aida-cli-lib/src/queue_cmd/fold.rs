//! `aida queue work SPEC --fold A,B`: an advisor-approved fold list recorded
//! on the lease this pickup writes. Record only: it reserves nothing yet.
// trace:TASK-3870 | ai:claude
use crate::gate::seat_authority::{GrantCheck, GrantRejection};
use aida_core::RequirementStatus::{Approved, InProgress};
use aida_core::{RequirementType, RequirementsStore};
use anyhow::{bail, Result};
use std::cell::RefCell;
use std::path::Path;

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

/// Publish the lease at `lease_file`. With no fold pending this is the
/// ordinary atomic write. With one, the bytes are staged first; then the grant
/// the fold was admitted under must still be the presented grant (same ID)
/// and, under its record lock (the one revocation takes), unrevoked,
/// unexpired and of the admitted advisor or dispatch seat, while the staged
/// file is renamed into place. Any refusal removes the staged file, so no
/// lease is written.
pub(crate) fn publish(root: &Path, lease_file: &Path, body: &str) -> Result<()> {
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
