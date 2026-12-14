//! Seals `review prepare` issues live under the passwd home, never in the checkout.
// trace:STORY-4170 | ai:claude

use crate::{codex_bg_receipt::project_key, review_prepare::ReviewPreparationBundle};
use anyhow::{bail, Context, Result};
use rustix::{fs as rfs, fs::FileType, fs::Mode, fs::OFlags, io::Errno};
use std::io::{Read, Write};
use std::os::fd::OwnedFd;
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

fn seal_name(digest: &str, head: &str) -> Result<String> {
    let hex = |s: &str| s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'));
    if digest.len() != 64 || !(40..=64).contains(&head.len()) || !hex(digest) || !hex(head) {
        bail!("not a review seal key: {digest} at {head}");
    }
    Ok(format!("{digest}-{head}.json"))
}

#[cfg(test)] // The test-only passwd home; production reads the passwd database.
thread_local!(static TEST_PASSWD_HOME: std::cell::RefCell<Option<PathBuf>> = Default::default());

/// The effective user's home from the passwd database: never AIDA_HOME or HOME.
fn passwd_home() -> Result<PathBuf> {
    #[cfg(test)]
    let home = TEST_PASSWD_HOME.with(|h| h.borrow().clone());
    #[cfg(not(test))]
    // SAFETY: getpwuid_r fills only `pw` and `buf`, read after null checks.
    let home = unsafe {
        let mut buf = vec![0 as libc::c_char; 16 * 1024];
        let (mut pw, mut out) = (std::mem::zeroed::<libc::passwd>(), std::ptr::null_mut());
        let (uid, at) = (libc::geteuid(), buf.as_mut_ptr());
        let rc = libc::getpwuid_r(uid, &mut pw, at, buf.len(), &mut out);
        let dir = (rc == 0 && !out.is_null() && !pw.pw_dir.is_null()).then_some(pw.pw_dir);
        dir.and_then(|d| std::ffi::CStr::from_ptr(d).to_str().ok().map(PathBuf::from))
    };
    home.context("the effective user has no passwd home")
}

/// `fd` is a `kind` this euid owns; `private` also refuses group/world-writable.
fn checked(fd: &OwnedFd, what: &str, kind: FileType, private: bool) -> Result<()> {
    let (st, shared) = (rfs::fstat(fd)?, |mode| private && mode & 0o022 != 0);
    // SAFETY: geteuid has no preconditions and cannot fail.
    let mine = st.st_uid == unsafe { libc::geteuid() };
    if FileType::from_raw_mode(st.st_mode) != kind || !mine || shared(st.st_mode) {
        bail!("refusing review seal {what}: not a private entry this user owns");
    }
    Ok(())
}

/// Pinned `<home>/.aida/review-seals/<project>`; a checkout-local home or link refuses.
fn seal_dir(home: &Path, root: &Path, create: bool) -> Result<Option<OwnedFd>> {
    let canon = |p: &Path| p.canonicalize().unwrap_or_else(|_| p.to_path_buf());
    if !home.is_absolute() || home.starts_with(root) || canon(home).starts_with(canon(root)) {
        bail!("refusing a relative or checkout-local review seal home");
    }
    let dir_flags = OFlags::DIRECTORY | OFlags::CLOEXEC;
    let mut dir = rfs::openat(rfs::CWD, home, dir_flags, Mode::empty()).context("seal home")?;
    checked(&dir, "home", FileType::Directory, false)?;
    let nofollow = dir_flags | OFlags::NOFOLLOW;
    for name in [".aida", "review-seals", &project_key(root)] {
        dir = match rfs::openat(&dir, name, nofollow, Mode::empty()) {
            Err(Errno::NOENT) if create => {
                let _ = rfs::mkdirat(&dir, name, Mode::from_raw_mode(0o700)); // reopen errs
                rfs::openat(&dir, name, nofollow, Mode::empty())
            }
            Err(Errno::NOENT) => return Ok(None),
            opened => opened,
        }
        .with_context(|| format!("refusing review seal dir {name}: not a plain directory"))?;
        checked(&dir, name, FileType::Directory, true)?;
    }
    Ok(Some(dir))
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
    issue_in(&passwd_home()?, root, &record)
}

/// An O_EXCL|O_NOFOLLOW temp in the pinned dir, renamed with RENAME_NOREPLACE.
fn issue_in(home: &Path, root: &Path, record: &SealRecord) -> Result<()> {
    let (digest, head) = (&record.bundle_digest, &record.head_sha);
    let name = seal_name(digest, head)?;
    let dir = seal_dir(home, root, true)?.context("the review seal dir is missing")?;
    let tmp = format!(".{}.tmp", uuid::Uuid::new_v4());
    let flags = OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC;
    let mut file = std::fs::File::from(rfs::openat(&dir, &tmp, flags, Mode::from_raw_mode(0o600))?);
    // This invocation created `tmp`; only now is removing it ours to do.
    let body = serde_json::to_vec(record)?;
    let rename = || rfs::renameat_with(&dir, &tmp, &dir, &name, rfs::RenameFlags::NOREPLACE);
    let written = file.write_all(&body).and_then(|()| file.sync_all());
    let written = written.and_then(|()| rename().map_err(Into::into));
    let unlink = || rfs::unlinkat(&dir, &tmp, rfs::AtFlags::empty());
    let _ = written.is_err().then(unlink);
    match written {
        Ok(()) => Ok(()),
        // The same record issued before is not an error; anything else there is.
        Err(_) if read_seal(&dir, &name, digest, head)?.as_ref() == Some(record) => Ok(()),
        Err(e) => Err(e).context(format!("issuing review seal {name}")),
    }
}

/// The seal `prepare` issued for this bundle digest at this head, if any. Anything
/// but a private regular file naming this bundle and head is an error.
#[allow(dead_code)] // The publish gate (the next slice) is its caller.
pub(crate) fn lookup(root: &Path, digest: &str, head: &str) -> Result<Option<SealRecord>> {
    lookup_in(&passwd_home()?, root, digest, head)
}

fn lookup_in(home: &Path, root: &Path, digest: &str, head: &str) -> Result<Option<SealRecord>> {
    let name = seal_name(digest, head)?;
    seal_dir(home, root, false)?.map_or(Ok(None), |dir| read_seal(&dir, &name, digest, head))
}

fn read_seal(dir: &OwnedFd, name: &str, digest: &str, head: &str) -> Result<Option<SealRecord>> {
    let flags = OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC;
    let fd = match rfs::openat(dir, name, flags, Mode::empty()) {
        Err(Errno::NOENT) => return Ok(None),
        opened => opened.with_context(|| format!("refusing review seal {name}"))?,
    };
    checked(&fd, name, FileType::RegularFile, true)?;
    let mut body = Vec::new();
    Read::read_to_end(&mut std::fs::File::from(fd).take(1 << 14), &mut body)?;
    let record: SealRecord = serde_json::from_slice(&body).context("not a review seal")?;
    if record.bundle_digest != digest || record.head_sha != head {
        bail!("{name} names another bundle or head");
    }
    Ok(Some(record))
}

#[cfg(test)]
fn lookup_record(home: &Path, root: &Path, r: &SealRecord) -> Result<Option<SealRecord>> {
    lookup_in(home, root, &r.bundle_digest, &r.head_sha)
}

#[cfg(test)] // trace:STORY-4170 | ai:claude
mod story_4170_seal_tests {
    use super::*;

    fn seal_path(home: &Path, root: &Path, digest: &str, head: &str) -> Result<PathBuf> {
        let dir = home.join(".aida/review-seals").join(project_key(root));
        Ok(dir.join(seal_name(digest, head)?))
    }

    fn fixture() -> (tempfile::TempDir, PathBuf, PathBuf, SealRecord, PathBuf) {
        let tmp = tempfile::tempdir().unwrap();
        let (home, root) = (tmp.path().to_path_buf(), tmp.path().join("repo"));
        std::fs::create_dir_all(&root).unwrap();
        let (digest, head) = (bundle_digest(b"{}"), "a".repeat(40));
        let path = seal_path(&home, &root, &digest, &head).unwrap();
        seal_dir(&home, &root, true).unwrap();
        let record = SealRecord {
            bundle_digest: digest,
            verdict: "publishable".into(),
            head_sha: head,
        };
        (tmp, home, root, record, path)
    }

    #[test]
    fn story_4170_forged_checkout_record_is_not_issued() {
        let (_tmp, home, root, record, real) = fixture();
        let body = serde_json::to_string(&record).unwrap();
        // A record the caller wrote at the seal path, rooted in the checkout.
        let forged = seal_path(&root, &root, &record.bundle_digest, &record.head_sha).unwrap();
        std::fs::create_dir_all(forged.parent().unwrap()).unwrap();
        std::fs::write(&forged, &body).unwrap();
        assert_eq!(lookup_record(&home, &root, &record).unwrap(), None);
        issue_in(&home, &root, &record).unwrap();
        assert!(real.is_file() && issue_in(&home, &root, &record).is_ok());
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
        // A linked ancestor refuses both, and nothing lands in its target (F2).
        std::fs::remove_file(&path).unwrap();
        for link in [home.join(".aida/review-seals"), home.join(".aida")] {
            std::fs::rename(&link, link.with_extension("moved")).unwrap();
            std::os::unix::fs::symlink(link.with_extension("moved"), &link).unwrap();
            assert!(issue_in(&home, &root, &record).is_err());
            assert!(lookup_record(&home, &root, &record).is_err() && !path.exists());
        }
    }

    /// Real prepare (F3), AIDA_HOME and HOME in the checkout (F1): passwd home only.
    #[test]
    fn story_4170_prepare_seals_the_json_report_with_its_verdict() {
        if crate::test_env::run_path_isolated_test() {
            return;
        }
        let (_tmp, home, root, _, _) = fixture();
        let local = root.join(".home");
        let env = Some(local.to_str().unwrap());
        let extra = [("AIDA_HOME", env), ("HOME", env)];
        let _guard = crate::test_env::AmbientGuard::hermetic_and(&root, None, &extra);
        let base = crate::test_git::commit_fixture(&root);
        std::fs::write(root.join("a.rs"), "new").unwrap();
        crate::test_git::submodule::git(&root, &["add", "a.rs"]);
        let head = crate::test_git::commit_fixture(&root);
        let found = r#"[{"path":"a.rs","severity":"high","category":"bug","message":"m"}]"#;
        std::fs::write(root.join("f.json"), found).unwrap();
        let mut args = crate::review_prepare::ReviewPrepareArgs::default();
        (args.from, args.json, args.write) = (Some(base), true, Some(root.join("out.json")));
        args.anchor_findings = Some(root.join("f.json"));
        let store = crate::Storage::new(root.join("requirements.yaml"));
        let prepare = |passwd: PathBuf| {
            TEST_PASSWD_HOME.set(Some(passwd));
            crate::review_prepare::handle_review_prepare(&args, &store).unwrap();
            std::fs::read(root.join("out.json")).unwrap()
        };
        let digest = bundle_digest(&prepare(home));
        let seal = lookup(&root, &digest, &head).unwrap().unwrap();
        let why = "the unknown runner behind --anchor-findings could read local files";
        assert_eq!(seal.verdict, format!("refused: {why}"));
        assert!(!local.join(".aida").exists());
        // A forged env-home record is never read; a checkout-local home warns, renders.
        let forged = seal_path(&local, &root, &digest, &head).unwrap();
        std::fs::create_dir_all(forged.parent().unwrap()).unwrap();
        std::fs::write(&forged, serde_json::to_vec(&seal).unwrap()).unwrap();
        std::fs::remove_file(root.join("out.json")).unwrap();
        assert!(!prepare(local.clone()).is_empty());
        assert!(lookup(&root, &digest, &head).is_err());
    }
}
