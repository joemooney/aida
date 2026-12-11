//! Dedicated append-only local storage for human line comments (`STORY-HOME-924`).
//!
//! Line comments live in `<sarif>.line-comments.jsonl`, completely isolated from
//! `<sarif>.feedback.jsonl` so ordinary finding feedback remains untouched.
//! Appends serialize via a bounded non-blocking `try_lock_exclusive` on a fixed
//! 38-byte lock file (`.aida-lc-<sha256[..24]>.lock`) using repo-confined
//! `PinnedDir` handles (`O_NOFOLLOW | O_NONBLOCK | O_CLOEXEC`) and lossless
//! raw-byte atomic renames.
// trace:STORY-b6b1278890774ef993d2ebc327862470-924 | ai:antigravity

use crate::review_prepare as rp;
use rustix::fs::{self as rfs, AtFlags, Mode, OFlags};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsStr;
use std::io::Read;
use std::os::unix::fs::MetadataExt;
use std::path::{Component, Path};
use std::time::{Duration, Instant};

pub(crate) const MAX_LINE_COMMENTS_BYTES: u64 = 2 * 1024 * 1024;
pub(crate) const DEFAULT_LINE_COMMENT_LOCK_TIMEOUT: Duration = Duration::from_secs(3);
pub(crate) const SYNCED_SCOPES_SUBDIR: &str = ".aida/reviews/.synced-scopes";
const MAX_FILENAME_BYTES: usize = 255;

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct ScopeHdr<'a> {
    #[serde(rename = "aida_synced_scope")]
    s: &'a str,
    v: u8,
}
type WRes = std::result::Result<(), LineCommentWriteError>;
fn no_entry(d: &rp::PinnedDir, name: &str) -> bool {
    rfs::statat(d, name, AtFlags::SYMLINK_NOFOLLOW).err() == Some(rustix::io::Errno::NOENT)
}
fn strip_scope_hdr<'a>(raw: &'a [u8], sc: &str) -> Option<&'a [u8]> {
    let h = raw.split(|&b| b == b'\n').next()?;
    let s = std::str::from_utf8(h.strip_suffix(b"\r").unwrap_or(h)).ok()?;
    let p: ScopeHdr<'_> = serde_json::from_str(s).ok()?;
    (p.v == 1 && p.s == sc).then(|| raw.get(h.len() + 1..).unwrap_or(&[]))
}
// trace:STORY-b6b1278890774ef993d2ebc327862470-924 | ai:antigravity
pub(crate) fn is_reserved_synced_scopes_path(root: &Path, path: &Path) -> bool {
    let (raw, Ok(rc)) = (root.join(SYNCED_SCOPES_SUBDIR), root.canonicalize()) else {
        return false;
    };
    let dir = std::fs::symlink_metadata(&raw).is_ok_and(|m| m.file_type().is_dir());
    let res = (dir && rp::open_confined_output_dir(root, &raw.join("_")).is_ok())
        .then(|| raw.canonicalize().ok())
        .flatten()
        .unwrap_or_else(|| rc.join(SYNCED_SCOPES_SUBDIR));
    let hit = |p: &Path| {
        let anc = p.ancestors().find(|a| a.canonicalize().is_ok())?;
        let rel = p.strip_prefix(anc).ok()?;
        let ok = rel.components().all(|c| matches!(c, Component::Normal(_)));
        ok.then(|| {
            anc.canonicalize()
                .ok()
                .map(|c| c.join(rel).starts_with(&res))
        })?
    };
    let full = root.join(path);
    hit(&full) == Some(true) || full.parent().and_then(hit) == Some(true)
}
fn is_not_found(e: &anyhow::Error) -> bool {
    e.downcast_ref::<std::io::Error>()
        .is_some_and(|io| io.kind() == std::io::ErrorKind::NotFound)
}
// trace:STORY-b6b1278890774ef993d2ebc327862470-924 | ai:antigravity
pub(crate) fn load_synced_line_comments(root: &Path, sc: &str) -> LineCommentsLoadResult {
    let (base, lf) = (format!("{sc}.aida-scope"), format!("synced-{sc}.sarif"));
    let np = root.join(SYNCED_SCOPES_SUBDIR).join(&base);
    let lp = root.join(".aida/reviews").join(&lf);
    let unavail = || warn_res("report directory could not be opened");
    let nr = match rp::open_confined_output_dir(root, &np) {
        Ok(d) => match rfs::statat(&d, &base, AtFlags::SYMLINK_NOFOLLOW) {
            Err(rustix::io::Errno::NOENT) => load_scoped(root, &np, Some(sc)),
            Ok(_) => warn_res("synced scope storage collision"),
            Err(_) => unavail(),
        },
        Err(e) if is_not_found(&e) => LineCommentsLoadResult::default(),
        Err(_) => unavail(),
    };
    let mut r = match rp::open_confined_output_dir(root, &lp) {
        Ok(d) => match rfs::statat(&d, &lf, AtFlags::SYMLINK_NOFOLLOW) {
            Err(rustix::io::Errno::NOENT) => load_scoped(root, &lp, None),
            Ok(_) => LineCommentsLoadResult::default(),
            Err(_) => unavail(),
        },
        Err(e) if is_not_found(&e) => LineCommentsLoadResult::default(),
        Err(_) => unavail(),
    };
    r.comments.extend(nr.comments);
    (r.omitted, r.incomplete) = (r.omitted + nr.omitted, r.incomplete | nr.incomplete);
    let mut ws: Vec<_> = [r.warning, nr.warning].into_iter().flatten().collect();
    ws.dedup();
    r.warning = (!ws.is_empty()).then(|| ws.join("; "));
    r
}
// trace:STORY-b6b1278890774ef993d2ebc327862470-924 | ai:antigravity
pub(crate) fn append_synced_lc(r: &Path, sc: &str, c: &LineComment, t: Duration) -> WRes {
    let np = r.join(format!("{SYNCED_SCOPES_SUBDIR}/{sc}.aida-scope"));
    let e = |x| LineCommentWriteError::Refused(format!("{x:#}"));
    rp::open_confined_output_dir_labeled(r, &np, true, "output", "output").map_err(e)?;
    append_scoped(r, &np, c, t, Some(sc))
}
pub(crate) fn warn_res(m: &str) -> LineCommentsLoadResult {
    let mut r = LineCommentsLoadResult::default();
    (r.omitted, r.incomplete, r.warning) = (1, true, Some(m.into()));
    r
}

/// Read a disk SARIF file through one nonblocking descriptor, checking type
/// and size on that same FD before reading any bytes while preserving exact
/// pathname semantics (e.g. refusing trailing-slash regular-file operands).
// trace:STORY-b6b1278890774ef993d2ebc327862470-924 | ai:antigravity
pub(crate) fn read_disk_sarif(sarif_path: &Path, max_bytes: u64) -> anyhow::Result<String> {
    use anyhow::Context;
    let flags = OFlags::RDONLY | OFlags::NONBLOCK | OFlags::CLOEXEC;
    let fd = rfs::open(sarif_path, flags, Mode::empty())
        .with_context(|| format!("read SARIF {}", sarif_path.display()))?;
    let file = std::fs::File::from(fd);
    let meta = file
        .metadata()
        .with_context(|| format!("read SARIF metadata {}", sarif_path.display()))?;
    anyhow::ensure!(
        meta.is_file(),
        "SARIF input {} must be a regular file",
        sarif_path.display()
    );
    anyhow::ensure!(
        meta.len() <= max_bytes,
        "SARIF input {} exceeds {} MiB limit",
        sarif_path.display(),
        max_bytes / (1024 * 1024)
    );
    let mut buf = Vec::new();
    file.take(max_bytes + 1)
        .read_to_end(&mut buf)
        .with_context(|| format!("read SARIF {}", sarif_path.display()))?;
    anyhow::ensure!(
        (buf.len() as u64) <= max_bytes,
        "SARIF input {} grew past {} MiB limit during read",
        sarif_path.display(),
        max_bytes / (1024 * 1024)
    );
    String::from_utf8(buf).with_context(|| format!("read SARIF {}", sarif_path.display()))
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub(crate) struct LineComment {
    pub id: String,
    pub path: String,
    /// `"new"` | `"old"`
    pub side: String,
    pub line: usize,
    pub author: String,
    pub timestamp: String,
    pub body: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub head_sha: Option<String>,
}

#[derive(Debug, Clone, Default)]
pub(crate) struct LineCommentsLoadResult {
    pub comments: Vec<LineComment>,
    pub omitted: usize,
    pub warning: Option<String>,
    pub incomplete: bool,
}

#[derive(Debug)]
pub(crate) enum LineCommentWriteError {
    Busy(String),
    Refused(String),
}

impl std::fmt::Display for LineCommentWriteError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Busy(m) | Self::Refused(m) => f.write_str(m),
        }
    }
}

pub(crate) struct SidecarNames {
    pub sidecar_name: String,
    pub lock_name: String,
}

/// Derive the dedicated `<sarif>.line-comments.jsonl` sidecar name and fixed 38-byte
/// lock filename `.aida-lc-<sha256[..24]>.lock` for a SARIF report path.
// trace:STORY-b6b1278890774ef993d2ebc327862470-924 | ai:antigravity
pub(crate) fn sidecar_names_for_sarif(
    sarif_path: &Path,
) -> std::result::Result<SidecarNames, LineCommentWriteError> {
    let sarif_name = sarif_path
        .file_name()
        .and_then(|n| n.to_str())
        .filter(|n| !n.is_empty())
        .ok_or_else(|| {
            LineCommentWriteError::Refused("report filename is not valid UTF-8".into())
        })?;
    let sidecar_name = format!("{sarif_name}.line-comments.jsonl");
    if sidecar_name.len() > MAX_FILENAME_BYTES {
        return Err(LineCommentWriteError::Refused(format!(
            "report filename is too long to create line comments sidecar ({} bytes exceeds {MAX_FILENAME_BYTES}-byte limit)",
            sidecar_name.len()
        )));
    }
    let digest = Sha256::digest(sarif_name.as_bytes());
    let hex: String = digest.iter().map(|b| format!("{b:02x}")).collect();
    let lock_name = format!(".aida-lc-{}.lock", &hex[..24]);
    Ok(SidecarNames {
        sidecar_name,
        lock_name,
    })
}

pub(crate) fn generate_line_comment_id() -> std::result::Result<String, LineCommentWriteError> {
    let mut bytes = [0u8; 16];
    getrandom::getrandom(&mut bytes).map_err(|e| {
        LineCommentWriteError::Refused(format!("CSPRNG unavailable for comment ID: {e}"))
    })?;
    let mut out = String::with_capacity(35);
    out.push_str("lc-");
    for b in bytes {
        out.push_str(&format!("{b:02x}"));
    }
    Ok(out)
}

fn is_valid_commit_sha(sha: &str) -> bool {
    (7..=64).contains(&sha.len()) && sha.bytes().all(|b| b.is_ascii_hexdigit())
}

fn is_valid_comment(c: &LineComment) -> bool {
    !c.id.trim().is_empty()
        && !c.path.is_empty()
        && matches!(c.side.as_str(), "new" | "old")
        && c.line >= 1
        && !c.body.trim().is_empty()
        && c.head_sha.as_deref().is_none_or(is_valid_commit_sha)
}

/// Read `<sarif>.line-comments.jsonl` through a repo-confined `PinnedDir` handle,
/// fail-soft for UI display:
/// - Never fails the page on long report names, missing files, damaged lines,
///   unknown JSON fields, or files exceeding the size cap.
/// - Returns readable comments plus `omitted` count and a human-readable warning.
// trace:STORY-b6b1278890774ef993d2ebc327862470-924 | ai:antigravity
pub(crate) fn load_line_comments(root: &Path, path: &Path) -> LineCommentsLoadResult {
    load_scoped(root, path, None)
}
fn load_scoped(project_root: &Path, sarif_path: &Path, sc: Option<&str>) -> LineCommentsLoadResult {
    let Ok(names) = sidecar_names_for_sarif(sarif_path) else {
        return LineCommentsLoadResult::default();
    };
    // trace:STORY-3673.AC1 | ai:claude — only a missing report directory means "no
    // comments"; any other open failure (lost permission, refusal) is unavailable.
    let dir = match crate::review_prepare::open_confined_output_dir(project_root, sarif_path) {
        Ok(dir) => dir,
        Err(e)
            if e.downcast_ref::<std::io::Error>()
                .is_some_and(|io| io.kind() == std::io::ErrorKind::NotFound) =>
        {
            return LineCommentsLoadResult::default();
        }
        Err(_) => return warn_res("report directory could not be opened"),
    };
    let open_res = {
        if dir.verify_confined().is_err() {
            return warn_res("confinement failed");
        }
        match rfs::openat(
            &dir,
            &names.sidecar_name,
            OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC,
            Mode::empty(),
        ) {
            Ok(fd) => Ok(std::fs::File::from(fd)),
            Err(rustix::io::Errno::NOENT) => return LineCommentsLoadResult::default(),
            Err(e) => Err(e.to_string()),
        }
    };

    let file = match open_res {
        Ok(f) => f,
        Err(_) => {
            return LineCommentsLoadResult {
                comments: Vec::new(),
                omitted: 1,
                warning: Some("line comments file could not be read safely".into()),
                incomplete: true,
            };
        }
    };
    let Ok(meta) = file.metadata() else {
        return LineCommentsLoadResult {
            comments: Vec::new(),
            omitted: 1,
            warning: Some("line comments file metadata unavailable".into()),
            incomplete: true,
        };
    };
    if !meta.file_type().is_file() {
        return LineCommentsLoadResult {
            comments: Vec::new(),
            omitted: 1,
            warning: Some("line comments sidecar is not a regular file".into()),
            incomplete: true,
        };
    }
    if meta.nlink() > 1 || dir.verify_confined().is_err() {
        return warn_res("sidecar hard links or confinement");
    }

    let mut raw = Vec::new();
    let read_res = file
        .take(MAX_LINE_COMMENTS_BYTES.saturating_add(1))
        .read_to_end(&mut raw);
    if read_res.is_err() {
        return LineCommentsLoadResult {
            comments: Vec::new(),
            omitted: 1,
            warning: Some("failed reading line comments sidecar".into()),
            incomplete: true,
        };
    }
    parse_scoped(&raw, sc)
}

// trace:STORY-b6b1278890774ef993d2ebc327862470-924 | ai:antigravity
pub(crate) fn parse_line_comments_bytes(raw: &[u8]) -> LineCommentsLoadResult {
    parse_scoped(raw, None)
}
fn parse_scoped(raw: &[u8], expected_scope: Option<&str>) -> LineCommentsLoadResult {
    let oversized = (raw.len() as u64) > MAX_LINE_COMMENTS_BYTES;
    let slice = if oversized {
        let cap = &raw[..MAX_LINE_COMMENTS_BYTES as usize];
        match cap.iter().rposition(|&b| b == b'\n') {
            Some(pos) => &cap[..pos],
            None => &[],
        }
    } else {
        &raw[..]
    };
    let Some(slice) = expected_scope.map_or(Some(slice), |sc| strip_scope_hdr(slice, sc)) else {
        return warn_res("unowned synced scope sidecar");
    };
    let mut comments = Vec::new();
    let mut omitted = usize::from(oversized);
    for line_bytes in slice.split(|&b| b == b'\n') {
        let line_bytes = line_bytes.strip_suffix(b"\r").unwrap_or(line_bytes);
        if line_bytes.iter().all(|b| b.is_ascii_whitespace()) {
            continue;
        }
        let Ok(line) = std::str::from_utf8(line_bytes) else {
            omitted += 1;
            continue;
        };
        match serde_json::from_str::<LineComment>(line) {
            Ok(c) if is_valid_comment(&c) => comments.push(c),
            _ => omitted += 1,
        }
    }
    let warning = if oversized {
        Some(format!(
            "line comments file exceeds {} MiB limit; showing {} readable entry(ies) (additional entries truncated)",
            MAX_LINE_COMMENTS_BYTES / (1024 * 1024),
            comments.len()
        ))
    } else if omitted > 0 {
        Some(format!(
            "{omitted} unreadable line comment entry(ies) omitted"
        ))
    } else {
        None
    };
    LineCommentsLoadResult {
        comments,
        omitted,
        warning,
        incomplete: oversized || omitted > 0,
    }
}

// trace:STORY-b6b1278890774ef993d2ebc327862470-924 | ai:antigravity
#[allow(dead_code)] // used by STORY-HOME-924 PR 2b-2
pub(crate) fn serialize_line_comments_jsonl(cs: &[LineComment]) -> String {
    cs.iter()
        .filter(|c| is_valid_comment(c))
        .filter_map(|c| serde_json::to_string(c).ok().map(|s| format!("{s}\n")))
        .collect()
}

// trace:STORY-b6b1278890774ef993d2ebc327862470-924 | ai:antigravity
#[allow(dead_code)] // used by STORY-HOME-924 PR 2b-2
pub(crate) fn fold_synced_comment(
    map: &mut BTreeMap<String, LineComment>,
    bad: &mut BTreeSet<String>,
    c: LineComment,
    keep_existing: bool,
) {
    if let Some(ex) = map.get_mut(&c.id) {
        if *ex != c {
            bad.insert(c.id.clone());
            let k = |x: &LineComment| serde_json::to_string(x).unwrap_or_default();
            if !keep_existing && k(&c) < k(ex) {
                *ex = c;
            }
        }
    } else {
        map.insert(c.id.clone(), c);
    }
}

// trace:STORY-b6b1278890774ef993d2ebc327862470-924 | ai:antigravity
#[allow(dead_code)] // used by STORY-HOME-924 PR 2b-2
pub(crate) fn merge_line_comments(
    synced: &LineCommentsLoadResult,
    local: LineCommentsLoadResult,
) -> LineCommentsLoadResult {
    let (mut map, mut bad) = (BTreeMap::new(), BTreeSet::new());
    for c in local.comments {
        map.entry(c.id.clone()).or_insert(c);
    }
    for c in &synced.comments {
        fold_synced_comment(&mut map, &mut bad, c.clone(), true);
    }
    let mut comments: Vec<_> = map.into_values().collect();
    comments.sort_by(|a, b| (&a.timestamp, &a.id).cmp(&(&b.timestamp, &b.id)));
    let mut w: Vec<_> = [&synced.warning, &local.warning]
        .into_iter()
        .flatten()
        .cloned()
        .collect();
    if !bad.is_empty() {
        let ids: Vec<_> = bad.into_iter().collect();
        w.push(format!("synced conflict kept local ({})", ids.join(", ")));
    }
    LineCommentsLoadResult {
        comments,
        omitted: synced.omitted + local.omitted,
        warning: (!w.is_empty()).then(|| w.join("; ")),
        incomplete: synced.incomplete || local.incomplete,
    }
}

/// Append one `LineComment` atomically and losslessly under a bounded non-blocking
/// exclusive flock on `.aida-lc-<sha256[..24]>.lock` inside a repo-confined
/// `PinnedDir` handle (`review_prepare::open_confined_output_dir`).
///
/// Preserves every existing byte verbatim (never drops damaged/future-version lines)
/// and refuses to save if the directory escapes the repository/enters Git metadata,
/// if Git metadata cannot be verified, or if the existing sidecar cannot be read safely.
// trace:STORY-b6b1278890774ef993d2ebc327862470-924 | ai:antigravity
pub(crate) fn append_line_comment(
    project_root: &Path,
    sarif_path: &Path,
    comment: &LineComment,
    lock_timeout: Duration,
) -> WRes {
    append_scoped(project_root, sarif_path, comment, lock_timeout, None)
}
fn append_scoped(
    project_root: &Path,
    sarif_path: &Path,
    comment: &LineComment,
    lock_timeout: Duration,
    expected_scope: Option<&str>,
) -> WRes {
    let names = sidecar_names_for_sarif(sarif_path)?;
    let serialized = serde_json::to_string(comment)
        .map_err(|e| LineCommentWriteError::Refused(format!("serialize line comment: {e}")))?;

    use fs2::FileExt;
    use rustix::fs::{Mode, OFlags};

    let dir_fd = crate::review_prepare::open_confined_output_dir(project_root, sarif_path)
        .map_err(|e| {
            LineCommentWriteError::Refused(format!(
                "refusing to write line comments outside confined repository directory: {e:#}"
            ))
        })?;
    dir_fd.verify_confined().map_err(|e| {
        LineCommentWriteError::Refused(format!("report directory confinement failed: {e}"))
    })?;

    let lock_fd = rustix::fs::openat(
        &dir_fd,
        &names.lock_name,
        OFlags::RDWR | OFlags::CREATE | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC,
        Mode::from_raw_mode(0o600),
    )
    .map_err(|e| LineCommentWriteError::Refused(format!("open line comment lock: {e}")))?;
    dir_fd.verify_write().map_err(|e| {
        LineCommentWriteError::Refused(format!("report directory confinement failed: {e}"))
    })?;
    let lock_file = std::fs::File::from(lock_fd);
    let lock_meta = lock_file
        .metadata()
        .map_err(|e| LineCommentWriteError::Refused(format!("stat line comment lock: {e}")))?;
    if !lock_meta.file_type().is_file() || lock_meta.nlink() > 1 {
        return Err(LineCommentWriteError::Refused(
            "lock must be single-linked regular file".into(),
        ));
    }

    let deadline = Instant::now() + lock_timeout;
    loop {
        match lock_file.try_lock_exclusive() {
            Ok(()) => break,
            Err(e) if aida_core::file_lock::is_lock_contended(&e) => {
                if Instant::now() >= deadline {
                    return Err(LineCommentWriteError::Busy(
                        "Line comments file is busy in another session; please retry.".into(),
                    ));
                }
                std::thread::sleep(Duration::from_millis(25));
            }
            Err(e) => {
                return Err(LineCommentWriteError::Refused(format!(
                    "acquire line comment lock: {e}"
                )));
            }
        }
    }

    dir_fd.verify_confined().map_err(|e| {
        LineCommentWriteError::Refused(format!("report directory confinement failed: {e}"))
    })?;
    if expected_scope.is_some_and(|sc| !no_entry(&dir_fd, &format!("{sc}.aida-scope"))) {
        return Err(LineCommentWriteError::Refused("collision".into()));
    }
    // Read existing bytes losslessly under the lock; refuse to overwrite if unreadable/oversized.
    let mut payload = match rustix::fs::openat(
        &dir_fd,
        &names.sidecar_name,
        OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC,
        Mode::empty(),
    ) {
        Ok(fd) => {
            let f = std::fs::File::from(fd);
            let meta = f.metadata().map_err(|e| {
                LineCommentWriteError::Refused(format!("stat line comments sidecar: {e}"))
            })?;
            if !meta.file_type().is_file() {
                return Err(LineCommentWriteError::Refused(
                    "existing line comments sidecar is not a regular file; refusing to save".into(),
                ));
            }
            if meta.nlink() > 1 {
                return Err(LineCommentWriteError::Refused("sidecar hard links".into()));
            }
            if meta.len() > MAX_LINE_COMMENTS_BYTES {
                return Err(LineCommentWriteError::Refused(
                    "existing line comments sidecar exceeds size limit; refusing to overwrite"
                        .into(),
                ));
            }
            let mut existing = Vec::with_capacity(meta.len() as usize + serialized.len() + 2);
            f.take(MAX_LINE_COMMENTS_BYTES.saturating_add(1))
                .read_to_end(&mut existing)
                .map_err(|e| {
                    LineCommentWriteError::Refused(format!(
                        "read existing line comments sidecar: {e}"
                    ))
                })?;
            if (existing.len() as u64) > MAX_LINE_COMMENTS_BYTES {
                return Err(LineCommentWriteError::Refused(
                    "existing line comments sidecar exceeds size limit; refusing to overwrite"
                        .into(),
                ));
            }
            if expected_scope.is_some_and(|sc| strip_scope_hdr(&existing, sc).is_none()) {
                return Err(LineCommentWriteError::Refused("unowned".into()));
            }
            existing
        }
        Err(rustix::io::Errno::NOENT) => match expected_scope {
            None => Vec::with_capacity(serialized.len() + 1),
            Some(s) => {
                let h = serde_json::to_string(&ScopeHdr { s, v: 1 })
                    .map_err(|e| LineCommentWriteError::Refused(e.to_string()))?;
                format!("{h}\n").into_bytes()
            }
        },
        Err(e) => {
            return Err(LineCommentWriteError::Refused(format!(
                "existing line comments sidecar cannot be opened safely ({e}); refusing to save"
            )));
        }
    };

    if !payload.is_empty() && !payload.ends_with(b"\n") {
        payload.push(b'\n');
    }
    payload.extend_from_slice(serialized.as_bytes());
    payload.push(b'\n');
    if (payload.len() as u64) > MAX_LINE_COMMENTS_BYTES {
        return Err(LineCommentWriteError::Refused(
            "line comments sidecar would exceed size limit; refusing to save".into(),
        ));
    }

    // Reuse review_prepare's confined atomic replacer: verifies confinement before
    // and after every mutating step (including post-rename) and skips temp cleanup
    // whenever the directory has moved outside the repository.
    crate::review_prepare::replace_confined_bytes(
        &dir_fd,
        OsStr::new(&names.sidecar_name),
        &payload,
    )
    .map_err(|e| LineCommentWriteError::Refused(format!("write line comments sidecar: {e:#}")))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn init_git_repo(dir: &Path) {
        std::fs::create_dir_all(dir).unwrap();
        let st = std::process::Command::new("git")
            .current_dir(dir)
            .args([
                "-c",
                "maintenance.auto=false",
                "-c",
                "gc.auto=0",
                "init",
                "-b",
                "main",
                "-q",
            ])
            .status()
            .unwrap();
        assert!(st.success(), "git init failed in {}", dir.display());
    }

    fn sample_comment(id: &str, body: &str) -> LineComment {
        LineComment {
            id: id.into(),
            path: "src/app.rs".into(),
            side: "new".into(),
            line: 10,
            author: "Alice".into(),
            timestamp: "2026-12-07T00:00:00Z".into(),
            body: body.into(),
            head_sha: Some("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa".into()),
        }
    }

    // trace:STORY-b6b1278890774ef993d2ebc327862470-924 | ai:antigravity
    #[test]
    fn story_home924_concurrent_writers_lose_no_comment_and_preserve_damaged_lines() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = tmp.path().join("repo");
        init_git_repo(&repo);
        let reviews = repo.join(".aida/reviews");
        std::fs::create_dir_all(&reviews).unwrap();
        let sarif = reviews.join("run.sarif");
        std::fs::write(&sarif, "{}\n").unwrap();

        // Seed one damaged JSON line, one entry with a damaged commit ID, and one entry
        // with an unknown future field.
        let sidecar = reviews.join("run.sarif.line-comments.jsonl");
        std::fs::write(
            &sidecar,
            "not-valid-json\n\
             {\"id\":\"lc-badsha\",\"path\":\"src/app.rs\",\"side\":\"new\",\"line\":3,\"author\":\"Bad\",\"timestamp\":\"2026-12-07T00:00:00Z\",\"body\":\"bad sha\",\"head_sha\":\"../bad!sha\\u0000\"}\n\
             {\"id\":\"lc-0\",\"path\":\"src/app.rs\",\"side\":\"new\",\"line\":2,\"author\":\"Pre\",\"timestamp\":\"2026-12-07T00:00:00Z\",\"body\":\"existing\",\"future_field\":123}\n",
        )
        .unwrap();

        // Two writers append concurrently; neither comment is lost and damaged bytes survive verbatim.
        let r1 = repo.clone();
        let s1 = sarif.clone();
        let r2 = repo.clone();
        let s2 = sarif.clone();
        let t1 = std::thread::spawn(move || {
            for i in 0..5 {
                append_line_comment(
                    &r1,
                    &s1,
                    &sample_comment(&format!("lc-a-{i}"), &format!("from A {i}")),
                    DEFAULT_LINE_COMMENT_LOCK_TIMEOUT,
                )
                .unwrap();
            }
        });
        let t2 = std::thread::spawn(move || {
            for i in 0..5 {
                append_line_comment(
                    &r2,
                    &s2,
                    &sample_comment(&format!("lc-b-{i}"), &format!("from B {i}")),
                    DEFAULT_LINE_COMMENT_LOCK_TIMEOUT,
                )
                .unwrap();
            }
        });
        t1.join().unwrap();
        t2.join().unwrap();

        let loaded = load_line_comments(&repo, &sarif);
        assert_eq!(loaded.comments.len(), 11, "1 seeded + 10 concurrent writes");
        assert_eq!(
            loaded.omitted, 2,
            "damaged JSON line and damaged commit ID must both be reported as omitted"
        );
        assert!(loaded.warning.is_some());
        let raw = std::fs::read_to_string(&sidecar).unwrap();
        assert!(
            raw.starts_with("not-valid-json\n"),
            "damaged entry must never be lost on append"
        );
        assert!(
            raw.contains("\"future_field\":123"),
            "unknown fields in prior entries must survive untouched"
        );
    }

    // trace:STORY-b6b1278890774ef993d2ebc327862470-924 | ai:antigravity
    #[test]
    fn story_home924_long_report_name_refuses_only_line_comment_save_and_oversized_refuses_write() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = tmp.path().join("repo");
        init_git_repo(&repo);
        let reviews = repo.join(".aida/reviews");
        std::fs::create_dir_all(&reviews).unwrap();

        // 240-byte SARIF basename -> 255-byte .feedback.jsonl is valid, while .line-comments.jsonl
        // is 260 bytes (> 255) and refuses ONLY saving a line comment cleanly.
        let long_stem = "a".repeat(234);
        let long_sarif = reviews.join(format!("{long_stem}.sarif"));
        std::fs::write(&long_sarif, "{}\n").unwrap();
        let err = append_line_comment(
            &repo,
            &long_sarif,
            &sample_comment("lc-long", "hi"),
            Duration::from_millis(200),
        )
        .unwrap_err();
        assert!(matches!(err, LineCommentWriteError::Refused(_)));
        assert!(err.to_string().contains("too long"), "{err}");
        let loaded = load_line_comments(&repo, &long_sarif);
        assert!(loaded.comments.is_empty());

        // Oversized sidecar: load still shows readable prefix + warning, save refuses to overwrite.
        let big_sarif = reviews.join("big.sarif");
        std::fs::write(&big_sarif, "{}\n").unwrap();
        let big_sidecar = reviews.join("big.sarif.line-comments.jsonl");
        let first_line = format!(
            "{}\n",
            serde_json::to_string(&sample_comment("lc-first", "ok")).unwrap()
        );
        let mut big_bytes = first_line.into_bytes();
        big_bytes.resize((MAX_LINE_COMMENTS_BYTES as usize) + 1024, b'x');
        std::fs::write(&big_sidecar, &big_bytes).unwrap();
        let loaded_big = load_line_comments(&repo, &big_sarif);
        assert_eq!(loaded_big.comments.len(), 1);
        assert!(loaded_big.omitted >= 1);
        assert!(loaded_big
            .warning
            .as_deref()
            .unwrap_or("")
            .contains("limit"));
        let save_err = append_line_comment(
            &repo,
            &big_sarif,
            &sample_comment("lc-after", "nope"),
            Duration::from_millis(200),
        )
        .unwrap_err();
        assert!(matches!(save_err, LineCommentWriteError::Refused(_)));
        assert_eq!(
            std::fs::metadata(&big_sidecar).unwrap().len(),
            big_bytes.len() as u64
        );
    }

    // trace:STORY-b6b1278890774ef993d2ebc327862470-924 | ai:antigravity
    #[test]
    fn story_home924_confinement_refuses_symlinked_parent_git_metadata_and_unverifiable_repo() {
        #[cfg(unix)]
        {
            let tmp = tempfile::tempdir().unwrap();
            let repo = tmp.path().join("repo");
            let outside = tmp.path().join("outside");
            init_git_repo(&repo);
            std::fs::create_dir_all(&outside).unwrap();
            std::fs::create_dir_all(repo.join(".aida")).unwrap();

            // 1. Symlinked intermediate directory pointing outside repo -> refused, nothing written!
            let sym_out = repo.join(".aida/reviews");
            std::os::unix::fs::symlink(&outside, &sym_out).unwrap();
            let err = append_line_comment(
                &repo,
                &sym_out.join("run.sarif"),
                &sample_comment("lc-esc", "escape"),
                Duration::from_millis(200),
            )
            .unwrap_err();
            assert!(matches!(err, LineCommentWriteError::Refused(_)));
            assert!(
                std::fs::read_dir(&outside).unwrap().next().is_none(),
                "symlinked parent must leave zero lock/temp/sidecar files outside repo"
            );

            // 2. Symlinked intermediate directory pointing into `.git` -> refused!
            std::fs::remove_file(&sym_out).unwrap();
            std::os::unix::fs::symlink(repo.join(".git"), &sym_out).unwrap();
            let git_err = append_line_comment(
                &repo,
                &sym_out.join("run.sarif"),
                &sample_comment("lc-git", "into git"),
                Duration::from_millis(200),
            )
            .unwrap_err();
            assert!(matches!(git_err, LineCommentWriteError::Refused(_)));

            // 3. Unverifiable Git metadata (non-git directory) -> refused fail-closed!
            let non_git = tmp.path().join("not-a-git-repo");
            std::fs::create_dir_all(non_git.join(".aida/reviews")).unwrap();
            let non_git_err = append_line_comment(
                &non_git,
                &non_git.join(".aida/reviews/run.sarif"),
                &sample_comment("lc-ng", "no git"),
                Duration::from_millis(200),
            )
            .unwrap_err();
            assert!(matches!(non_git_err, LineCommentWriteError::Refused(_)));
        }
    }

    // trace:STORY-3673.AC1 | ai:claude
    #[test]
    fn story_3673_unreadable_report_parent_is_unavailable_but_missing_parent_is_zero() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = tempfile::tempdir().unwrap();
        let repo = tmp.path().join("repo");
        init_git_repo(&repo);
        let missing = load_line_comments(&repo, &repo.join(".aida/none/run.sarif"));
        assert!(missing.comments.is_empty() && missing.warning.is_none() && !missing.incomplete);
        let reviews = repo.join(".aida/reviews");
        std::fs::create_dir_all(&reviews).unwrap();
        let sarif = reviews.join("run.sarif");
        let row = serde_json::to_string(&sample_comment("lc-1", "hi")).unwrap();
        std::fs::write(reviews.join("run.sarif.line-comments.jsonl"), row + "\n").unwrap();
        assert_eq!(load_line_comments(&repo, &sarif).comments.len(), 1);
        std::fs::set_permissions(&reviews, std::fs::Permissions::from_mode(0o000)).unwrap();
        let denied = std::fs::read_dir(&reviews).is_err(); // false when run as root
        let lost = load_line_comments(&repo, &sarif);
        std::fs::set_permissions(&reviews, std::fs::Permissions::from_mode(0o755)).unwrap();
        if denied {
            assert!(lost.comments.is_empty() && lost.incomplete);
            assert!(lost.warning.unwrap().contains("could not be opened"));
        }
        let outside = tmp.path().join("outside");
        std::fs::create_dir_all(&outside).unwrap();
        std::os::unix::fs::symlink(&outside, repo.join(".aida/esc")).unwrap();
        let refused = load_line_comments(&repo, &repo.join(".aida/esc/run.sarif"));
        assert!(refused.comments.is_empty() && refused.warning.is_some());
    }

    // trace:STORY-b6b1278890774ef993d2ebc327862470-924 | ai:antigravity
    #[test]
    fn story_home924_move_dir_between_create_and_cleanup_refuses_without_external_mutation() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = tmp.path().join("repo");
        init_git_repo(&repo);
        let reviews = repo.join(".aida/reviews");
        let moved = tmp.path().join("moved-reviews");
        std::fs::create_dir_all(&reviews).unwrap();
        let sarif = reviews.join("run.sarif");
        std::fs::write(&sarif, "{}\n").unwrap();
        let sidecar = reviews.join("run.sarif.line-comments.jsonl");
        let orig = "{\"id\":\"lc-orig\",\"path\":\"src/app.rs\",\"side\":\"new\",\"line\":1,\"author\":\"A\",\"timestamp\":\"2026-12-07T00:00:00Z\",\"body\":\"keep\"}\n";
        std::fs::write(&sidecar, orig).unwrap();

        struct HookReset;
        impl Drop for HookReset {
            fn drop(&mut self) {
                crate::review_prepare::set_confined_step_hook(None);
            }
        }
        let _reset = HookReset;
        let (src, dst) = (reviews.clone(), moved.clone());
        let moved_once = std::rc::Rc::new(std::cell::Cell::new(false));
        let flag = std::rc::Rc::clone(&moved_once);
        crate::review_prepare::set_confined_step_hook(Some(Box::new(move |label: &str| {
            if label == "replace:created" && !flag.get() {
                std::fs::rename(&src, &dst).unwrap();
                flag.set(true);
            }
        })));

        let err = append_line_comment(
            &repo,
            &sarif,
            &sample_comment("lc-after-move", "must refuse"),
            Duration::from_millis(200),
        )
        .unwrap_err();
        assert!(matches!(err, LineCommentWriteError::Refused(_)), "{err}");
        assert!(moved_once.get(), "hook must have moved the folder");
        assert!(
            !reviews.exists(),
            "nothing may reappear inside the checkout"
        );
        assert_eq!(
            std::fs::read_to_string(moved.join("run.sarif.line-comments.jsonl")).unwrap(),
            orig,
            "moved sidecar must remain completely untouched"
        );
        let tmp_entries: Vec<_> = std::fs::read_dir(&moved)
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| e.file_name().to_string_lossy().ends_with(".tmp"))
            .collect();
        assert_eq!(
            tmp_entries.len(),
            1,
            "temp file cleanup must be skipped once the directory left the repository"
        );
    }
}
