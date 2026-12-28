//! STORY-1649: the cheap "where did this spec ship?" read against the default
//! branch, and its two consumers — the one-line `linkage:` scalar on the TOON
//! `aida show` surface, and the warning `aida edit --status completed` prints
//! when a code spec is completed with no shipped commit.
//!
//! Deliberately NOT `collect_git_linkage`: that walks every ref (`git log
//! --all`, ~0.6s on a 70k-commit repo) and, for in-flight work, up to twenty
//! `git branch --contains` calls. The default TOON read path has a latency
//! contract (BUG-1480, BUG-1594), so this scan looks only at the default branch
//! refs — the remote-tracking `origin/<default>` first, then the local
//! `<default>` — which is one bounded `git log <ref> --grep` plus one
//! fixed-string `git grep` per ref (~65 ms + ~70 ms measured on this repo).
//!
//! The corroboration rule is the doctor's `completed-without-commit` rule
//! (TASK-673 / TASK-1089): a commit on the default branch whose message names
//! the spec (plan commits and `update SPEC` bookkeeping excluded, via the same
//! `referenced_spec_ids_from_messages` the scan uses), OR a tracked file at
//! that ref carrying a `trace:SPEC-ID` comment. Sharing the message filter is
//! the baseline for both reads. The `aida show` line and the completion warning
//! also find the label form of an ID; the doctor does not.
//!
//! Advisor amendment A1: `gh pr merge` lands on the remote first; the local
//! default branch is often stale when the agent runs `--status completed`.
//! Both refs are consulted, and when neither carries the spec the warning says
//! to `git fetch` rather than asserting nothing shipped.
// trace:STORY-1649 | ai:claude

use crate::scan_completed_without_commit;
use crate::{
    completed_without_commit_expects_code, completed_without_commit_opted_out,
    parse_squash_pr_number, referenced_spec_ids_from_messages, resolve_default_branch_ref,
    resolve_default_branch_ref_until, BoundedCommandOutput,
};
use anyhow::Result;
use colored::Colorize;
use std::{collections::HashSet, path::Path, time::Instant};

/// The default-branch refs a linkage scan consults, in scan order:
/// remote-tracking first (the merged-on-GitHub truth), local second.
// trace:STORY-1649 | ai:claude
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct DefaultBranchRefs {
    /// `origin/<default>`, when that remote-tracking ref exists.
    pub(crate) remote: Option<String>,
    /// Local `<default>`, when that branch exists.
    pub(crate) local: Option<String>,
}

impl DefaultBranchRefs {
    /// Scan order: remote-tracking ref, then local.
    pub(crate) fn in_scan_order(&self) -> Vec<String> {
        self.remote
            .iter()
            .chain(self.local.iter())
            .cloned()
            .collect()
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.remote.is_none() && self.local.is_none()
    }
}

/// What the default branch says about one spec.
// trace:STORY-1649 | ai:claude
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct DefaultBranchLinkage {
    /// Every ref consulted, in scan order.
    pub(crate) scanned_refs: Vec<String>,
    /// The first ref that corroborated the spec (commit or trace comment).
    pub(crate) found_on: Option<String>,
    /// `(short_sha, subject)` of the landing commits on `found_on`, newest first.
    pub(crate) commits: Vec<(String, String)>,
    // trace:BUG-3011 | ai:codex
    pub(crate) has_completion: bool,
    /// Short SHAs of commits on `found_on` that only mention the spec, newest first.
    pub(crate) mentions: Vec<String>,
    /// Distinct tracked files at `found_on` carrying a `trace:SPEC-ID` comment.
    pub(crate) trace_files: usize,
    /// PR number parsed from the newest squash-merge subject (`(#NN)`).
    pub(crate) shipped_pr: Option<u64>,
    /// BUG-1993: a git call ran past [`SHIPPED_SCAN_BUDGET`], so a missing
    /// corroboration means "unknown", not "not shipped".
    pub(crate) scan_incomplete: bool,
}

impl DefaultBranchLinkage {
    /// The doctor's corroboration rule: a referencing commit or a tracked
    /// trace comment on the default branch.
    pub(crate) fn corroborated(&self) -> bool {
        self.found_on.is_some()
    }
}

/// BUG-1993: the wall-clock budget for one whole default-branch scan (the
/// ancestor check plus a `git log` and a `git grep` per ref). Measured on this
/// repo (73k commits, 2026-10-14): ~60 ms per log, ~80 ms per grep, under
/// 10 ms for the ancestor check. The headroom is for a loaded host; past it
/// the scan reports itself incomplete instead of "not shipped".
// trace:BUG-1993 | ai:claude
pub(crate) const SHIPPED_SCAN_BUDGET: std::time::Duration = std::time::Duration::from_secs(3);

/// A Git read ran out of time or failed the pinned scan’s completeness checks.
#[derive(Debug)]
pub(crate) struct ScanTimedOut;

/// [`git_out`], bounded by the scan `deadline`. `Ok(None)` is a git error or
/// non-zero exit, as with `git_out`; `Err` means the deadline passed, either
/// before the spawn or while git ran.
// trace:BUG-1993 | ai:claude
fn git_out_until(
    project_root: &Path,
    args: &[&str],
    deadline: Instant,
    strict: bool,
) -> Result<Option<String>, ScanTimedOut> {
    let remaining = deadline.saturating_duration_since(Instant::now());
    if remaining.is_zero() {
        return Err(ScanTimedOut);
    }
    let mut cmd = std::process::Command::new("git");
    cmd.arg("-C").arg(project_root).args(args);
    // trace:BUG-2402 | ai:codex
    let output =
        crate::bounded_process::run_bounded_inner(cmd, remaining, u64::MAX, false, false, strict)
            .map_or(BoundedCommandOutput::SpawnFailed, |(output, _, _)| output);
    if strict && Instant::now() >= deadline {
        return Err(ScanTimedOut);
    }
    match output {
        BoundedCommandOutput::Completed(o)
            if o.status.success() && (!strict || args[0] != "grep" || !o.stdout.is_empty()) =>
        {
            let text = String::from_utf8_lossy(&o.stdout);
            Ok(Some(if strict {
                text.into_owned()
            } else {
                text.trim_end().into()
            }))
        }
        BoundedCommandOutput::TimedOut => Err(ScanTimedOut),
        BoundedCommandOutput::Completed(o)
            if args[0] == "grep" && o.status.code() == Some(1) && o.stdout.is_empty() =>
        {
            Ok(None)
        }
        _ if strict => Err(ScanTimedOut),
        _ => Ok(None),
    }
}

fn git_out(project_root: &std::path::Path, args: &[&str]) -> Option<String> {
    std::process::Command::new("git")
        .arg("-C")
        .arg(project_root)
        .args(args)
        .output()
        .ok()
        .filter(|o| o.status.success())
        .map(|o| String::from_utf8_lossy(&o.stdout).trim_end().to_string())
}

fn ref_exists(project_root: &std::path::Path, full_ref: &str) -> bool {
    git_out(
        project_root,
        &["rev-parse", "--verify", "--quiet", full_ref],
    )
    .is_some()
}

fn ref_exists_until(
    project_root: &std::path::Path,
    full_ref: &str,
    deadline: std::time::Instant,
) -> std::result::Result<bool, ScanTimedOut> {
    Ok(git_out_until(
        project_root,
        &["rev-parse", "--verify", "--quiet", full_ref],
        deadline,
        false,
    )?
    .is_some())
}

/// Resolve the default branch the way the doctor scan does
/// (`resolve_default_branch_ref`: `origin/HEAD`, then `init.defaultBranch`,
/// then `main`/`master`), then expand it to BOTH the remote-tracking and the
/// local form of that name, keeping only the refs that exist.
// trace:STORY-1649 | ai:claude
pub(crate) fn default_branch_refs(project_root: &std::path::Path) -> DefaultBranchRefs {
    let expanded = expand_default_branch_refs(
        Ok::<_, std::convert::Infallible>(resolve_default_branch_ref(project_root)),
        |full_ref| Ok(ref_exists(project_root, full_ref)),
    );
    match expanded {
        Ok(refs) => refs,
        Err(never) => match never {},
    }
}

// trace:BUG-1993 | ai:antigravity
pub(crate) fn default_branch_refs_until(
    project_root: &std::path::Path,
    deadline: std::time::Instant,
) -> std::result::Result<DefaultBranchRefs, ScanTimedOut> {
    expand_default_branch_refs(
        resolve_default_branch_ref_until(project_root, deadline).map_err(|_| ScanTimedOut),
        |full_ref| ref_exists_until(project_root, full_ref, deadline),
    )
}

/// The one expansion of a resolved default branch into its existing remote
/// and local refs, shared by [`default_branch_refs`] and its bounded twin so
/// the two cannot drift. `exists` checks one full ref; an `Err` from it or
/// from `resolved` (the bounded twin's deadline) passes straight through.
// trace:TASK-2000 trace:TASK-1999 | ai:claude
fn expand_default_branch_refs<E>(
    resolved: std::result::Result<Option<String>, E>,
    mut exists: impl FnMut(&str) -> std::result::Result<bool, E>,
) -> std::result::Result<DefaultBranchRefs, E> {
    let Some(resolved) = resolved? else {
        return Ok(DefaultBranchRefs::default());
    };
    let name = resolved
        .strip_prefix("origin/")
        .unwrap_or(resolved.as_str())
        .to_string();
    let remote_short = format!("origin/{name}");
    let remote = exists(&format!("refs/remotes/{remote_short}"))?.then_some(remote_short);
    let local = exists(&format!("refs/heads/{name}"))?.then_some(name);
    Ok(DefaultBranchRefs { remote, local })
}

/// Upper-cased spec ids named by trace tokens on one line, with any
/// criterion suffix (`.A1`) dropped — the same token shape the doctor's
/// `git grep -o` regex yields, so a criterion-suffixed trace comment
/// corroborates its spec here exactly as it does there.
// trace:STORY-1649 | ai:claude
fn trace_tokens(line: &str) -> Vec<String> {
    line.split("trace:")
        .skip(1)
        .filter_map(|rest| {
            let end = rest
                .find(|c: char| !(c.is_ascii_alphanumeric() || c == '-'))
                .unwrap_or(rest.len());
            let token = &rest[..end];
            let first_alpha = token
                .chars()
                .next()
                .is_some_and(|c| c.is_ascii_alphabetic());
            (first_alpha && token.contains('-')).then(|| token.to_ascii_uppercase())
        })
        .collect()
}

// trace:BUG-3022 | ai:codex
pub(crate) fn spellings(id: &str) -> impl Iterator<Item = std::borrow::Cow<'_, str>> {
    let other = aida_core::id_identity::IdKey::parse(id)
        .filter(|key| key.is_node_local())
        .and_then(|_| id.split_once('-'))
        .map(|(prefix, rest)| format!("{prefix}-{}", rest.to_ascii_lowercase()))
        .map(|lower| match lower == id {
            true => id.to_ascii_uppercase(),
            false => lower,
        })
        .filter(|alternate| alternate != id);
    std::iter::once(std::borrow::Cow::Borrowed(id)).chain(other.map(std::borrow::Cow::Owned))
}

/// Referencing commits on `git_ref` — (short SHA, subject, message), newest first —
/// by the doctor's message rule. The `-F --grep` is only a prefilter (it
/// also matches `TASK-10` for `TASK-1`); every candidate message is then run
/// through `referenced_spec_ids_from_messages`, which applies the exact-token
/// match and the plan-commit / bookkeeping exclusions the scan applies.
// trace:STORY-1649 | ai:claude
fn referencing_commits(
    project_root: &std::path::Path,
    git_ref: &str,
    wanted: &HashSet<String>,
    label: Option<&str>,
    deadline: std::time::Instant,
    strict: bool,
) -> Result<Commits, ScanTimedOut> {
    let mut args = vec!["log", git_ref, "-F"];
    // trace:BUG-2402 | ai:codex
    if strict {
        args.extend(["--no-show-signature", "--encoding=UTF-8", "-z"]);
        args.push("--pretty=tformat:%h%x00%s%x00%B");
    } else {
        args.push("--pretty=format:%h%x1f%s%x1f%B%x1e");
    }
    let patterns: Vec<_> = wanted.iter().flat_map(|id| spellings(id)).collect();
    for id in &patterns {
        args.push("--grep");
        args.push(id.as_ref());
    }
    args.extend(label.into_iter().flat_map(|id| ["--grep", id]));
    // BUG-1958: `--` ends the revision list, so a tracked path named like
    // the branch (`main`, `origin/main`) cannot make git reject the ref as
    // ambiguous — a swallowed error here would read as "nothing shipped".
    // trace:BUG-1958 | ai:claude
    args.push("--");
    let Some(log) = git_out_until(project_root, &args, deadline, strict)? else {
        return Ok(Vec::new());
    };
    // "update <ID>", any form of ID: refuses the whole message, body included.
    static BOOKKEEPING: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(r"(?i)^update\s+[a-z][a-z0-9]*(?:-[a-z0-9]+)*-[0-9]+$").unwrap()
    });
    let reference = |sha: &str, subject: &str, message: &str| {
        // trace:BUG-3010 | ai:codex
        let labeled = label.is_some_and(|id| {
            !subject.is_empty()
                && !crate::zen_drive_root::is_plan_commit_subject(subject)
                && !BOOKKEEPING.is_match(subject.trim())
                && message
                    .split(|c: char| !c.is_alphanumeric() && c != '-')
                    .any(|token| token == id)
        });
        (labeled || !wanted.is_disjoint(&referenced_spec_ids_from_messages([message])))
            .then(|| (sha.to_string(), subject.to_string(), message.to_string()))
    };
    // trace:BUG-2402 | ai:codex
    if strict && !log.is_empty() {
        let mut fields = log.strip_suffix('\0').ok_or(ScanTimedOut)?.split('\0');
        let mut commits = Vec::new();
        while let Some(sha) = fields.next() {
            if sha.is_empty() || !sha.bytes().all(|b| b.is_ascii_hexdigit()) {
                return Err(ScanTimedOut);
            }
            let subject = fields.next().ok_or(ScanTimedOut)?;
            commits.extend(reference(sha, subject, fields.next().ok_or(ScanTimedOut)?));
        }
        return Ok(commits);
    }
    Ok(log
        .split('\u{1e}')
        .filter_map(|record| {
            let record = record.trim_start_matches(['\n', '\r']);
            if record.is_empty() {
                return None;
            }
            let mut parts = record.splitn(3, '\u{1f}');
            reference(parts.next()?, parts.next()?, parts.next().unwrap_or(""))
        })
        .collect())
}

/// Distinct tracked files at `git_ref` whose content carries a trace token
/// for a wanted id (exact token: a longer id that merely shares the prefix,
/// like `TASK-10` for `TASK-1`, does not count).
// trace:STORY-1649 | ai:claude
fn trace_files_on_ref(
    project_root: &std::path::Path,
    git_ref: &str,
    wanted: &HashSet<String>,
    deadline: std::time::Instant,
    strict: bool,
) -> Result<usize, ScanTimedOut> {
    // BUG-1958: `-z` NUL-terminates the `<ref>:<path>` head so a path that
    // itself contains ':' parses intact, and `--` keeps a path named like the
    // branch from making the ref ambiguous. trace:BUG-1958 | ai:claude
    let mut args: Vec<String> = vec!["grep".into(), "-I".into(), "-F".into(), "-z".into()];
    for id in wanted.iter().flat_map(|id| spellings(id)) {
        args.push("-e".into());
        args.push(format!("trace:{id}"));
    }
    args.push(git_ref.to_string());
    args.push("--".into());
    let arg_refs: Vec<&str> = args.iter().map(String::as_str).collect();
    let Some(hits) = git_out_until(project_root, &arg_refs, deadline, strict)? else {
        return Ok(0);
    };
    if !strict {
        return Ok(count_trace_hit_files(&hits, git_ref, wanted));
    }
    // trace:BUG-2402 | ai:codex
    let prefix = format!("{git_ref}:");
    let mut files = HashSet::new();
    let mut rest = hits.as_str();
    while !rest.is_empty() {
        let (head, tail) = rest.split_once('\0').ok_or(ScanTimedOut)?;
        let path = head
            .strip_prefix(&prefix)
            .filter(|p| !p.is_empty())
            .ok_or(ScanTimedOut)?;
        let (content, next) = tail.split_once('\n').ok_or(ScanTimedOut)?;
        if trace_tokens(content).iter().any(|id| wanted.contains(id)) {
            files.insert(path);
        }
        rest = next;
    }
    Ok(files.len())
}

/// Distinct files in `git grep -z <ref>` output (`<ref>:<path>\0<line>` per
/// hit) whose matched line carries a trace token for a wanted id. Splitting
/// on the NUL, not the first ':', is what keeps a ':' in the path from being
/// read as the start of the content.
// trace:BUG-1958 | ai:claude
fn count_trace_hit_files(hits: &str, git_ref: &str, wanted: &HashSet<String>) -> usize {
    let prefix = format!("{git_ref}:");
    let mut files: HashSet<&str> = HashSet::new();
    for line in hits.lines() {
        let Some((head, content)) = line.split_once('\0') else {
            continue;
        };
        let Some(path) = head.strip_prefix(&prefix) else {
            continue;
        };
        if trace_tokens(content).iter().any(|t| wanted.contains(t)) {
            files.insert(path);
        }
    }
    files.len()
}

/// The refs worth scanning, in scan order. BUG-1958: when the local default
/// branch is the same commit as the remote-tracking ref, or an ancestor of
/// it, it is dropped, halving the cost of the common unshipped-spec read. A
/// local branch ahead of (or diverged from) the remote is still scanned.
///
/// For commit history the drop loses nothing: every commit on local is also
/// on the remote. The `git grep <ref>` trace scan is different: it reads the
/// tip tree only, so a `trace:` comment deleted upstream while local is
/// behind would have corroborated on local and now does not (shipped=false).
/// That is acceptable — the remote tip is the truthful current answer, and
/// local's stale tree only reflects an older state of the same history.
///
/// One `git merge-base --is-ancestor <local> <remote>` covers both cases (a
/// commit is its own ancestor). Fail-safe: any git error (missing ref, no
/// merge base, git unavailable, or the BUG-1993 `deadline` passing) reads as
/// "not covered", so both refs are scanned.
// trace:BUG-1958 | ai:claude
pub(crate) fn refs_worth_scanning(
    project_root: &std::path::Path,
    refs: &DefaultBranchRefs,
    deadline: std::time::Instant,
) -> Vec<String> {
    let (Some(remote), Some(local)) = (refs.remote.as_deref(), refs.local.as_deref()) else {
        return refs.in_scan_order();
    };
    // `git_out` is `Some` only on exit 0: exit 1 (not an ancestor) and any
    // error both come back `None`.
    let covered = matches!(
        git_out_until(
            project_root,
            &["merge-base", "--is-ancestor", local, remote],
            deadline,
            false,
        ),
        Ok(Some(_))
    );
    if covered {
        vec![remote.to_string()]
    } else {
        refs.in_scan_order()
    }
}

/// The cheap scan: consult the default-branch refs in order and stop at the
/// first one that corroborates any of `ids`. BUG-1993: the whole scan shares
/// one [`SHIPPED_SCAN_BUDGET`]; running out sets `scan_incomplete`.
// trace:STORY-1649 | ai:claude
#[cfg(test)]
pub(crate) fn scan_default_branch_linkage(
    project_root: &std::path::Path,
    ids: &[String],
) -> DefaultBranchLinkage {
    scan_default_branch_linkage_within(project_root, ids, SHIPPED_SCAN_BUDGET)
}

/// TASK-2314: does the authoritative default-branch ref (`origin/<default>`,
/// falling back to local `<default>` only when no remote tracking ref exists)
/// carry a merged commit referencing any of `ids`? Unlike
/// [`DefaultBranchLinkage::corroborated`], a `trace:` comment in a tracked
/// file on the default branch does not count here — a trace-derived mandate
/// exclusion already has a `trace:` comment in the touched file, so only a
/// referencing commit on the default branch proves the spec shipped. TASK-1863:
/// when `origin/<default>` exists and local `<default>` has diverged with
/// local-only commits, only `origin/<default>` is consulted so an unpushed
/// local commit on `main` cannot corroborate a trace exclusion. Fails
/// closed (`false`) when no default branch resolves or the scan times out.
// trace:TASK-2314 trace:TASK-1863 | ai:agy
pub(crate) fn has_shipped_commit_on_default_branch(
    project_root: &std::path::Path,
    ids: &[String],
) -> bool {
    let deadline = std::time::Instant::now() + SHIPPED_SCAN_BUDGET;
    let wanted: HashSet<String> = ids
        .iter()
        .map(|id| id.trim().to_ascii_uppercase())
        .filter(|id| !id.is_empty())
        .collect();
    if wanted.is_empty() {
        return false;
    }
    let Ok(branch_refs) = default_branch_refs_until(project_root, deadline) else {
        return false;
    };
    let Some(git_ref) = branch_refs.remote.or(branch_refs.local) else {
        return false;
    };
    let Ok(commits) = referencing_commits(project_root, &git_ref, &wanted, None, deadline, false)
    else {
        return false;
    };
    !commits.is_empty()
}

// trace:BUG-1993 | ai:claude
#[cfg(test)]
pub(crate) fn scan_default_branch_linkage_within(
    project_root: &std::path::Path,
    ids: &[String],
    budget: std::time::Duration,
) -> DefaultBranchLinkage {
    let deadline = std::time::Instant::now() + budget;
    scan_refs_until(project_root, ids, None, deadline, false)
}

#[cfg(test)]
pub(crate) fn scan_default_branch_linkage_until(
    project_root: &std::path::Path,
    ids: &[String],
    deadline: std::time::Instant,
) -> DefaultBranchLinkage {
    scan_refs_until(project_root, ids, None, deadline, true)
}

// trace:BUG-2402 | ai:codex
type Commits = Vec<(String, String, String)>;

/// None for a mention, Some(false) for parts only, Some(true) for completion.
// trace:BUG-2954 BUG-3011 | ai:codex
fn lands_spec(subject: &str, message: &str, wanted: &HashSet<String>) -> Option<bool> {
    let body_items = message
        .lines()
        .skip_while(|line| line.trim_ascii().is_empty())
        .skip_while(|line| !line.trim_ascii().is_empty())
        .filter_map(|line| line.strip_prefix("* ").or_else(|| line.strip_prefix("- ")));
    std::iter::once(subject)
        .chain(body_items)
        .filter_map(|line| landing_line_matches(line, wanted))
        .max()
}

// trace:BUG-2954 | ai:codex
fn landing_line_matches(mut tail: &str, wanted: &HashSet<String>) -> Option<bool> {
    use crate::pr_lookup::{claim_group_tokens, looks_like_spec_id};
    use aida_core::node_alias::{expand_or_keep, expand_spec_id};
    use std::sync::LazyLock;

    static SUFFIX: LazyLock<regex::Regex> = LazyLock::new(|| {
        regex::Regex::new(r" \[promotion [0-9]+\]$|\(#[0-9]+\)$|\(([^()]*)\)$").unwrap()
    });
    let mut part = None;
    while let Some(suffix) = SUFFIX.captures(tail.trim_end()) {
        tail = &tail[..suffix.get(0).unwrap().start()];
        let Some(group) = suffix.get(1) else { continue };
        let tokens = || claim_group_tokens(group.as_str());
        let lead = tokens().next().unwrap_or_default().to_ascii_lowercase();
        let is_ref = matches!(lead.as_str(), "ref" | "refs");
        if !is_ref && !looks_like_spec_id(&lead) {
            break;
        }
        if tokens().any(|id| {
            // Match as written first on purpose. A literal stored ID colliding
            // with a label is rare, and checking literals can scan the whole store.
            let id = id.to_ascii_uppercase();
            looks_like_spec_id(&id)
                && (wanted.contains(&id)
                    || (expand_spec_id(&id).is_some_and(|expanded| wanted.contains(&expanded))
                        && wanted.contains(&expand_or_keep(&id))))
        }) {
            if !is_ref {
                return Some(true);
            }
            part = Some(false);
        }
    }
    part
}

#[derive(Default)]
struct RefEvidence {
    commits: Option<Commits>,
    trace_files: Option<usize>,
}

struct Rejected {
    floor: RefEvidence,
}

fn accept_overlap(
    commits: Option<Commits>,
    trace_files: Option<usize>,
) -> Result<RefEvidence, Rejected> {
    if commits.is_some() && trace_files.is_some() {
        return Ok(RefEvidence {
            commits,
            trace_files,
        });
    }
    Err(Rejected {
        floor: RefEvidence {
            commits: commits.filter(|commits| !commits.is_empty()),
            trace_files: trace_files.filter(|&files| files > 0),
        },
    })
}

fn read_ref(
    root: &Path,
    git_ref: &str,
    wanted: &HashSet<String>,
    label: Option<&str>,
    deadline: Instant,
    overlap: bool,
) -> RefEvidence {
    let pin = overlap
        .then(|| {
            let commit = format!("{git_ref}^{{commit}}");
            let args = ["rev-parse", "--verify", "--end-of-options", &commit];
            git_out_until(root, &args, deadline, false)
        })
        .unwrap_or(Ok(None));
    let Ok(pin) = pin else {
        return RefEvidence::default();
    };
    let revision = pin.as_deref().unwrap_or(git_ref);
    let history =
        || referencing_commits(root, revision, wanted, label, deadline, pin.is_some()).ok();
    let trace = || trace_files_on_ref(root, revision, wanted, deadline, pin.is_some()).ok();
    let serial = || {
        let commits = history();
        RefEvidence {
            trace_files: commits.as_ref().and_then(|_| trace()),
            commits,
        }
    };
    if pin.is_none() {
        return serial();
    }
    let (commits, trace_files) = std::thread::scope(|scope| {
        let Ok(worker) = std::thread::Builder::new().spawn_scoped(scope, trace) else {
            return (None, None);
        };
        let commits = std::panic::catch_unwind(history).ok().flatten();
        (commits, worker.join().ok().flatten())
    });
    let floor = match accept_overlap(commits, trace_files) {
        Ok(evidence) => return evidence,
        Err(rejected) => rejected.floor,
    };
    let retry = serial();
    RefEvidence {
        commits: floor.commits.or(retry.commits),
        trace_files: floor.trace_files.or(retry.trace_files),
    }
}

fn scan_refs_until(
    project_root: &std::path::Path,
    ids: &[String],
    label: Option<&str>,
    deadline: Instant,
    overlap: bool,
) -> DefaultBranchLinkage {
    let wanted: HashSet<String> = ids
        .iter()
        .map(|id| id.trim().to_ascii_uppercase())
        .filter(|id| !id.is_empty())
        .collect();
    // Only TOON bounds default-branch resolution. trace:BUG-1993 | ai:codex
    let branches = if overlap {
        default_branch_refs_until(project_root, deadline)
    } else {
        Ok(default_branch_refs(project_root))
    };
    let Ok(branches) = branches else {
        return DefaultBranchLinkage {
            scan_incomplete: !wanted.is_empty(),
            ..Default::default()
        };
    };
    let refs = refs_worth_scanning(project_root, &branches, deadline);
    let mut out = DefaultBranchLinkage {
        scanned_refs: refs.clone(),
        ..Default::default()
    };
    if wanted.is_empty() {
        return out;
    }
    let mut landing_ids = wanted.clone();
    landing_ids.extend(label.map(str::to_owned));
    let mut first_mention = None;
    for git_ref in refs {
        // trace:BUG-2402 | ai:codex
        let evidence = read_ref(project_root, &git_ref, &wanted, label, deadline, overlap);
        let incomplete = evidence.commits.is_none() || evidence.trace_files.is_none();
        let trace_files = evidence.trace_files.unwrap_or_default();
        let commits = evidence.commits.unwrap_or_default();
        if commits.is_empty() && trace_files == 0 {
            out.scan_incomplete |= incomplete;
            continue;
        }
        for (short, subject, message) in commits {
            if let Some(completing) = lands_spec(&subject, &message, &landing_ids) {
                out.has_completion |= completing;
                out.shipped_pr = out.shipped_pr.or_else(|| parse_squash_pr_number(&subject));
                out.commits.push((short, subject));
            } else {
                out.mentions.push(short);
            }
        }
        out.scan_incomplete =
            incomplete || (out.scan_incomplete && out.commits.is_empty() && trace_files == 0);
        out.trace_files = trace_files;
        if out.commits.is_empty() && trace_files == 0 {
            first_mention.get_or_insert((git_ref, std::mem::take(&mut out.mentions)));
            continue;
        }
        out.found_on = Some(git_ref);
        break;
    }
    if let Some((git_ref, mentions)) = first_mention.filter(|_| out.found_on.is_none()) {
        out.found_on = Some(git_ref);
        out.mentions = mentions;
    }
    out
}

/// The ids git may know a spec by: its display id plus the agreed / origin
/// ids, deduplicated — the same set `aida show --format json` scans.
// trace:STORY-1649 | ai:claude
pub(crate) fn spec_lookup_ids(req: &aida_core::Requirement) -> Vec<String> {
    let mut ids = vec![req.display_id()];
    for extra in [req.agreed_id.as_deref(), req.spec_id.as_deref()]
        .into_iter()
        .flatten()
    {
        if !ids.iter().any(|id| id == extra) {
            ids.push(extra.to_string());
        }
    }
    ids
}

// trace:BUG-3010 | ai:codex
pub(crate) fn label_form(req: &aida_core::Requirement) -> Option<String> {
    let rendered = aida_core::id_identity::render_id(req.spec_id.as_deref()?);
    let label = aida_core::node_alias::installed().display(&rendered, false);
    (label != rendered.to_ascii_uppercase()).then_some(label)
}

/// Render the one-line TOON `linkage` value. Bare tokens only (no colon or
/// comma) so `toon::scalar` emits it unquoted and an agent can split on
/// whitespace.
// trace:STORY-1649 | ai:claude
fn render_toon_linkage_for_status(linkage: &DefaultBranchLinkage, completed: bool) -> String {
    if linkage.scanned_refs.is_empty() && !linkage.scan_incomplete {
        return "unknown (no default branch found)".to_string();
    }
    // BUG-1993: an incomplete scan that found nothing is unknown, not false.
    // trace:BUG-1993 | ai:claude
    let shipped_evidence = !linkage.commits.is_empty() || linkage.trace_files > 0;
    if !shipped_evidence && !linkage.scan_incomplete {
        if let (Some(short), Some(found)) = (linkage.mentions.first(), &linkage.found_on) {
            return format!(
                "shipped=unknown commits=0 files=0 mentions={} mentioned_in={short} reason=only-mentioned on={found} detail=--format=json",
                linkage.mentions.len()
            );
        }
    }
    // trace:BUG-3011 | ai:codex
    let shipped = if !linkage.commits.is_empty()
        && !linkage.has_completion
        && !linkage.scan_incomplete
        && !completed
    {
        "partial"
    } else if shipped_evidence {
        "true"
    } else if linkage.scan_incomplete {
        "unknown"
    } else {
        "false"
    };
    let mut parts: Vec<String> = vec![format!("shipped={shipped}")];
    if let Some(pr) = linkage.shipped_pr {
        parts.push(format!("shipped_pr={pr}"));
    }
    if let Some((short, _)) = linkage.commits.first() {
        parts.push(format!("commit={short}"));
    }
    // trace:BUG-2402 | ai:codex
    // Incomplete with a file count means history is the missing side.
    if linkage.scan_incomplete && linkage.trace_files > 0 {
        parts.push("commits=unknown".to_string());
    } else {
        parts.push(format!("commits={}", linkage.commits.len()));
    }
    if linkage.scan_incomplete && linkage.trace_files == 0 {
        parts.push("files=unknown".to_string());
    } else {
        parts.push(format!("files={}", linkage.trace_files));
    }
    if linkage.scan_incomplete {
        parts.push("reason=scan-timeout".to_string());
    }
    match linkage.found_on.as_deref().filter(|_| shipped_evidence) {
        Some(found) => parts.push(format!("on={found}")),
        None if linkage.scanned_refs.is_empty() => parts.push("checked=unknown".to_string()),
        None => parts.push(format!("checked={}", linkage.scanned_refs.join("+"))),
    }
    if !shipped_evidence {
        // BUG-1958: one whitespace-free token, so the line still splits on
        // whitespace. trace:BUG-1958 | ai:claude
        parts.push("detail=--format=json".to_string());
    }
    parts.join(" ")
}

/// The `linkage:` scalar for the TOON `aida show` surface (AC1). The caller
/// skips this entirely under `--no-git` (AC2). BUG-1993: this scan is the
/// whole TOON linkage phase, so its [`SHIPPED_SCAN_BUDGET`] deadline (inside
/// [`crate::SHOW_LINKAGE_DEADLINE`]) covers default-branch resolution too.
// trace:STORY-1649 trace:BUG-1993 | ai:claude
pub(crate) fn toon_show_linkage_for_status(
    project_root: &Path,
    ids: &[String],
    label: Option<&str>,
    completed: bool,
) -> String {
    let deadline = Instant::now() + SHIPPED_SCAN_BUDGET;
    let linkage = scan_refs_until(project_root, ids, label, deadline, true);
    crate::toon::scalar(
        "linkage",
        &render_toon_linkage_for_status(&linkage, completed),
    )
}

#[cfg(test)]
pub(crate) fn render_toon_linkage(linkage: &DefaultBranchLinkage) -> String {
    render_toon_linkage_for_status(linkage, false)
}

#[cfg(test)]
pub(crate) fn toon_show_linkage_line(project_root: &Path, ids: &[String]) -> String {
    toon_show_linkage_for_status(project_root, ids, None, false)
}

/// The tag that opts a Completed spec out of the completed-without-commit
/// rule — named in the warning so the agent knows how to silence it.
// trace:STORY-1649 | ai:claude
pub(crate) const COMPLETED_NO_CODE_OPT_OUT_TAG: &str = "doctor:no-code";

/// The warning text for a spec that just reached Completed while the default
/// branch carries no commit or trace comment for it — or `None` when the
/// rule does not apply (non-code type, `doctor:no-code` opt-out, no default
/// branch to check) or the spec is corroborated on either ref (AC3/AC4/A1).
///
/// Warn only, never refuse: work can legitimately complete outside this
/// repo. The text names the spec, the refs checked, the `git fetch` hint for
/// a merge that landed remotely, and the opt-out tag.
// trace:STORY-1649 | ai:claude
pub(crate) fn completion_linkage_warning(
    project_root: &std::path::Path,
    req: &aida_core::Requirement,
) -> Option<String> {
    if !completed_without_commit_expects_code(&req.req_type) {
        return None;
    }
    if completed_without_commit_opted_out(&req.tags) {
        return None;
    }
    let ids = spec_lookup_ids(req);
    let label = label_form(req);
    let deadline = Instant::now() + SHIPPED_SCAN_BUDGET;
    let linkage = scan_refs_until(project_root, &ids, label.as_deref(), deadline, false);
    if !linkage_warrants_warning(&linkage) {
        return None;
    }
    // trace:BUG-1958 | ai:claude
    Some(format_completion_linkage_warning(
        &req.display_id(),
        &linkage.scanned_refs,
        is_shallow_repository(project_root),
    ))
}

/// Whether a scan result supports "no shipped commit": there was a default
/// branch to check, nothing corroborated, and the scan finished. BUG-1993: a
/// timed-out scan cannot say nothing shipped, so it does not warn; `aida
/// doctor --category completed-without-commit` applies the rule unbounded.
// trace:BUG-1993 | ai:claude
fn linkage_warrants_warning(linkage: &DefaultBranchLinkage) -> bool {
    !linkage.scanned_refs.is_empty() && !linkage.corroborated() && !linkage.scan_incomplete
}

/// `git rev-parse --is-shallow-repository` — false when git says no or the
/// probe fails.
// trace:BUG-1958 | ai:claude
fn is_shallow_repository(project_root: &std::path::Path) -> bool {
    git_out(project_root, &["rev-parse", "--is-shallow-repository"]).as_deref() == Some("true")
}

/// The completion-warning text, pure so it is testable without a repo.
/// BUG-1958: in a shallow clone an old spec's shipping commit can sit below
/// the history cut, so the warning says "(shallow clone)" rather than
/// asserting nothing shipped.
// trace:BUG-1958 | ai:claude
pub(crate) fn format_completion_linkage_warning(
    spec_id: &str,
    scanned_refs: &[String],
    shallow: bool,
) -> String {
    let refs = scanned_refs.join(" or ");
    let mut text = format!(
        "{spec_id} is Completed, but no commit referencing it was found on {refs} \
         (and no tracked `trace:{spec_id}` comment). If its PR merged on the remote, \
         run `git fetch` and check `aida show {spec_id}`. If the work legitimately \
         landed outside this repo, opt out with `aida edit {spec_id} --add-tag \
         {COMPLETED_NO_CODE_OPT_OUT_TAG}`. `aida doctor --category \
         completed-without-commit` checks all specs, but not node labels in IDs."
    );
    if shallow {
        text.push_str(
            " (shallow clone: older history is missing, so an earlier shipping commit \
             may not be visible; `git fetch --unshallow` to check)",
        );
    }
    text
}

#[cfg(test)]
thread_local! {
    static LAST_WARNING: std::cell::RefCell<Option<Option<String>>> = const { std::cell::RefCell::new(None) };
}

#[cfg(test)]
pub(crate) fn take_last_warning() -> Option<Option<String>> {
    LAST_WARNING.with(|w| w.borrow_mut().take())
}

/// Print [`completion_linkage_warning`] to stderr, if any. Shared by the
/// canonical and legacy `aida edit` paths, `aida done` (BUG-1958), and
/// `aida queue advance` closing a parent (BUG-1996) so all say the same thing.
// trace:STORY-1649 | ai:claude
// trace:BUG-1996 | ai:antigravity
pub(crate) fn warn_if_completed_without_shipped_commit(
    project_root: &std::path::Path,
    req: &aida_core::Requirement,
) -> Option<String> {
    let warning = completion_linkage_warning(project_root, req);
    #[cfg(test)]
    LAST_WARNING.with(|w| *w.borrow_mut() = Some(warning.clone()));
    if let Some(ref text) = warning {
        eprintln!("{} {text}", "Warning:".yellow().bold());
    }
    warning
}

#[cfg(test)]
fn referencing_commits_on_ref(
    root: &Path,
    git_ref: &str,
    wanted: &HashSet<String>,
    deadline: Instant,
    strict: bool,
) -> Result<Commits, ScanTimedOut> {
    referencing_commits(root, git_ref, wanted, None, deadline, strict)
}

#[cfg(test)]
#[path = "tests/story_1649_shipped_linkage_tests.rs"]
mod story_1649_shipped_linkage_tests;

#[cfg(test)]
#[path = "tests/bug_1958_shipped_linkage_tests.rs"]
mod bug_1958_shipped_linkage_tests;

#[cfg(test)]
#[path = "tests/bug_1993_shipped_scan_tests.rs"]
mod bug_1993_shipped_scan_tests;
