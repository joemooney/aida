// trace:BUG-2970 | ai:codex
use super::*;
use crate::mandate::{next_batch_object, store_git_within};
use aida_core::{git_ops as git, seat_clone_detect};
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
    let candidates: Vec<_> = {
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
    if candidates.is_empty() || dry_run {
        return Ok(candidates.len());
    }
    let branch = store_checkout(store)?.branch;
    let hub = git::store_pull_remote(store, "origin", &branch);
    let time_left = || {
        push_by
            .checked_duration_since(Instant::now())
            .filter(|left| !left.is_zero())
            .ok_or_else(|| anyhow::anyhow!("no time left for the push in this run"))
    };
    let read = |args: &[&str], input: Option<&[u8]>| {
        store_git_within(store, args, input, time_left()?).map_err(anyhow::Error::msg)
    };
    // trace:BUG-2970 | ai:claude — read the hub's address once, in the Git
    // config scope (system and global included) of the fetch and the push,
    // then fetch from and push to that URL literally.
    let config = |args: &[&str]| -> Result<Vec<u8>> {
        use std::process::Stdio;
        let mut cmd = git::host_git_command(store);
        cmd.args(args).stdin(Stdio::null()).stdout(Stdio::piped());
        cmd.stderr(Stdio::null());
        match crate::command_output_with_timeout_detail(cmd, time_left()?) {
            crate::BoundedCommandOutput::Completed(o) if o.status.code() == Some(1) => Ok(vec![]),
            crate::BoundedCommandOutput::Completed(o) if o.status.success() => Ok(o.stdout),
            _ => anyhow::bail!("git {} did not finish", args.join(" ")),
        }
    };
    let urls = |flag| config(&["remote", "get-url", flag, "--all", &hub]).ok();
    let fetch = (time_left()?, urls("--all")).1;
    let lines = |f: &Vec<u8>| f.split(|b| *b == b'\n').filter(|l| !l.is_empty()).count();
    if fetch.as_ref().is_none_or(|f| lines(f) != 1) || fetch != urls("--push") {
        let why = "pushes to another address than it fetches from";
        anyhow::bail!("review claims kept: the hub `{hub}` {why}");
    }
    let url = String::from_utf8(fetch.unwrap_or_default())?;
    let url = url.trim_end_matches('\n');
    let rewrites = r"^url\..*\.(insteadof|pushinsteadof)$";
    let rules = config(&["config", "-z", "--get-regexp", rewrites])?;
    let mut bases = rules.split(|b| *b == 0).filter_map(|r| {
        let nl = r.iter().position(|b| *b == b'\n')?;
        Some(&r[nl + 1..])
    });
    if bases.any(|base| url.as_bytes().starts_with(base)) {
        anyhow::bail!("review claims kept: a URL rewrite rule applies to the hub's address");
    }
    if git::split_http_url_userinfo(url).1.is_some() {
        anyhow::bail!("review claims kept: the hub's address carries a credential");
    }
    let tip = git::fetch_store_tip_from(store, url, &branch)?;
    let paths = {
        let mut paths = candidates;
        let prefix = "coordination/leases/";
        let tree = read(&["ls-tree", "-l", "-z", &tip, "--", prefix], None)?;
        let regular: HashMap<_, _> = tree
            .split(|b| *b == 0)
            .filter_map(|row| {
                let entry = row
                    .strip_prefix(b"100644 blob ")
                    .or_else(|| row.strip_prefix(b"100755 blob "))?;
                let tab = entry.iter().position(|b| *b == b'\t')?;
                let meta = &entry[..tab];
                let (id, size) = meta.split_at(meta.iter().position(|b| *b == b' ')?);
                let size: usize = std::str::from_utf8(size).ok()?.trim().parse().ok()?;
                (size <= 64 * 1024).then_some((&entry[tab + 1..], (id, size)))
            })
            .collect();
        paths.retain(|p| regular.contains_key(p.as_bytes()));
        paths.sort_unstable();
        let mut total = 0;
        let paths: Vec<_> = paths
            .into_iter()
            .take_while(|p| {
                total += regular[p.as_bytes()].1;
                total <= 16 * 1024 * 1024
            })
            .collect();
        if paths.is_empty() {
            return Ok(0);
        }
        let ids: Vec<_> = paths.iter().map(|p| regular[p.as_bytes()].0).collect();
        let batch = read(&["cat-file", "--batch"], Some(&ids.join(&b'\n')))?;
        let mut reply = batch.as_slice();
        let mut selected = Vec::new();
        for (path, id) in paths.into_iter().zip(ids) {
            let (blob, rest) = next_batch_object(reply).map_err(anyhow::Error::msg)?;
            let blob = blob.ok_or_else(|| anyhow::anyhow!("missing Git blob for {path}"))?;
            let header = format!("{} blob {}\n", std::str::from_utf8(id)?, blob.len());
            let record = &reply[..reply.len() - rest.len()];
            anyhow::ensure!(
                record.starts_with(header.as_bytes()) && record.ends_with(b"\n"),
                "bad batch reply for {path}"
            );
            reply = rest;
            if parse_claim(blob).is_some_and(|claim| expired(&claim, now, &host)) {
                selected.push(path);
            }
        }
        anyhow::ensure!(reply.is_empty(), "extra Git cat-file replies");
        selected.into_iter().take(500).collect::<Vec<_>>()
    };
    let n = paths.len();
    if n == 0 {
        return Ok(0);
    }
    let paths: Vec<_> = paths.iter().map(String::as_str).collect();
    let message = format!("chore(coordination): remove {n} expired review claims");
    let commit = git::commit_without_paths(store, &tip, &paths, &message)?;
    time_left()?;
    match git::push_exact_to_url(store, &hub, url, &commit, &branch) {
        Ok(git::PushOutcome::Pushed) => Ok(n),
        other => Err(unreleased_claim_error(other)),
    }
}

#[cfg(test)]
#[path = "../tests/bug_2970_review_expiry_tests.rs"]
mod tests;
