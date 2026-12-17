// trace:BUG-2970 | ai:codex
use super::*;
use aida_core::{db::with_store_write_lock_bounded, git_ops as git, seat_clone_detect};
use std::{collections::HashSet, fs};

fn expired(claim: &Claim, now: DateTime<Utc>, host: &str) -> bool {
    let old = |stamp: &str| {
        DateTime::parse_from_rfc3339(stamp)
            .is_ok_and(|t| now.signed_duration_since(t) > chrono::TimeDelta::hours(24))
    };
    let pr = claim.scope.strip_prefix("PR-");
    claim.review_verb
        && !claim.process_backed
        && claim.lease_id.is_none()
        && pr.is_some_and(|digits| !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit()))
        && !host.is_empty()
        && claim.host == host
        && old(&claim.started_at)
        && old(&claim.heartbeat_at)
}

pub fn expire_review_claims(store: &Path, now: DateTime<Utc>, dry_run: bool) -> Result<usize> {
    if !store.is_dir()
        || !store.join(".git").try_exists()?
        || !git::probe_remote(store, "origin")?
        || git::store_commit_deferred_to_host(store)
    {
        return Ok(0);
    }
    let host = hostname();
    let scan = || -> Vec<String> {
        let entries = fs::read_dir(leases_dir(store)).into_iter().flatten();
        entries
            .flatten()
            .filter_map(|entry| {
                let name = entry.file_name().into_string().ok()?;
                name.strip_suffix(".toml")?;
                let raw = seat_clone_detect::read_regular_file_result(&entry.path()).ok()?;
                expired(&parse_claim(raw.as_bytes())?, now, &host)
                    .then(|| format!("{LEASES_SUBDIR}/{name}"))
            })
            .collect()
    };
    let candidates = scan();
    if candidates.is_empty() || dry_run {
        return Ok(candidates.len());
    }
    let before = store_checkout(store)?;
    let tip = git::fetch_store_tip(store, "origin", &before.branch)?;
    let paths = with_store_write_lock_bounded(store, || {
        ensure_same_checkout(store, &before)?;
        git::pull_rebase_fetched(store, &tip)?;
        let mut paths = scan();
        let prefix = "coordination/leases/";
        let read = |args: &[&str]| read_at_tip(store, &tip, args);
        let tree = read(&["ls-tree", "-z", &tip, "--", prefix])?;
        let diff = ["diff", "-z", "--no-renames", "--name-only"];
        let diff = read(&[diff.as_slice(), &[&tip, "--", prefix]].concat())?;
        let changed: HashSet<_> = diff.split(|b| *b == 0).collect();
        let regular: HashSet<_> = tree
            .split(|b| *b == 0)
            .filter(|row| row.starts_with(b"100644 blob ") || row.starts_with(b"100755 blob "))
            .filter_map(|row| row.splitn(2, |b| *b == b'\t').nth(1))
            .collect();
        paths.retain(|p| regular.contains(p.as_bytes()) && !changed.contains(p.as_bytes()));
        paths.sort_unstable();
        Ok(paths.into_iter().take(500).collect::<Vec<_>>())
    })?;
    let n = paths.len();
    if n == 0 {
        return Ok(0);
    }
    let paths: Vec<_> = paths.iter().map(String::as_str).collect();
    let message = format!("chore(coordination): remove {n} expired review claims");
    let commit = git::commit_without_paths(store, &tip, &paths, &message)?;
    match git::push_exact_outcome(store, "origin", &commit, &before.branch) {
        Ok(git::PushOutcome::Pushed) => Ok(n),
        other => Err(unreleased_claim_error(other)),
    }
}

#[cfg(test)]
#[path = "../tests/bug_2970_review_expiry_tests.rs"]
mod tests;
