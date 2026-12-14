//! Seals `review prepare` issues live under the AIDA home, never in the checkout.
// trace:STORY-4170 | ai:claude

use crate::land_bindings::{open_nofollow, private, private_dirs};
use crate::review_prepare::ReviewPreparationBundle;
use anyhow::{bail, Context, Result};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct SealRecord {
    pub bundle_digest: String,
    pub verdict: String,
    pub head_sha: String,
}

/// The digest a seal names: SHA-256 of the pretty JSON report bytes.
pub(crate) fn bundle_digest(bytes: &[u8]) -> String {
    use sha2::{Digest, Sha256};
    format!("{:x}", Sha256::digest(bytes))
}

fn seal_path(home: &Path, root: &Path, digest: &str, head: &str) -> Result<PathBuf> {
    let hex = |s: &str| s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'));
    if digest.len() != 64 || !(40..=64).contains(&head.len()) || !hex(digest) || !hex(head) {
        bail!("not a review seal key: {digest} at {head}");
    }
    let project = crate::codex_bg_receipt::project_key(root);
    let dir = home.join(".aida").join("review-seals").join(project);
    Ok(dir.join(format!("{digest}-{head}.json")))
}

/// Issue the seal for `bundle`'s JSON report (the bytes `--write x.json` holds).
pub(crate) fn issue_for_prepare(
    root: &Path,
    bundle: &ReviewPreparationBundle,
    unconfined: &[&str],
    resumed: bool,
) -> Result<()> {
    let (Some(head), Some(_)) = (&bundle.head_ref, &bundle.anchored_findings) else {
        return Ok(());
    };
    let linked = &bundle.linked_specs;
    let external = crate::review_work_items::ensure_no_external_work_items_for_post(linked);
    let external = external.err().map(|e| format!("{e:#}"));
    let read = format!("{} could read local files", unconfined.join(" and "));
    let read = (!unconfined.is_empty()).then_some(read);
    let resume = resumed.then(|| "resumed results are not posted".to_string());
    let why: Vec<String> = [read, resume, external].into_iter().flatten().collect();
    let verdict = match why.is_empty() {
        true => "publishable".to_string(),
        false => format!("refused: {}", why.join("; ")),
    };
    let report = serde_json::to_string_pretty(bundle)?;
    let (bundle_digest, head_sha) = (bundle_digest(report.as_bytes()), head.clone());
    let record = SealRecord {
        bundle_digest,
        verdict,
        head_sha,
    };
    let home = crate::kernel::aida_home_dir().context("no home directory")?;
    issue_in(&home, root, &record).map(drop)
}

/// An `O_NOFOLLOW|O_EXCL` temp file, linked into place: unlike rename, never replaces.
pub(crate) fn issue_in(home: &Path, root: &Path, record: &SealRecord) -> Result<PathBuf> {
    let path = seal_path(home, root, &record.bundle_digest, &record.head_sha)?;
    let dir = path.parent().context("a review seal has no directory")?;
    private_dirs(dir)?;
    let tmp = dir.join(format!(".{}.tmp", uuid::Uuid::new_v4()));
    let body = serde_json::to_vec(record)?;
    let written = (|| -> Result<()> {
        let mut file = open_nofollow(&tmp, true)?;
        file.write_all(&body).and_then(|()| file.sync_all())?;
        Ok(std::fs::hard_link(&tmp, &path)?)
    })();
    let _ = std::fs::remove_file(&tmp);
    match written {
        Ok(()) => Ok(path),
        // The same record issued before is not an error; anything else there is.
        Err(_) if lookup_record(home, root, record)?.as_ref() == Some(record) => Ok(path),
        Err(e) => Err(e.context(format!("issuing review seal {}", path.display()))),
    }
}

/// The seal `prepare` issued for this bundle digest at this head, if any. Anything
/// but a private regular file naming this bundle and head is an error.
#[allow(dead_code)] // The publish gate (the next slice) is its caller.
pub(crate) fn lookup(root: &Path, digest: &str, head: &str) -> Result<Option<SealRecord>> {
    let home = crate::kernel::aida_home_dir().context("no home directory")?;
    lookup_in(&home, root, digest, head)
}

fn lookup_in(home: &Path, root: &Path, digest: &str, head: &str) -> Result<Option<SealRecord>> {
    let path = seal_path(home, root, digest, head)?;
    let dir = path.parent().context("a review seal has no directory")?;
    let up = dir.parent().unwrap_or(dir);
    for (entry, is_dir) in [(up, true), (dir, true), (&*path, false)] {
        match std::fs::symlink_metadata(entry) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e).with_context(|| format!("reading {}", entry.display())),
            Ok(meta) => private(&meta, entry, is_dir)?,
        }
    }
    let mut body = Vec::new();
    Read::read_to_end(&mut open_nofollow(&path, false)?.take(1 << 14), &mut body)?;
    let record: SealRecord = serde_json::from_slice(&body)
        .with_context(|| format!("{} is not a review seal", path.display()))?;
    if record.bundle_digest != digest || record.head_sha != head {
        bail!("{} names another bundle or head", path.display());
    }
    Ok(Some(record))
}

fn lookup_record(home: &Path, root: &Path, r: &SealRecord) -> Result<Option<SealRecord>> {
    lookup_in(home, root, &r.bundle_digest, &r.head_sha)
}

#[cfg(test)] // trace:STORY-4170 | ai:claude
mod story_4170_seal_tests {
    use super::*;

    fn fixture() -> (tempfile::TempDir, PathBuf, PathBuf, SealRecord, PathBuf) {
        let tmp = tempfile::tempdir().unwrap();
        let (home, root) = (tmp.path().join("home"), tmp.path().join("repo"));
        std::fs::create_dir_all(&root).unwrap();
        let (digest, head) = (bundle_digest(b"{}"), "a".repeat(40));
        let path = seal_path(&home, &root, &digest, &head).unwrap();
        private_dirs(path.parent().unwrap()).unwrap();
        let record = SealRecord {
            bundle_digest: digest,
            verdict: "publishable".into(),
            head_sha: head,
        };
        (tmp, home, root, record, path)
    }

    #[test]
    fn story_4170_forged_checkout_record_is_not_issued() {
        let (_tmp, home, root, record, _) = fixture();
        let body = serde_json::to_string(&record).unwrap();
        // A record the caller wrote at the seal path, rooted in the checkout.
        let forged = seal_path(&root, &root, &record.bundle_digest, &record.head_sha).unwrap();
        std::fs::create_dir_all(forged.parent().unwrap()).unwrap();
        std::fs::write(&forged, &body).unwrap();
        assert_eq!(lookup_record(&home, &root, &record).unwrap(), None);
        let real = issue_in(&home, &root, &record).unwrap();
        assert!(real.starts_with(&home) && issue_in(&home, &root, &record).is_ok());
        let found = lookup_record(&home, &root, &record).unwrap();
        assert_eq!(found.as_ref(), Some(&record));
        // A record whose body names another bundle is never this bundle's seal.
        std::fs::remove_file(&real).unwrap();
        std::fs::write(&real, body.replace(&record.bundle_digest, &"0".repeat(64))).unwrap();
        assert!(lookup_record(&home, &root, &record).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn story_4170_symlink_or_file_at_seal_path_is_not_followed_or_truncated() {
        let (tmp, home, root, record, path) = fixture();
        let target = tmp.path().join("target");
        std::fs::write(&target, b"keep").unwrap();
        std::os::unix::fs::symlink(&target, &path).unwrap();
        assert!(issue_in(&home, &root, &record).is_err());
        assert_eq!(std::fs::read(&target).unwrap(), b"keep");
        assert!(path.is_symlink() && lookup_record(&home, &root, &record).is_err());
        // An existing seal file is neither replaced nor truncated.
        std::fs::remove_file(&path).unwrap();
        std::fs::write(&path, b"earlier").unwrap();
        assert!(issue_in(&home, &root, &record).is_err());
        assert_eq!(std::fs::read(&path).unwrap(), b"earlier");
    }

    #[test]
    fn story_4170_prepare_seals_the_json_report_with_its_verdict() {
        let (_tmp, _, root, _, _) = fixture();
        let mut bundle = crate::review_report::tests::sample_bundle();
        bundle.head_ref = Some("c".repeat(40));
        issue_for_prepare(&root, &bundle, &["codex"], false).unwrap();
        let digest = bundle_digest(serde_json::to_string_pretty(&bundle).unwrap().as_bytes());
        let seal = lookup(&root, &digest, &"c".repeat(40)).unwrap().unwrap();
        assert_eq!(seal.verdict, "refused: codex could read local files");
    }
}
