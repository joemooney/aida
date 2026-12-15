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
    /// Written only by this issuer; a pre-gate three-field seal reads as 0 and refuses.
    #[serde(default)] // trace:STORY-4170 | ai:claude
    pub format: u32,
}

/// The seal format the publish gate accepts. trace:STORY-4170 | ai:claude
const SEAL_FORMAT: u32 = 1;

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
thread_local!(pub(crate) static TEST_PASSWD_HOME: std::cell::RefCell<Option<PathBuf>> = Default::default());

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
    lost: &[String],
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
    // A failed provider leaves the context unknown: a refusal. trace:STORY-4170 | ai:claude
    let gone = format!("work-item provider unavailable ({})", lost.join(", "));
    let gone = (!lost.is_empty()).then_some(gone);
    let why: Vec<String> = [read, resume, external, gone]
        .into_iter()
        .flatten()
        .collect();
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
        format: SEAL_FORMAT,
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
    let rename = |flags| rfs::renameat_with(&dir, &tmp, &dir, &name, flags).is_ok();
    let synced = file.write_all(&body).and_then(|()| file.sync_all()).is_ok();
    let mut renamed = synced && rename(rfs::RenameFlags::NOREPLACE);
    let had = (!renamed).then(|| read_seal(&dir, &name, digest, head));
    // A refusal atomically replaces an earlier "publishable" seal for these bytes at
    // this head (F2); a publishable record never replaces anything. trace:STORY-4170 | ai:claude
    let open = |r: &SealRecord| r.verdict == "publishable";
    if let (true, Some(Ok(Some(had)))) = (synced, &had) {
        // A pre-gate seal is always replaced. trace:STORY-4170 | ai:claude
        let legacy = had.format != SEAL_FORMAT;
        renamed = (legacy || open(had) && !open(record)) && rename(rfs::RenameFlags::empty());
    }
    let _ = (!renamed).then(|| rfs::unlinkat(&dir, &tmp, rfs::AtFlags::empty()));
    match (renamed, had.transpose()?.flatten()) {
        (true, _) => Ok(()),
        // The same record issued before is not an error; anything else there is.
        (false, Some(had)) if had == *record => Ok(()),
        _ => bail!("issuing review seal {name}: not written, or another seal is there"),
    }
}

/// The seal `prepare` issued for this bundle digest at this head, if any. Anything
/// but a private regular file naming this bundle and head is an error.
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
    // Read one byte past the cap: a larger file refuses, never parses a prefix (F4).
    let (mut body, cap) = (Vec::new(), SEAL_CAP);
    Read::read_to_end(&mut std::fs::File::from(fd).take(cap + 1), &mut body)?;
    anyhow::ensure!(
        body.len() as u64 <= cap,
        "review seal {name} is over {cap} bytes"
    );
    let record: SealRecord = serde_json::from_slice(&body).context("not a review seal")?;
    if record.bundle_digest != digest || record.head_sha != head {
        bail!("{name} names another bundle or head");
    }
    Ok(Some(record))
}

const SEAL_CAP: u64 = 1 << 14;

/// Why the publish gate refused a report; the caller exits [`SealRefusal::EXIT_CODE`].
#[derive(Debug)]
pub(crate) struct SealRefusal(pub String);
impl SealRefusal {
    pub(crate) const EXIT_CODE: i32 = 2;
}
impl std::fmt::Display for SealRefusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "publish refused: {}", self.0)
    }
}
impl std::error::Error for SealRefusal {}

/// Publish only the exact report bytes `prepare` sealed "publishable" at `head`.
/// The context is never rebuilt from the report's own fields.
// trace:STORY-4170 | ai:claude
#[cfg_attr(not(test), allow(dead_code))] // the publish command (S1b) is its caller
pub(crate) fn gate_publish(root: &Path, report: &[u8], head: &str) -> Result<(), SealRefusal> {
    let home = passwd_home().map_err(|e| SealRefusal(format!("{e:#}")))?;
    gate_in(&home, root, report, head)
}

fn gate_in(home: &Path, root: &Path, report: &[u8], head: &str) -> Result<(), SealRefusal> {
    let digest = bundle_digest(report);
    let seal = lookup_in(home, root, &digest, head).map_err(|e| SealRefusal(format!("{e:#}")))?;
    let seal = seal.ok_or_else(|| {
        SealRefusal("no seal from review prepare for this exact report at this head".into())
    })?;
    if seal.format != SEAL_FORMAT {
        let why = "seal predates the publish gate; re-run review prepare"; // trace:STORY-4170 | ai:claude
        return Err(SealRefusal(why.into()));
    }
    match seal.verdict.as_str() {
        "publishable" => Ok(()),
        why => Err(SealRefusal(format!("prepare sealed this report {why}"))),
    }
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
            format: SEAL_FORMAT,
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

    /// A leaf link to a valid, matching, publishable seal is refused at the open,
    /// not as junk or as another bundle's seal.
    #[cfg(unix)]
    #[test] // trace:STORY-4170 | ai:claude
    fn story_4170_symlink_to_a_valid_matching_seal_is_refused_by_the_gate() {
        let (_tmp, home, root, record, path) = fixture();
        let head = record.head_sha.clone();
        issue_in(&home, &root, &record).unwrap();
        assert!(gate_in(&home, &root, b"{}", &head).is_ok());
        let moved = path.with_extension("moved");
        std::fs::rename(&path, &moved).unwrap();
        std::os::unix::fs::symlink(&moved, &path).unwrap();
        let refused = format!("{:#}", lookup_record(&home, &root, &record).unwrap_err());
        assert!(refused.contains("refusing review seal"), "{refused}");
        let gate = gate_in(&home, &root, b"{}", &head).unwrap_err().0;
        assert!(gate.contains("refusing review seal"), "{gate}");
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
        // The gate: the real seal refuses with its reason. trace:STORY-4170 | ai:claude
        let report = std::fs::read(root.join("out.json")).unwrap();
        let refused = gate_publish(&root, &report, &head).unwrap_err().to_string();
        assert!(refused.contains(why), "{refused}");
        // A forged env-home record is never read; a checkout-local home warns, renders.
        let forged = seal_path(&local, &root, &digest, &head).unwrap();
        std::fs::create_dir_all(forged.parent().unwrap()).unwrap();
        std::fs::write(&forged, serde_json::to_vec(&seal).unwrap()).unwrap();
        std::fs::remove_file(root.join("out.json")).unwrap();
        assert!(!prepare(local.clone()).is_empty());
        assert!(lookup(&root, &digest, &head).is_err());
    }

    /// A `.aida`-only link, the inner dirs real, refuses; its target is untouched.
    #[cfg(unix)]
    #[test] // trace:STORY-4170 | ai:claude
    fn story_4170_aida_only_link_refuses_and_target_is_untouched() {
        let (tmp, home, root, record, _) = fixture();
        let moved = tmp.path().join("elsewhere");
        std::fs::rename(home.join(".aida"), &moved).unwrap();
        std::os::unix::fs::symlink(&moved, home.join(".aida")).unwrap();
        assert!(issue_in(&home, &root, &record).is_err());
        assert!(gate_in(&home, &root, b"{}", &record.head_sha).is_err());
        let inner = moved.join("review-seals").join(project_key(&root));
        assert_eq!(std::fs::read_dir(inner).unwrap().count(), 0);
    }

    /// F2: a refusal replaces an earlier publishable seal for the same bytes at the
    /// same head; a later publishable never replaces a refusal.
    #[test] // trace:STORY-4170 | ai:claude
    fn story_4170_refusal_replaces_a_publishable_seal_never_the_reverse() {
        let (_tmp, home, root, open, path) = fixture();
        let why = "refused: work-item provider unavailable (PAY-1)".to_string();
        let refused = SealRecord {
            verdict: why.clone(),
            ..open.clone()
        };
        issue_in(&home, &root, &open).unwrap();
        issue_in(&home, &root, &refused).unwrap();
        assert!(issue_in(&home, &root, &open).is_err());
        assert_eq!(lookup_record(&home, &root, &open).unwrap(), Some(refused));
        let e = gate_in(&home, &root, b"{}", &open.head_sha).unwrap_err();
        assert!(e.to_string().ends_with(&why), "{e}");
        let dir = std::fs::read_dir(path.parent().unwrap()).unwrap();
        assert_eq!(dir.count(), 1, "no temp file is left behind");
    }

    /// F4: valid JSON padded to the cap with trailing garbage refuses, never parses.
    #[test] // trace:STORY-4170 | ai:claude
    fn story_4170_seal_over_the_cap_refuses() {
        let (_tmp, home, root, record, path) = fixture();
        let mut body = serde_json::to_vec(&record).unwrap();
        body.resize(SEAL_CAP as usize, b' ');
        std::fs::write(&path, [&body[..], b"garbage"].concat()).unwrap();
        let e = gate_in(&home, &root, b"{}", &record.head_sha).unwrap_err();
        assert!(e.to_string().contains("over 16384 bytes"), "{e}");
    }

    /// F1: a pre-gate three-field seal for the exact report and head is refused;
    /// a re-run of prepare replaces it. trace:STORY-4170 | ai:claude
    #[test]
    fn story_4170_legacy_seal_without_format_is_refused() {
        let (_tmp, home, root, record, path) = fixture();
        let head = record.head_sha.clone();
        let legacy = serde_json::json!({"bundle_digest": record.bundle_digest,
            "verdict": "publishable", "head_sha": head});
        std::fs::write(&path, serde_json::to_vec(&legacy).unwrap()).unwrap();
        let e = gate_in(&home, &root, b"{}", &head).unwrap_err().0;
        assert!(
            e.contains("seal predates the publish gate; re-run review prepare"),
            "{e}"
        );
        issue_in(&home, &root, &record).unwrap();
        assert!(gate_in(&home, &root, b"{}", &head).is_ok());
    }

    /// F2: each refusal reason alone, through real issuance, refuses at the gate.
    #[test] // trace:STORY-4170 | ai:claude
    fn story_4170_external_context_or_resume_alone_refuses_at_the_gate() {
        let (_tmp, home, root, record, _) = fixture();
        TEST_PASSWD_HOME.set(Some(home.clone()));
        let gate = |external: bool, resumed: bool| {
            let mut bundle = crate::review_report::tests::sample_bundle();
            bundle.head_ref = Some(record.head_sha.clone());
            let jira = Some("jira".to_string());
            bundle.linked_specs[0].external_provider = external.then_some(jira).flatten();
            issue_for_prepare(&root, &bundle, &[], resumed, &[]).unwrap();
            let report = serde_json::to_string_pretty(&bundle).unwrap();
            gate_in(&home, &root, report.as_bytes(), &record.head_sha)
        };
        assert!(
            gate(false, false).is_ok(),
            "the clean bundle is publishable"
        );
        let e = gate(true, false).unwrap_err().0;
        assert!(e.contains("external/private work-item context"), "{e}");
        let e = gate(false, true).unwrap_err().0;
        assert!(e.contains("resumed results are not posted"), "{e}");
    }
}
