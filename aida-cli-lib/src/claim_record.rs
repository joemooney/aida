use crate::coordination::{canonical_clone_path, hostname, sanitize_scope, Claim};
use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::fs::{self, DirBuilder};
use std::io::{self, ErrorKind};
use std::os::unix::fs::{DirBuilderExt, MetadataExt};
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

fn private_directory(path: &Path) -> io::Result<()> {
    let md = fs::symlink_metadata(path)?;
    if md.is_dir() && crate::show_negative::owned(&md) && md.mode() & 0o022 == 0 {
        return Ok(());
    }
    Err(io::Error::other("unsafe claim record directory"))
}

fn read(path: &Path) -> Result<Option<Record>> {
    let bytes = private_directory(path.parent().unwrap()).and_then(|()| {
        crate::show_negative::read_owned_regular_file(path, 64 * 1024, |md| {
            md.nlink() == 1 && md.mode() & 0o077 == 0
        })
    });
    match bytes {
        Ok(raw) => Ok(Some(
            toml::from_str(std::str::from_utf8(&raw).context("invalid claim record")?)
                .context("invalid claim record")?,
        )),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error).context("could not read claim record"),
    }
}

fn write(root: &Path, scope: &str, update: impl FnOnce(&Path) -> Result<Option<Record>>) {
    let path = path(root, scope);
    if let Err(error) = aida_core::db::with_store_write_lock(&root.join(".aida-store"), || {
        if let Some(record) = update(&path)? {
            let dir = path.parent().unwrap();
            DirBuilder::new().recursive(true).mode(0o700).create(dir)?;
            private_directory(dir)?;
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
    let receipt = path(root, scope);
    if private_directory(receipt.parent().unwrap())
        .and_then(|()| fs::symlink_metadata(&receipt).map(|_| ()))
        .is_err_and(|error| error.kind() == ErrorKind::NotFound)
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
    // Only a missing entry means "no leases"; a link to a missing folder is
    // an unreadable lease table. trace:BUG-2970 | ai:claude
    let dir = crate::leases::leases_dir(root);
    if fs::symlink_metadata(&dir).is_ok_and(|entry| entry.is_symlink()) {
        fs::metadata(&dir)
            .with_context(|| format!("the lease directory link {}", dir.display()))?;
    }
    for lease in crate::leases::list_leases_strict_all(root).map_err(anyhow::Error::msg)? {
        if same_spec(&lease.scope)? {
            *mismatch = Some("local lease still present");
            return Ok(false);
        }
    }
    Ok(true)
}
