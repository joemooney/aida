//! Stale-definition and behind-base ship gates.
// trace:STORY-1889 | ai:claude
// mandate-gate

use crate::pr_cmd::{fetch_ship_refs, pr_ship_target_branch};
use crate::{pr_stale_check_warning, StaleCheckWarning};

/// The stale-definition gate's own predicate: PR `pr_number`'s base branch
/// and the staleness warning its ship branch carries against it. A warning
/// carries head/base workflow digests for [`behind_base_gate_on`], so
/// `aida pr ship-batch` reads this, never a re-implementation.
// trace:STORY-1887 | ai:claude
pub(crate) fn ship_stale_definition_warning(
    project_root: &std::path::Path,
    ship_branch: &str,
    pr_number: u64,
) -> (String, Option<StaleCheckWarning>) {
    let base_branch = pr_ship_target_branch(pr_number);
    let base_ref = format!("origin/{base_branch}");
    let warning = pr_stale_check_warning(project_root, ship_branch, &base_ref);
    (base_branch, warning)
}

/// What the stale gate does with PR `pr_number`'s staleness against
/// `base_branch`: `Ok` ships, `Err` is the refusal. TASK-1606 refused only a
/// green that predates a CI-definition change. STORY-1690: a head missing
/// ANY commit on the base refuses, and no flag overrides it — two PRs each
/// green on its own base can break main together (#2599/#2597), so a behind
/// head needs testing on the current base.
// trace:TASK-1606 | ai:codex
// trace:STORY-1690 | ai:claude
// trace:STORY-2401 | ai:codex
// trace:BUG-3046 | ai:codex
pub(crate) fn stale_gate_decision(
    pr_number: u64,
    base_branch: &str,
    warning: Option<&StaleCheckWarning>,
    override_stale_check: bool,
    suggest_train: bool,
) -> std::result::Result<(), String> {
    let Some(warning) = warning else {
        return Ok(());
    };
    let definition = if warning.head_digest == warning.base_digest {
        String::new()
    } else {
        format!(
            " Its CI also ran against an OLDER definition of the check ({} changed since).",
            warning.definition_files.join(", ")
        )
    };
    let flag = if override_stale_check {
        " `--override-stale-check` does not ship a head that is behind its base."
    } else {
        ""
    };
    let advice = if suggest_train {
        format!(
            "Land it with `aida pr train {pr_number}` (it tests the PR on top of the \
                 current {base_branch} before merging), or merge"
        )
    } else {
        "Merge".into()
    };
    Err(format!(
        "PR-{pr_number}'s head is {} commit(s) behind {base_branch}, so its green was never \
         tested together with them; two PRs each green on its own base can still turn \
         {base_branch} red together.{definition} {advice} \
         {base_branch} into the branch, wait for green, and ship again.{flag}",
        warning.behind_commits,
    ))
}

/// The behind-base gate's outcome for PR `pr_number`: `staleness` is the
/// fail-closed [`crate::pr_stale_check`] result (or the fetch error). A head
/// behind its base refuses as `BehindBase`, or `StaleDefinition` when a CI
/// definition digest differs; staleness that cannot be computed refuses too.
// trace:STORY-1690 | ai:claude
// trace:STORY-2401 | ai:codex
pub(crate) fn behind_base_refusal(
    pr_number: u64,
    base_branch: &str,
    staleness: std::result::Result<Option<StaleCheckWarning>, String>,
    flag: bool,
    train: bool,
) -> std::result::Result<(), (crate::gate::ship::ShipRefusal, String)> {
    use crate::gate::ship::ShipRefusal;
    let warning = staleness.map_err(|e| {
        let advice = if train {
            format!("or land it with `aida pr train {pr_number}`")
        } else {
            "then ship again".into()
        };
        (
            ShipRefusal::BehindBase,
            format!(
                "PR-{pr_number}: whether its head is behind {base_branch} could not be \
                 computed ({e}), so its green may be stale; refusing rather than shipping it. \
                 Fix the fetch, {advice}."
            ),
        )
    })?;
    let kind = if warning
        .as_ref()
        .is_some_and(|w| w.head_digest != w.base_digest)
    {
        ShipRefusal::StaleDefinition
    } else {
        ShipRefusal::BehindBase
    };
    stale_gate_decision(pr_number, base_branch, warning.as_ref(), flag, train)
        .map_err(|refusal| (kind, refusal))
}

/// The behind-base gate, live: fetch the base and the head, then refuse a
/// head behind its base. `aida pr ship` (both preflight passes) and the
/// drain's merge phase call it.
// trace:TASK-1606 | ai:codex
// trace:STORY-1690 | ai:claude
pub(crate) fn behind_base_gate_on(
    project_root: &std::path::Path,
    ship_branch: &str,
    pr_number: u64,
    base_branch: &str,
    flag: bool,
    train: bool,
) -> std::result::Result<(), (crate::gate::ship::ShipRefusal, String)> {
    let staleness = fetch_ship_refs(project_root, base_branch, ship_branch).and_then(|()| {
        crate::pr_stale_check(project_root, ship_branch, &format!("origin/{base_branch}"))
    });
    behind_base_refusal(pr_number, base_branch, staleness, flag, train)
}

/// Fetch `base_branch` and `ship_branch` from `origin` into their remote
/// refs, for a gate decision that must judge them as they are now. The
/// gate's one route to the command layer's fetch (promotion 23 review F3).
// trace:STORY-2903 | ai:claude
pub(crate) fn fetch_refs(
    project_root: &std::path::Path,
    base_branch: &str,
    ship_branch: &str,
) -> std::result::Result<(), String> {
    crate::pr_cmd::fetch_ship_refs(project_root, base_branch, ship_branch)
}

/// Resolve an admitted or local landing target.
// trace:STORY-2903 trace:TASK-HOME-2095 | ai:codex
pub(crate) fn target_branch(root: &std::path::Path, observed: &str) -> String {
    if observed.is_empty() {
        crate::forge::default_branch_of(root)
    } else {
        observed.to_owned()
    }
}
