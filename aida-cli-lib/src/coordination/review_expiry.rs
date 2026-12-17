// trace:BUG-2970 | ai:codex
use super::*;
use aida_core::{db::with_store_write_lock_bounded, git_ops as git, seat_clone_detect};
use std::{collections::HashMap, fs, time::Instant};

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

pub fn expire_review_claims(
    store: &Path,
    now: DateTime<Utc>,
    dry_run: bool,
    push_by: Instant,
) -> Result<usize> {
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
        let regular: HashMap<_, _> = tree
            .split(|b| *b == 0)
            .filter_map(|row| {
                let entry = row
                    .strip_prefix(b"100644 blob ")
                    .or_else(|| row.strip_prefix(b"100755 blob "))?;
                let tab = entry.iter().position(|b| *b == b'\t')?;
                Some((&entry[tab + 1..], &entry[..tab]))
            })
            .collect();
        paths.retain(|p| regular.contains_key(p.as_bytes()));
        paths.sort_unstable();
        let mut paths: Vec<_> = paths.into_iter().take(500).collect();
        let count = paths.len();
        let mut args = vec!["hash-object", "--no-filters", "--"];
        args.extend(paths.iter().map(String::as_str));
        let hashes = read(&args)?;
        let mut ids = std::str::from_utf8(&hashes)?.lines();
        anyhow::ensure!(ids.clone().count() == count, "wrong hash-object line count");
        paths.retain(|p| regular[p.as_bytes()] == ids.next().unwrap().as_bytes());
        Ok(paths)
    })?;
    let n = paths.len();
    if n == 0 {
        return Ok(0);
    }
    let paths: Vec<_> = paths.iter().map(String::as_str).collect();
    let message = format!("chore(coordination): remove {n} expired review claims");
    let commit = git::commit_without_paths(store, &tip, &paths, &message)?;
    let hub = git::store_pull_remote(store, "origin", &before.branch);
    if Instant::now() >= push_by {
        anyhow::bail!("no time left for the push in this run");
    }
    match git::push_exact_to_remote(store, &hub, &commit, &before.branch) {
        Ok(git::PushOutcome::Pushed) => Ok(n),
        other => Err(unreleased_claim_error(other)),
    }
}

#[cfg(test)]
#[path = "../tests/bug_2970_review_expiry_tests.rs"]
mod tests;
