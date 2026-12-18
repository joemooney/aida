// trace:BUG-2970 | ai:codex
use super::*;
use crate::{ownership::reader::doctor_lease_liveness, process_probe::LiveSession};
use aida_core::{git_ops as git, liveness::LeaseState, seat_clone_detect};
use std::{cell::OnceCell, collections::HashSet, fs};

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

// trace:BUG-2970 | ai:claude — a review claim never records a lease id, so a
// claim is removable only when its holder is shown gone; any doubt keeps it.
fn holder_gone(claim: &Claim, live: &OnceCell<Vec<LiveSession>>, now: DateTime<Utc>) -> bool {
    let clone = Path::new(&claim.clone_path);
    match clone.try_exists() {
        _ if !clone.is_absolute() => false,
        Err(_) => false,
        // An absent mount also hides the clone: gone only under a readable parent.
        Ok(false) => clone.parent().is_some_and(|p| fs::read_dir(p).is_ok()),
        Ok(true) => match crate::leases::list_leases_strict_all(clone) {
            Err(_) => false,
            Ok(leases) => crate::find_scope_lease_conflict(&leases, &claim.scope)
                .is_none_or(|l| doctor_lease_liveness(&l, live, now).0 == LeaseState::Stale),
        },
    }
}

// trace:BUG-2970 | ai:claude — one local store commit; the store sync publishes it.
pub fn expire_review_claims(store: &Path, now: DateTime<Utc>, dry_run: bool) -> Result<usize> {
    if !store.is_dir()
        || !store.join(".git").try_exists()?
        || !git::probe_remote(store, "origin")?
        || git::store_commit_deferred_to_host(store)
    {
        return Ok(0);
    }
    let (host, live) = (hostname(), OnceCell::new());
    let entries = fs::read_dir(leases_dir(store))
        .into_iter()
        .flatten()
        .flatten();
    let mut candidates: Vec<_> = entries
        .filter_map(|entry| {
            let name = entry.file_name().into_string().ok()?;
            name.strip_suffix(".toml")?;
            let raw = seat_clone_detect::read_regular_file_result(&entry.path()).ok()?;
            let claim = parse_claim(raw.as_bytes())?;
            (expired(&claim, now, &host) && holder_gone(&claim, &live, now))
                .then(|| (format!("{LEASES_SUBDIR}/{name}"), raw))
        })
        .collect();
    if candidates.is_empty() || dry_run {
        return Ok(candidates.len());
    }
    candidates.sort_unstable();
    aida_core::db::with_store_write_lock_bounded(store, || {
        store_checkout(store)?;
        let names = |args: &str| -> Result<HashSet<String>> {
            let args = format!("{args} -- {LEASES_SUBDIR}/");
            let mut git = git::host_fetch_git_command(store);
            let out = git.args(args.split(' ')).output()?;
            anyhow::ensure!(out.status.success(), "git {args} failed");
            let names = out.stdout.split(|b| *b == 0).filter(|n| !n.is_empty());
            Ok(names.map(|n| String::from_utf8_lossy(n).into()).collect())
        };
        let tracked = names("ls-tree -z --name-only HEAD")?;
        let mut pending = names("diff-index -z --cached --name-only HEAD")?;
        pending.extend(names("diff-files -z --name-only")?);
        let mut removed = Vec::new();
        let result = (|| {
            let same = |rel: &String, raw| {
                seat_clone_detect::read_regular_file_result(&store.join(rel)).ok() == Some(raw)
            };
            let ok = |c: &&(String, String)| {
                tracked.contains(&c.0) && !pending.contains(&c.0) && same(&c.0, c.1.clone())
            };
            for (rel, raw) in candidates.iter().filter(ok).take(500) {
                let path = store.join(rel);
                let mode = fs::metadata(&path)?.permissions();
                fs::remove_file(&path)?;
                removed.push((rel.as_str(), path, raw, mode));
            }
            let paths: Vec<_> = removed.iter().map(|r| r.0).collect();
            let n = paths.len();
            let msg = format!("chore(coordination): remove {n} expired review claims (BUG-2970)");
            if n > 0 {
                git::commit_paths(store, &msg, &paths)?;
            }
            Ok(n)
        })();
        result.map_err(|error: anyhow::Error| {
            // Never over a successor: put_claim_back refuses an occupied path.
            let kept = removed.iter().filter_map(|(_, path, raw, mode)| {
                put_claim_back(path, raw.as_bytes(), mode.clone()).err()
            });
            let why = kept.map(|e| format!("; {e:#}")).collect::<String>();
            error.context(format!("the expired review claims were not removed{why}"))
        })
    })
}

#[cfg(test)]
#[path = "../tests/bug_2970_review_expiry_tests.rs"]
mod tests;
