//! `aida queue work SPEC --fold A,B`: an advisor-approved fold list recorded
//! on the lease, which claims every folded spec for the lease's lifetime.
// trace:TASK-3870 | ai:claude
use crate::gate::seat_authority::GrantCheck;
use crate::SessionLease;
use aida_core::{RequirementStatus, RequirementType, RequirementsStore};
use anyhow::{bail, Result};
use std::cell::RefCell;

/// Only an advisor or dispatch grant may fold specs into a lane.
pub(crate) fn require_fold_grant(check: GrantCheck) -> Result<()> {
    let seat = match check {
        GrantCheck::Valid(grant) => crate::gate::dispatch_deps::canonical_role_name(&grant.seat),
        GrantCheck::Absent => bail!("--fold needs an advisor or dispatch grant; none is held"),
        GrantCheck::Rejected { id, reason, .. } => {
            bail!("--fold needs an advisor or dispatch grant; grant {id} is refused: {reason:?}")
        }
    };
    if seat != "advisor" && seat != "dispatch" {
        bail!("--fold needs an advisor or dispatch grant; this session holds a {seat} grant");
    }
    Ok(())
}

/// Check every folded ID. Returns the lease spec's spellings and the folded
/// IDs as stored, in order. `open_prs` lists the open PRs naming an ID; an
/// error refuses (no proof of none).
pub(crate) fn validate(
    store: &RequirementsStore,
    spec: &str,
    fold: &[String],
    leases: &[SessionLease],
    is_live: impl Fn(&SessionLease) -> bool,
    open_prs: impl Fn(&str) -> Result<Vec<u64>, String>,
) -> Result<(Vec<String>, Vec<String>)> {
    let lead = match store.resolve_unambiguous_index(spec) {
        Ok(Some(i)) => &store.requirements[i],
        _ => bail!("--fold: cannot resolve the lease spec {spec}"),
    };
    let names = [
        Some(spec),
        lead.spec_id.as_deref(),
        lead.agreed_id.as_deref(),
    ];
    let names: Vec<String> = names.into_iter().flatten().map(str::to_string).collect();
    let mut out: Vec<String> = Vec::new();
    for raw in fold.iter().map(|f| f.trim()) {
        let req = match store.resolve_unambiguous_index(raw) {
            Ok(Some(i)) => &store.requirements[i],
            _ => bail!("--fold: {raw} is not a known spec"),
        };
        let (stored, shown) = (req.display_id(), req.friendly_id()); // canonical-id: stored on the lease
        if req.id == lead.id {
            bail!("--fold: {shown} is the lease spec itself");
        }
        if out.iter().any(|o| o.eq_ignore_ascii_case(&stored)) {
            bail!("--fold: {shown} is listed more than once");
        }
        if req.req_type == RequirementType::Epic {
            bail!("--fold: {shown} is an epic");
        }
        if !matches!(
            req.status,
            RequirementStatus::Approved | RequirementStatus::InProgress
        ) {
            bail!(
                "--fold: {shown} is {:?}, not Approved or In Progress",
                req.status
            );
        }
        let ids = [stored.as_str(), req.spec_id.as_deref().unwrap_or("")];
        if let Some(l) = crate::leases::live_spec_claim_by_other(leases, None, &ids, &is_live) {
            bail!("--fold: {shown} is held by live session {}", l.id);
        }
        match open_prs(&stored) {
            Ok(prs) if prs.is_empty() => {}
            Ok(prs) => bail!("--fold: {shown} already has open PR #{}", prs[0]),
            Err(why) => bail!("--fold: cannot check open PRs for {shown}: {why}"),
        }
        out.push(stored);
    }
    Ok((names, out))
}

thread_local! {
    static PENDING: RefCell<Option<(Vec<String>, Vec<String>)>> = const { RefCell::new(None) };
}

/// Holds a validated fold list for the lease this thread's pickup writes;
/// cleared on drop, like `gate::review_authority::as_launcher`.
pub(crate) struct Pending;

impl Pending {
    /// `names` are the spellings of the lease spec the fold applies to.
    pub(crate) fn install(names: Vec<String>, folded: Vec<String>) -> Self {
        PENDING.with(|p| *p.borrow_mut() = Some((names, folded)));
        Pending
    }
}

impl Drop for Pending {
    fn drop(&mut self) {
        PENDING.with(|p| *p.borrow_mut() = None);
    }
}

/// The fold list for a lease scoped to `owns`, or empty.
pub(crate) fn pending_for(owns: &str) -> Vec<String> {
    PENDING.with(|p| match &*p.borrow() {
        Some((names, folded)) if names.iter().any(|n| n.eq_ignore_ascii_case(owns)) => {
            folded.clone()
        }
        _ => Vec::new(),
    })
}
