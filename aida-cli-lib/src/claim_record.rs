use crate::coordination::{canonical_clone_path, hostname, sanitize_scope, Claim};
use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

// trace:BUG-2970 | ai:codex
#[derive(Deserialize, Serialize, PartialEq)]
#[serde(rename_all = "lowercase")]
enum State {
    Held,
    Ended,
}

#[derive(Deserialize, Serialize)]
struct Record {
    scope: String,
    host: String,
    clone_path: String,
    lease_id: String,
    claim_id: String,
    state: State,
}

pub(crate) fn path(root: &Path, scope: &str) -> PathBuf {
    root.join(".aida/claim-receipts")
        .join(format!("{}.toml", sanitize_scope(scope)))
}

fn read(path: &Path) -> Result<Option<Record>> {
    match std::fs::read_to_string(path) {
        Ok(raw) => Ok(Some(toml::from_str(&raw).context("invalid claim record")?)),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error).context("could not read claim record"),
    }
}

fn write(root: &Path, scope: &str, update: impl FnOnce(&Path) -> Result<Option<Record>>) {
    let path = path(root, scope);
    if let Err(error) = aida_core::db::with_store_write_lock(&root.join(".aida-store"), || {
        if let Some(record) = update(&path)? {
            std::fs::create_dir_all(path.parent().unwrap())?;
            aida_core::fs_atomic::write_atomic_mode(&path, toml::to_string(&record)?, 0o600)?;
        }
        Ok(())
    }) {
        eprintln!(
            "warning: could not update claim record {}: {error:#}",
            path.display()
        );
    }
}

pub(crate) fn write_held(root: &Path, claim: &Claim) {
    let (Some(lease_id), Some(claim_id), false) =
        (&claim.lease_id, &claim.claim_id, claim.review_verb)
    else {
        return;
    };
    write(root, &claim.scope, |_| {
        Ok(Some(Record {
            scope: claim.scope.clone(),
            host: claim.host.clone(),
            clone_path: claim.clone_path.clone(),
            lease_id: lease_id.clone(),
            claim_id: claim_id.clone(),
            state: State::Held,
        }))
    });
}

pub(crate) fn mark_ended(root: &Path, scope: &str, lease_id: &str) {
    if std::fs::symlink_metadata(path(root, scope))
        .is_err_and(|error| error.kind() == std::io::ErrorKind::NotFound)
    {
        return;
    }
    write(root, scope, |path| {
        Ok(read(path)?
            .filter(|record| record.state == State::Held && record.lease_id == lease_id)
            .map(|record| Record {
                state: State::Ended,
                ..record
            }))
    });
}

pub(crate) fn ended_here(
    root: &Path,
    holder: &Claim,
    same_spec: impl Fn(&str) -> Result<bool>,
    mismatch: &mut Option<&'static str>,
) -> Result<bool> {
    let Some(record) = read(&path(root, &holder.scope))? else {
        return Ok(false);
    };
    if holder.review_verb {
        *mismatch = Some("review_verb");
        return Ok(false);
    }
    for (field, recorded, current) in [
        ("scope", record.scope.as_str(), holder.scope.as_str()),
        ("host", &record.host, &holder.host),
        ("clone_path", &record.clone_path, &holder.clone_path),
        (
            "lease_id",
            &record.lease_id,
            holder.lease_id.as_deref().unwrap_or_default(),
        ),
        (
            "claim_id",
            &record.claim_id,
            holder.claim_id.as_deref().unwrap_or_default(),
        ),
        ("local host", &record.host, &hostname()),
        (
            "local clone_path",
            &record.clone_path,
            &canonical_clone_path(root),
        ),
    ] {
        if recorded.is_empty() || recorded != current {
            *mismatch = Some(field);
            return Ok(false);
        }
    }
    if record.state != State::Ended {
        *mismatch = Some("state");
        return Ok(false);
    }
    for lease in crate::leases::list_leases_strict_all(root).map_err(anyhow::Error::msg)? {
        if same_spec(&lease.scope)? {
            *mismatch = Some("local lease still present");
            return Ok(false);
        }
    }
    Ok(true)
}
