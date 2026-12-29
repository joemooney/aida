// trace:ARCH-distributed-objectstore | ai:claude
//! Git-friendly object store for distributed AIDA.
//!
//! Stores requirements as individual YAML files in a sharded directory layout:
//! ```text
//! objects/
//!   FR/
//!     000/FR-001.yaml ... FR-1000.yaml
//!     001/FR-1001.yaml ... FR-2000.yaml
//!   BUG/
//!     000/BUG-001.yaml ...
//! ```
//!
//! Each file contains a single requirement serialized as YAML. The sharded
//! layout keeps directories under 1000 entries for filesystem performance
//! and git efficiency (58% faster incremental push vs flat layout — see
//! `docs/plans/2026-03-15-git-scaling-spike-results.md`).
//!
//! This module handles path computation and file I/O only. It does not
//! manage git operations (commit, push, pull) — those are the caller's
//! responsibility.

use anyhow::{Context, Result};
use std::path::{Path, PathBuf};
use uuid::Uuid;

use crate::models::Requirement;

fn emit_loader_warning(message: &str) {
    #[cfg(test)]
    if tests::bug_1673_capture_warning(message) {
        return;
    }
    eprintln!("{message}");
}

/// Maximum files per shard directory.
const SHARD_SIZE: u32 = 1000;

/// Canonicalize a user-supplied spec_id to ASCII uppercase. Spec IDs are
/// always written uppercase (FR-1, BUG-1-042) but we accept any case from
/// the CLI, hooks, and trace comments. trace:STORY-X | ai:claude
pub fn canonical_spec_id(spec_id: &str) -> String {
    spec_id.to_ascii_uppercase()
}

/// Compute the shard directory number for a given sequence number.
/// Shard 000 holds sequences 1-1000, shard 001 holds 1001-2000, etc.
fn shard_number(seq: u32) -> u32 {
    if seq == 0 {
        0
    } else {
        (seq - 1) / SHARD_SIZE
    }
}

/// Compute the file path for a requirement in the sharded layout.
///
/// Given spec_id "FR-042" and objects_root "/repo/objects":
///   → /repo/objects/FR/000/FR-042.yaml
///
/// Given spec_id "FR-7-1500" (distributed mode) and objects_root "/repo/objects":
///   → /repo/objects/FR/001/FR-7-1500.yaml
///
/// The shard is computed from the sequence number (last numeric component).
/// Input is canonicalized to uppercase so callers may pass user input verbatim.
pub fn object_path(objects_root: &Path, spec_id: &str) -> Result<PathBuf> {
    let spec_id = canonical_spec_id(spec_id);
    let (type_prefix, seq) = parse_spec_id(&spec_id)?;
    let shard = format!("{:03}", shard_number(seq));
    let filename = format!("{}.yaml", spec_id);
    Ok(objects_root.join(&type_prefix).join(&shard).join(&filename))
}

/// The repo-relative path for a requirement's YAML (under `objects/`).
/// Matches `object_path()` but produces a relative `String` suitable for
/// passing to `git add`. trace:BUG-1-040 | ai:claude
pub fn relative_object_path(spec_id: &str) -> Result<String> {
    let spec_id = canonical_spec_id(spec_id);
    let (type_prefix, seq) = parse_spec_id(&spec_id)?;
    let shard = format!("{:03}", shard_number(seq));
    Ok(format!(
        "objects/{}/{}/{}.yaml",
        type_prefix, shard, spec_id
    ))
}

/// The repo-relative path for a spec's published timing record
/// (STORY-1480, ADR-64 Option B): `timings/<TYPE>/<shard>/<ID>.json`,
/// sharded exactly like `objects/`. Deliberately NOT under `objects/` and
/// NOT `.yaml`: `list_objects`/`count_objects` load every `*.yaml` in an
/// objects shard dir as a requirement, so a sibling file there would be
/// parsed as a spec.
// trace:STORY-1480 | ai:claude
pub fn relative_timing_record_path(spec_id: &str) -> Result<String> {
    let spec_id = canonical_spec_id(spec_id);
    let (type_prefix, seq) = parse_spec_id(&spec_id)?;
    let shard = format!("{:03}", shard_number(seq));
    Ok(format!(
        "timings/{}/{}/{}.json",
        type_prefix, shard, spec_id
    ))
}

/// Whether a user-typed string is shaped like a spec_id at all
/// (`TYPE-SEQ` or `TYPE-NODE-SEQ`, e.g. `STORY-1` / `FR-7-042`).
///
/// BUG-599: distinguishes "the user typed something that can't possibly be a
/// spec id" (a typo / UUID-shaped string) from "a well-formed id that simply
/// doesn't resolve to any stored spec". The former deserves a friendly
/// format hint; the latter deserves the plain not-found message. Neither
/// should ever hit `parse_failure_hint` (which is for on-disk YAML that
/// actually failed to parse). trace:BUG-599 | ai:claude
pub fn valid_spec_id_format(spec_id: &str) -> bool {
    parse_spec_id(spec_id).is_ok()
}

/// Parse a spec_id into (type_prefix, sequence_number).
///
/// Handles both centralized and distributed formats:
/// - "FR-042" → ("FR", 42)
/// - "FR-7-042" → ("FR", 42)
/// - "FEAT-3-1500" → ("FEAT", 1500)
fn parse_spec_id(spec_id: &str) -> Result<(String, u32)> {
    let parts: Vec<&str> = spec_id.split('-').collect();
    if parts.len() < 2 {
        anyhow::bail!(
            "Invalid spec_id format: {} (expected TYPE-SEQ or TYPE-NODE-SEQ)",
            spec_id
        );
    }
    let type_prefix = parts[0].to_uppercase();
    if type_prefix.is_empty() || !type_prefix.chars().all(|c| c.is_ascii_alphabetic()) {
        anyhow::bail!(
            "Invalid spec_id format: {} (expected TYPE-SEQ or TYPE-NODE-SEQ)",
            spec_id
        );
    }
    if parts.len() > 2 && parts[1..parts.len() - 1].iter().any(|p| p.is_empty()) {
        anyhow::bail!(
            "Invalid spec_id format: {} (expected TYPE-SEQ or TYPE-NODE-SEQ)",
            spec_id
        );
    }
    let seq_part = parts.last().copied().unwrap_or_default();
    let seq: u32 = seq_part
        .parse()
        .with_context(|| format!("Invalid sequence in spec_id: {}", spec_id))?;
    Ok((type_prefix, seq))
}

/// Every stored object stem (spec_id as filed) that is numerically the same
/// ID as `spec_id` — `TASK-0042.yaml` for `TASK-42` — sorted. Reads only the
/// one shard directory the sequence maps to (shards are numeric, so every
/// padding of a number lives in the same directory); no YAML is parsed.
/// Empty for a malformed id or a missing shard.
// trace:BUG-B6B1278890774EF993D2EBC327862470-046 | ai:claude
pub fn numeric_twin_stems(objects_root: &Path, spec_id: &str) -> Result<Vec<String>> {
    let canonical = canonical_spec_id(spec_id.trim());
    let Ok((type_prefix, seq)) = parse_spec_id(&canonical) else {
        return Ok(Vec::new());
    };
    let dir = objects_root
        .join(&type_prefix)
        .join(format!("{:03}", shard_number(seq)));
    let entries = match std::fs::read_dir(&dir) {
        Ok(e) => e,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(e).with_context(|| format!("Failed to read {}", dir.display())),
    };
    let mut out = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().and_then(|e| e.to_str()) != Some("yaml") {
            continue;
        }
        let Some(stem) = path.file_stem().and_then(|s| s.to_str()) else {
            continue;
        };
        if crate::id_identity::same_id(stem, &canonical) {
            out.push(stem.to_string());
        }
    }
    out.sort();
    Ok(out)
}

/// Write a single requirement to the object store.
///
/// Creates parent directories as needed. Overwrites if the file already exists.
#[cfg(feature = "native")]
pub fn write_object(objects_root: &Path, req: &Requirement) -> Result<PathBuf> {
    #[cfg(unix)]
    crate::transport_policy::refuse_unsupported(objects_root)?;
    // trace:BUG-2017 | ai:codex
    #[cfg(all(unix, feature = "native"))]
    crate::allocation_authority::admit_object_file(objects_root, req)?;

    let spec_id = req
        .spec_id
        .as_ref()
        .context("Requirement has no spec_id — cannot write to object store")?;

    let path = object_path(objects_root, spec_id)?;

    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("Failed to create directory: {}", parent.display()))?;
    }

    let yaml = serde_yaml::to_string(req)
        .with_context(|| format!("Failed to serialize requirement {}", spec_id))?;

    // BUG-1673: stage + rename, so a concurrent whole-store load can never
    // read a half-written object (which it would report as a parse failure and
    // drop from that load). `list_objects` ignores the staging file because
    // `write_atomic` names it `<stem>.tmp.<pid>.<seq>`, whose extension is not
    // `yaml`. trace:BUG-1673 | ai:claude
    crate::write_atomic(&path, yaml.as_bytes())
        .with_context(|| format!("Failed to write {}", path.display()))?;

    #[cfg(all(test, feature = "native"))]
    if objects_root
        .parent()
        .is_some_and(crate::db::store_write_lock_held)
    {
        crate::db::cache_refresh::test_count("locked_object_write");
    }
    Ok(path)
}

/// Write a requirement to the object store only if the serialized YAML
/// differs from what's already on disk. Returns `true` when a write
/// occurred (file was new or content changed) and `false` when the existing
/// file is byte-identical and was left untouched.
///
/// Combined with sorted-collection serializers, this lets bulk save paths
/// avoid producing spurious git diffs for unchanged requirements.
/// trace:BUG-1-040 | ai:claude
#[cfg(feature = "native")]
pub fn write_object_if_changed(objects_root: &Path, req: &Requirement) -> Result<bool> {
    #[cfg(unix)]
    crate::transport_policy::refuse_unsupported(objects_root)?;
    // trace:BUG-2017 | ai:codex
    #[cfg(all(unix, feature = "native"))]
    crate::allocation_authority::admit_object_file(objects_root, req)?;

    let spec_id = req
        .spec_id
        .as_ref()
        .context("Requirement has no spec_id — cannot write to object store")?;

    let path = object_path(objects_root, spec_id)?;
    let yaml = serde_yaml::to_string(req)
        .with_context(|| format!("Failed to serialize requirement {}", spec_id))?;

    // Reader can race a concurrent git checkout of the orphan branch
    // (rename-based at the plumbing level); on Windows that surfaces as a
    // transient PermissionDenied/NotFound from `CreateFile`. Retry through
    // `read_atomic` so the "no-op when unchanged" optimization doesn't
    // spuriously rewrite an unchanged file. trace:TASK-346 | ai:claude
    if path.exists() {
        if let Ok(existing) = crate::read_atomic(&path) {
            if crate::scaffolding::generated_text_matches_exact(&existing, &yaml) {
                return Ok(false);
            }
        }
    }

    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("Failed to create directory: {}", parent.display()))?;
    }
    // Atomic for the same reason as `write_object`. trace:BUG-1673 | ai:claude
    crate::write_atomic(&path, yaml.as_bytes())
        .with_context(|| format!("Failed to write {}", path.display()))?;
    #[cfg(all(test, feature = "native"))]
    if objects_root
        .parent()
        .is_some_and(crate::db::store_write_lock_held)
    {
        crate::db::cache_refresh::test_count("locked_object_write");
    }
    Ok(true)
}

/// Read a single requirement from the object store by spec_id.
///
/// Routes through `read_atomic` so a concurrent git checkout of the orphan
/// branch (which is rename-based at the plumbing level) can't make this
/// fail with a transient Windows `ERROR_ACCESS_DENIED`/`ERROR_FILE_NOT_FOUND`
/// from `CreateFile`. trace:TASK-346 | ai:claude
#[cfg(feature = "native")]
pub fn read_object(objects_root: &Path, spec_id: &str) -> Result<Requirement> {
    let path = object_path(objects_root, spec_id)?;
    let yaml =
        crate::read_atomic(&path).with_context(|| format!("Failed to read {}", path.display()))?;
    let req: Requirement = serde_yaml::from_str(&yaml)
        .with_context(|| format!("Failed to parse {}", path.display()))?;
    Ok(req)
}

/// Read a single requirement from a specific file path.
///
/// Routes through `read_atomic` for the same reason as `read_object`:
/// concurrent rename-based writes from git plumbing on Windows.
/// trace:TASK-346 | ai:claude
#[cfg(feature = "native")]
pub fn read_object_from_path(path: &Path) -> Result<Requirement> {
    let yaml =
        crate::read_atomic(path).with_context(|| format!("Failed to read {}", path.display()))?;
    let req: Requirement = serde_yaml::from_str(&yaml)
        .with_context(|| format!("Failed to parse {}", path.display()))?;
    Ok(req)
}

/// Upper bound for one store file read by the regular readers: a larger
/// file is a refusal, not an unbounded read.
pub const STORE_FILE_READ_LIMIT: u64 = 64 * 1024 * 1024;

/// [`read_object_from_path`] through one no-follow, nonblocking open and a
/// regular-file check on that handle: a FIFO or a device is a refusal at
/// once, never a wait.
// trace:STORY-3181 | ai:claude
#[cfg(feature = "native")]
pub fn read_regular_object_from_path(path: &Path) -> Result<Requirement> {
    let yaml =
        crate::seat_clone_detect::read_regular_file_result_with_limit(path, STORE_FILE_READ_LIMIT)
            .with_context(|| format!("Failed to read {}", path.display()))?;
    serde_yaml::from_str(&yaml).with_context(|| format!("Failed to parse {}", path.display()))
}

/// Delete a requirement file from the object store.
/// Returns true if the file existed and was removed.
#[cfg(feature = "native")]
pub fn delete_object(objects_root: &Path, spec_id: &str) -> Result<bool> {
    #[cfg(unix)]
    crate::transport_policy::refuse_unsupported(objects_root)?;
    let path = object_path(objects_root, spec_id)?;
    if path.exists() {
        std::fs::remove_file(&path)
            .with_context(|| format!("Failed to delete {}", path.display()))?;
        Ok(true)
    } else {
        Ok(false)
    }
}

/// Check if a requirement file exists in the object store.
#[cfg(feature = "native")]
pub fn object_exists(objects_root: &Path, spec_id: &str) -> Result<bool> {
    let path = object_path(objects_root, spec_id)?;
    Ok(path.exists())
}

/// List all requirement files in the object store.
/// Returns (spec_id, path) pairs.
#[cfg(feature = "native")]
pub fn list_objects(objects_root: &Path) -> Result<Vec<(String, PathBuf)>> {
    list_objects_until(objects_root, None)
}

/// Reserve filenames even when their contents cannot be read or parsed.
// trace:BUG-3068 | ai:codex
#[cfg(feature = "native")]
pub fn taken_id_keys(
    objects_root: &Path,
) -> Result<std::collections::HashSet<crate::id_identity::IdKey>> {
    use crate::id_identity::IdKey;
    let mut taken = std::collections::HashSet::new();
    if let Err(err) = objects_root.symlink_metadata() {
        if err.kind() == std::io::ErrorKind::NotFound {
            return Ok(taken);
        }
        return Err(err.into());
    }
    for (name, path) in list_objects_strict(objects_root)? {
        taken.extend(IdKey::parse(&name));
        if let Ok(req) = read_regular_object_from_path(&path) {
            taken.extend(req.spec_id.as_deref().and_then(IdKey::parse));
            taken.extend(req.agreed_id.as_deref().and_then(IdKey::parse));
        }
    }
    Ok(taken)
}

/// Check the exact destination of a block allocation before a replace-capable write.
// trace:STORY-4648 | ai:codex
pub fn require_vacant_object(store: &Path, id: &str, title: &str) -> Result<()> {
    match object_path(&store.join("objects"), id)?.symlink_metadata() {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e.into()),
        Ok(_) => anyhow::bail!(
            "The file for {id} already exists, so nothing was filed and running the same command again takes the next number. {title:?}"
        ),
    }
}

/// Read-only inventory that can stop between directory entries. A partial
/// inventory supplies locators only, never evidence that an object is absent.
// trace:BUG-2466 | ai:codex
#[cfg(feature = "native")]
pub(crate) fn list_objects_until(
    objects_root: &Path,
    deadline: Option<std::time::Instant>,
) -> Result<Vec<(String, PathBuf)>> {
    #[cfg(test)]
    OBJECT_LIST_COUNT.with(|c| c.set(c.get() + 1));
    let mut results = Vec::new();

    if !objects_root.exists() {
        return Ok(results);
    }

    // Walk: objects_root / TYPE / SHARD / FILE.yaml
    for type_entry in std::fs::read_dir(objects_root)? {
        if deadline.is_some_and(|d| std::time::Instant::now() >= d) {
            return Ok(results);
        }
        let type_entry = type_entry?;
        if !type_entry.file_type()?.is_dir() {
            continue;
        }
        for shard_entry in std::fs::read_dir(type_entry.path())? {
            if deadline.is_some_and(|d| std::time::Instant::now() >= d) {
                return Ok(results);
            }
            let shard_entry = shard_entry?;
            if !shard_entry.file_type()?.is_dir() {
                continue;
            }
            for file_entry in std::fs::read_dir(shard_entry.path())? {
                if deadline.is_some_and(|d| std::time::Instant::now() >= d) {
                    return Ok(results);
                }
                let file_entry = file_entry?;
                let path = file_entry.path();
                if path.extension().and_then(|e| e.to_str()) == Some("yaml") {
                    if let Some(stem) = path.file_stem().and_then(|s| s.to_str()) {
                        results.push((stem.to_string(), path));
                    }
                }
            }
        }
    }

    Ok(results)
}

/// Enumerate a complete inventory for creation gates. Unlike `list_objects`,
/// missing storage is an error. Never use metadata predicates as absence proof.
// trace:BUG-1807 | ai:codex
#[cfg(feature = "native")]
pub fn list_objects_strict(objects_root: &Path) -> Result<Vec<(String, PathBuf)>> {
    let mut results = Vec::new();
    list_objects_strict_dir(objects_root, 0, &mut results)?;
    Ok(results)
}

#[cfg(feature = "native")]
fn list_objects_strict_dir(
    dir: &Path,
    depth: usize,
    results: &mut Vec<(String, PathBuf)>,
) -> Result<()> {
    // Consume the fallibly opened iterator itself; no preflight/exists gap.
    for entry in
        std::fs::read_dir(dir).with_context(|| format!("Cannot enumerate {}", dir.display()))?
    {
        let entry = entry.with_context(|| format!("Cannot read entry in {}", dir.display()))?;
        let path = entry.path();
        if depth < 2 {
            let kind = entry
                .file_type()
                .with_context(|| format!("Cannot inspect {}", path.display()))?;
            // Tolerant readers skip symlinked type/shard directories. A strict
            // inventory cannot silently omit their potentially hidden objects.
            anyhow::ensure!(
                !kind.is_symlink(),
                "Cannot enumerate symlink directory {}",
                path.display()
            );
            if kind.is_dir() {
                list_objects_strict_dir(&path, depth + 1, results)?;
            }
        } else if path.extension() == Some(std::ffi::OsStr::new("yaml")) {
            let stem = path
                .file_stem()
                .and_then(|s| s.to_str())
                .with_context(|| format!("Invalid object filename {}", path.display()))?;
            results.push((stem.to_owned(), path));
        }
    }
    Ok(())
}

/// Count requirement YAML files in the object store WITHOUT parsing them.
///
/// Walks `objects/TYPE/SHARD/*.yaml` and counts files — the same directory walk
/// as `list_objects`, but it never reads or deserializes a file. Used by
/// `aida cache status` to report "Store requirements: N" in O(files) directory
/// reads instead of YAML-parsing every object via a full `list_requirements`
/// load (BUG-664: that full load made `cache status` ~1s even when FRESH).
// trace:BUG-664
#[cfg(feature = "native")]
pub fn count_objects(objects_root: &Path) -> Result<usize> {
    if !objects_root.exists() {
        return Ok(0);
    }
    let mut count = 0usize;
    for type_entry in std::fs::read_dir(objects_root)? {
        let type_entry = type_entry?;
        if !type_entry.file_type()?.is_dir() {
            continue;
        }
        for shard_entry in std::fs::read_dir(type_entry.path())? {
            let shard_entry = shard_entry?;
            if !shard_entry.file_type()?.is_dir() {
                continue;
            }
            for file_entry in std::fs::read_dir(shard_entry.path())? {
                let file_entry = file_entry?;
                let path = file_entry.path();
                if path.extension().and_then(|e| e.to_str()) == Some("yaml") {
                    count += 1;
                }
            }
        }
    }
    Ok(count)
}

/// BUG-97 / TASK-223: shared recovery-hint suffix for any "failed to load /
/// failed to parse" surface. The first time a user sees a parse failure
/// they spend ~30 minutes diagnosing; the hint compresses that to seconds
/// by naming the most common cause (binary-version skew between the writer
/// and the reader) and the recovery steps.
///
/// Returns a multi-line string suitable for `Warning:` or `Error:` chains.
/// Callers typically combine it with the underlying parse error via
/// `anyhow::Context::with_context` or a manual `format!`.
///
/// The hint is intentionally generic about WHICH variant is unknown or
/// which field is missing — that information is already in the serde
/// error chain attached by `read_object`'s `with_context`. The hint
/// supplies the diagnostic + recovery narrative the serde error lacks.
pub fn parse_failure_hint(path: Option<&Path>) -> String {
    let mut hint = String::new();
    if let Some(p) = path {
        hint.push_str(&format!("  File: {}\n", p.display()));
    }
    hint.push_str(
        "  Likely cause: binary version mismatch — the file may have been written by a newer\n  \
                aida than the one reading it (a new enum variant, a renamed field, etc.).\n",
    );
    hint.push_str(
        "  Check:     `aida --version`  (and compare to the worktree that wrote the file)\n",
    );
    hint.push_str("  Recovery:  rebuild aida from a branch with the missing variant, then\n");
    hint.push_str("             `aida cache rebuild` to refresh the read projection.\n");
    hint.push_str("             `aida dev activate` (TASK-221) prefers a SHA-matching binary —\n");
    hint.push_str("             run it after rebuild to flip to the freshly-built binary.");
    hint
}

/// Load all requirements from the object store into a Vec.
#[cfg(feature = "native")]
pub fn load_all_objects(objects_root: &Path) -> Result<Vec<Requirement>> {
    Ok(load_all_objects_with_fingerprints(objects_root)?.0)
}

/// Fingerprint of an object file's text, for load-snapshot compare-and-swap.
/// Runtime-only (never persisted), so the hasher need not be stable across
/// builds.
// trace:BUG-1612 | ai:claude
///
/// Line endings are normalized first (a CRLF checkout of an object is the
/// same content), matching `write_object_if_changed`'s comparison.
pub fn content_fingerprint(text: &str) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    if text.contains('\r') {
        text.replace("\r\n", "\n").hash(&mut h);
    } else {
        text.hash(&mut h);
    }
    h.finish()
}

/// Read an object's raw text by spec_id; `Ok(None)` when the file is absent.
// trace:BUG-1612 | ai:claude
#[cfg(feature = "native")]
pub fn read_object_text(objects_root: &Path, spec_id: &str) -> Result<Option<String>> {
    let path = object_path(objects_root, spec_id)?;
    if !path.exists() {
        return Ok(None);
    }
    crate::read_atomic(&path)
        .map(Some)
        .with_context(|| format!("Failed to read {}", path.display()))
}

/// Operator-facing note for an object that `list_objects` reported and that
/// was gone by the time the loader read it, twice. Deliberately NOT
/// `parse_failure_hint`: that hint's binary-version-skew narrative
/// misdiagnoses a plain deletion and sends the reader chasing a rebuild.
// trace:BUG-1673 | ai:claude
// trace:BUG-1673 | ai:codex
pub fn removed_while_loading_note(spec_id: &str) -> String {
    format!(
        "Warning: {} was removed while loading; skipped (no fingerprint recorded, \
         so a later whole-store save leaves it alone)",
        spec_id
    )
}

/// Delay before the single retry of a listed object whose read or parse
/// failed. `git checkout` / `git pull` replaces an object file in place
/// (delete + create, and the create is not atomic), so the window in which
/// the file is absent or half-written is sub-millisecond; this is orders of
/// magnitude more than needed while staying invisible in a whole-store load.
// trace:BUG-1673 | ai:claude
#[cfg(feature = "native")]
const LISTED_OBJECT_RETRY_DELAY: std::time::Duration = std::time::Duration::from_millis(25);

/// Outcome of one attempt at reading an object file that `list_objects`
/// reported. Keeps the three cases apart because they want different
/// snapshot bookkeeping and different operator messages.
// trace:BUG-1673 | ai:claude
#[cfg(feature = "native")]
enum ListedObject {
    /// Read and deserialized.
    Loaded {
        text: String,
        /// Boxed: a bare `Requirement` would make this variant dominate the
        /// enum's size for every read.
        req: Box<Requirement>,
    },
    /// Read, but the YAML did not deserialize. The text is carried out so the
    /// load snapshot can still fingerprint it — BUG-1612 relies on an
    /// unparseable object being recorded, so a whole-store save recognizes it
    /// as one this load saw and preserves it instead of deleting it.
    Unparseable { text: String, error: anyhow::Error },
    /// The file could not be read at all. `missing` separates "the file is
    /// gone" (a concurrent delete or checkout) from a real I/O failure.
    Unreadable { error: anyhow::Error, missing: bool },
}

/// The text of an object file and what it parsed to.
// trace:BUG-2936 | ai:claude
type Known = (String, Requirement);
type Parsed = std::collections::HashMap<PathBuf, Known>;

#[cfg(feature = "native")]
thread_local! {
    /// Per objects root; `None` outside a [`ParseScope`].
    // trace:BUG-2936 | ai:claude
    static PARSED: std::cell::RefCell<Option<std::collections::HashMap<PathBuf, Parsed>>> =
        const { std::cell::RefCell::new(None) };
}

/// While held, whole-store loads on this thread parse an object file again
/// only when its text changed. Every load still lists the directory and reads
/// every file; only the whole text just read decides, never a hash, size,
/// file time or commit. Only the outermost scope owns the memory, so a nested
/// one neither clears nor prolongs it.
// trace:BUG-2936 | ai:claude
#[cfg(feature = "native")]
#[must_use = "the memory ends as soon as the scope is dropped"]
pub struct ParseScope {
    owner: bool,
    _not_send: std::marker::PhantomData<*const ()>,
}

#[cfg(feature = "native")]
impl ParseScope {
    pub fn enter() -> Self {
        let owner = !Self::active();
        if owner {
            PARSED.set(Some(Default::default()));
        }
        Self {
            owner,
            _not_send: std::marker::PhantomData,
        }
    }

    /// Whether this thread is inside a scope.
    pub fn active() -> bool {
        PARSED.with_borrow(Option::is_some)
    }
}

#[cfg(feature = "native")]
impl Drop for ParseScope {
    fn drop(&mut self) {
        if self.owner {
            PARSED.set(None);
        }
    }
}

/// One read + parse attempt for a listed object; `known` is what this path
/// held at the last load of a [`ParseScope`]. Never warns; the caller
/// decides, after the retry, which outcome is worth reporting.
// trace:BUG-1673 trace:BUG-2936 | ai:claude
#[cfg(feature = "native")]
fn read_listed_object(path: &Path, known: Option<Known>) -> ListedObject {
    match crate::read_atomic(path) {
        Err(e) => {
            let missing = e.kind() == std::io::ErrorKind::NotFound;
            ListedObject::Unreadable {
                error: anyhow::Error::new(e).context(format!("Failed to read {}", path.display())),
                missing,
            }
        }
        Ok(text) => match parse_unless_known(&text, known) {
            Ok(req) => ListedObject::Loaded {
                text,
                req: Box::new(req),
            },
            Err(e) => ListedObject::Unparseable {
                error: anyhow::Error::new(e).context(format!("Failed to parse {}", path.display())),
                text,
            },
        },
    }
}

// trace:BUG-2936 | ai:claude
#[cfg(feature = "native")]
fn parse_unless_known(text: &str, known: Option<Known>) -> serde_yaml::Result<Requirement> {
    #[cfg(test)]
    OBJECT_READS.set(OBJECT_READS.get() + 1);
    if let Some((_, req)) = known.filter(|(old, _)| old == text) {
        return Ok(req);
    }
    #[cfg(test)]
    OBJECT_PARSES.set(OBJECT_PARSES.get() + 1);
    serde_yaml::from_str(text)
}

/// Load all requirements, and also return the load snapshot: every listed
/// object file (including ones that failed to parse) with a fingerprint of
/// its text. A whole-store save uses it to tell which absent objects the
/// caller removed and which specs changed on disk since the load.
// trace:BUG-1612 | ai:claude
#[cfg(feature = "native")]
pub fn load_all_objects_with_fingerprints(
    objects_root: &Path,
) -> Result<(Vec<Requirement>, std::collections::BTreeMap<String, u64>)> {
    let (requirements, fingerprints, _) = load_with_skips(objects_root)?;
    Ok((requirements, fingerprints))
}

// trace:BUG-3063 | ai:codex
#[cfg(feature = "native")]
pub(crate) fn load_with_skips(
    objects_root: &Path,
) -> Result<(
    Vec<Requirement>,
    std::collections::BTreeMap<String, u64>,
    Vec<String>,
)> {
    let files = list_objects(objects_root)?;
    let mut skipped = Vec::new();
    let mut fingerprints = std::collections::BTreeMap::new();
    let mut requirements = Vec::with_capacity(files.len());
    // Entries move from `known` to `kept` as their file is read again, so one
    // that is gone or does not parse is forgotten. trace:BUG-2936 | ai:claude
    let known = PARSED.with_borrow_mut(|p| Some(p.as_mut()?.remove(objects_root)));
    let mut kept = known.is_some().then(Parsed::new);
    let mut known = known.flatten().unwrap_or_default();

    for (spec_id, path) in &files {
        let retry_path;
        let mut read_from = path;
        let mut read_attempt = |_attempt: u32| {
            #[cfg(test)]
            tests::bug_1673_before_object_read(spec_id, path, _attempt);
            read_listed_object(path, known.remove(path))
        };

        // BUG-1673: `git checkout` / `git pull` replaces an object file by
        // delete + create, so a load racing one can find a listed object
        // absent or half-written even though the spec is present before and
        // after. `read_atomic` returns `NotFound` (and a truncated file
        // returns a parse error) immediately on Unix — BUG-1660 keeps it
        // zero-wait there on purpose — so the wait belongs here: one short
        // retry of THIS object, never a blanket delay. The acceptance requires
        // refreshing the listing after the delay, then retrying the listed
        // path for this spec id (falling back to the original path if it has
        // disappeared from the refreshed listing).
        // trace:BUG-1673 | ai:claude
        let mut outcome = read_attempt(0);
        if matches!(outcome, ListedObject::Unparseable { .. })
            || matches!(outcome, ListedObject::Unreadable { missing: true, .. })
        {
            // Tests drive the race synchronously through the fixture hook;
            // avoid wall-clock delay there. Production waits briefly before
            // refreshing the listing and selecting this object's current path.
            #[cfg(not(test))]
            std::thread::sleep(LISTED_OBJECT_RETRY_DELAY);
            #[cfg(test)]
            let _ = LISTED_OBJECT_RETRY_DELAY;

            // trace:BUG-1673 | ai:codex
            retry_path = list_objects(objects_root)
                .ok()
                .and_then(|listed| {
                    listed
                        .into_iter()
                        .find(|(listed_id, _)| listed_id == spec_id)
                        .map(|(_, listed_path)| listed_path)
                })
                .unwrap_or_else(|| path.clone());
            outcome = {
                #[cfg(test)]
                tests::bug_1673_before_object_read(spec_id, &retry_path, 1);
                read_listed_object(&retry_path, known.remove(&retry_path))
            };
            read_from = &retry_path;
        }

        match outcome {
            ListedObject::Loaded { text, req } => {
                fingerprints.insert(spec_id.clone(), content_fingerprint(&text));
                if let Some(kept) = &mut kept {
                    kept.insert(read_from.clone(), (text, (*req).clone()));
                }
                requirements.push(*req);
            }
            ListedObject::Unparseable { text, error } => {
                skipped.extend(store_relative(objects_root, read_from));
                // BUG-1612: record the fingerprint even though the parse
                // failed, so a whole-store save treats this object as one the
                // load saw and preserves it rather than deleting work a newer
                // binary wrote. trace:BUG-1612 | ai:claude
                fingerprints.insert(spec_id.clone(), content_fingerprint(&text));
                // BUG-97 / TASK-223: enrich the warning with the recovery
                // hint so users see actionable next steps the first time
                // a parse failure happens, not just "this thing broke."
                // trace:BUG-97 TASK-223 | ai:claude
                emit_loader_warning(&format!(
                    "Warning: failed to load {} (parse error)",
                    spec_id
                ));
                emit_loader_warning(&format!("  Detail: {}", error));
                emit_loader_warning(&parse_failure_hint(Some(path)));
            }
            ListedObject::Unreadable { error, missing } => {
                if missing {
                    // Listed, then genuinely removed. No fingerprint is
                    // recorded, so `save_reporting` classifies the spec
                    // `kept_unloaded` and never deletes it.
                    // trace:BUG-1673 | ai:claude
                    emit_loader_warning(&removed_while_loading_note(spec_id));
                } else {
                    skipped.extend(store_relative(objects_root, read_from));
                    emit_loader_warning(&format!(
                        "Warning: failed to load {} (read error)",
                        spec_id
                    ));
                    emit_loader_warning(&format!("  Detail: {}", error));
                    emit_loader_warning(&parse_failure_hint(Some(path)));
                }
            }
        }
    }

    if let Some(kept) = kept {
        PARSED.with_borrow_mut(|p| p.as_mut()?.insert(objects_root.to_owned(), kept));
    }
    Ok((requirements, fingerprints, skipped))
}

// trace:BUG-3063 | ai:claude
#[cfg(feature = "native")]
fn store_relative(objects_root: &Path, path: &Path) -> Option<String> {
    Some(path.strip_prefix(objects_root).ok()?.to_str()?.to_owned())
}

/// Ceiling for probing a skipped file; the largest spec file seen is ~0.7 MB.
// trace:BUG-3063 | ai:claude
#[cfg(feature = "native")]
const SKIPPED_PROBE_LIMIT: u64 = 16 << 20;

/// Whether a skipped file, recorded relative to `objects/`, is gone or now
/// parses. One bounded no-follow nonblocking open; anything else (a FIFO, a
/// link, an oversized or damaged file, a bad entry) is still skipped.
// trace:BUG-3063 | ai:claude
#[cfg(feature = "native")]
pub(crate) fn skipped_changed(root: &Path, relative: &str) -> bool {
    let relative = Path::new(relative);
    let plain = relative
        .components()
        .all(|c| matches!(c, std::path::Component::Normal(_)));
    if relative.as_os_str().is_empty() || !plain {
        return false;
    }
    let path = root.join(relative);
    match crate::seat_clone_detect::read_regular_file_result_with_limit(&path, SKIPPED_PROBE_LIMIT)
    {
        Err(e) => e.kind() == std::io::ErrorKind::NotFound,
        Ok(text) => serde_yaml::from_str::<Requirement>(&text).is_ok(),
    }
}

// trace:BUG-2936 | ai:claude — files the loader read and parsed on this thread.
#[cfg(test)]
thread_local! {
    pub(crate) static OBJECT_READS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    static OBJECT_PARSES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

// BUG-1612: test-only probe counting whole-store directory listings on this
// thread (every full load, by-uuid scan and whole-store save lists objects
// first), so tests can prove a per-spec write path never walks the store.
// trace:BUG-1612 | ai:claude
#[cfg(test)]
thread_local! {
    pub(crate) static OBJECT_LIST_COUNT: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// Every object whose native `spec_id` or `agreed_id` is `id`
/// (case-insensitive), scanning until `deadline`. Returns the matches and
/// whether the scan covered every object: `false` means the deadline cut it
/// short and an object it never reached may also answer to `id`. Only files
/// whose text mentions `id` are parsed, so a miss costs one read per file.
/// A file that cannot be read or parsed is skipped, like the agreed-id scan
/// in `GitBackend::get_requirement_by_spec_id`.
// trace:TASK-b6b1278890774ef993d2ebc327862470-029 | ai:claude
#[cfg(feature = "native")]
pub fn scan_id_matches_until(
    objects_root: &Path,
    id: &str,
    deadline: std::time::Instant,
) -> Result<(Vec<Requirement>, bool)> {
    let needle = canonical_spec_id(id.trim());
    let mut matches = Vec::new();
    for (_name, path) in list_objects(objects_root)? {
        if std::time::Instant::now() >= deadline {
            return Ok((matches, false));
        }
        let Ok(text) = crate::read_atomic(&path) else {
            continue;
        };
        // trace:BUG-B6B1278890774EF993D2EBC327862470-046 | ai:claude — the
        // cheap text pre-filter matches the numeric tail so padded twins pass.
        let tail = crate::id_identity::IdKey::parse(&needle)
            .map(|k| k.seq)
            .unwrap_or_else(|| needle.clone());
        if !text.to_ascii_uppercase().contains(&tail) {
            continue;
        }
        let Ok(req) = serde_yaml::from_str::<Requirement>(&text) else {
            continue;
        };
        let answers = |s: &Option<String>| {
            s.as_deref()
                .is_some_and(|s| crate::id_identity::same_id(s, &needle))
        };
        if answers(&req.spec_id) || answers(&req.agreed_id) {
            matches.push(req);
        }
    }
    Ok((matches, true))
}

// BUG-1606: test-only probe counting `find_by_uuid` calls on this thread. The
// by-uuid lookup parses every object until it finds a match, so tests use this
// to prove a hot path never falls back to it.
// trace:BUG-1606 | ai:claude
#[cfg(test)]
thread_local! {
    pub(crate) static FULL_SCAN_COUNT: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// Look up a requirement by UUID across all object files.
/// This is O(n) — for frequent lookups, use the SQLite read model instead.
#[cfg(feature = "native")]
pub fn find_by_uuid(objects_root: &Path, uuid: &Uuid) -> Result<Option<Requirement>> {
    #[cfg(test)]
    FULL_SCAN_COUNT.with(|c| c.set(c.get() + 1));
    let files = list_objects(objects_root)?;
    for (_spec_id, path) in &files {
        if let Ok(req) = read_object_from_path(path) {
            if req.id == *uuid {
                return Ok(Some(req));
            }
        }
    }
    Ok(None)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(feature = "native")]
    #[test]
    fn bug_3068_taken_keys_include_all_three_sources() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("objects");
        assert!(taken_id_keys(&root).unwrap().is_empty());
        let mut req = Requirement::new("old".into(), String::new());
        req.spec_id = Some("STORY-b6b1278890774ef993d2ebc327862470-7".into());
        req.agreed_id = Some("task-0042".into());
        let path = object_path(&root, "TASK-1").unwrap();
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, serde_yaml::to_string(&req).unwrap()).unwrap();
        std::fs::write(path.with_file_name("TASK-2.yaml"), b"[").unwrap();
        let keys = taken_id_keys(&root).unwrap();
        assert_eq!(keys.len(), 4);
        for id in [
            "TASK-1",
            "TASK-2",
            "TASK-42",
            req.spec_id.as_deref().unwrap(),
        ] {
            assert!(keys.contains(&crate::id_identity::IdKey::parse(id).unwrap()));
        }
        assert!(taken_id_keys(&path).is_err());
    }

    /// A FIFO where a store file should be: both regular readers refuse it at
    /// once, naming the path and the reason, instead of blocking.
    // trace:STORY-3181 | ai:claude
    #[cfg(all(unix, feature = "native"))]
    #[test]
    fn story_3181_regular_readers_refuse_a_fifo_within_the_watchdog() {
        let dir = tempfile::tempdir().unwrap();
        let (object, metadata) = (
            dir.path().join("STORY-1.yaml"),
            dir.path().join("metadata.yaml"),
        );
        for fifo in [&object, &metadata] {
            let name = std::ffi::CString::new(fifo.as_os_str().as_encoded_bytes()).unwrap();
            // SAFETY: a NUL-terminated path inside this test's own folder.
            assert_eq!(unsafe { libc::mkfifo(name.as_ptr(), 0o600) }, 0);
        }
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let object = read_regular_object_from_path(&object).map(|_| ());
            let metadata = crate::GitBackend::read_regular_metadata_only(dir.path()).map(|_| ());
            tx.send([object, metadata].map(|r| format!("{:#}", r.unwrap_err())))
        });
        let errors = rx
            .recv_timeout(std::time::Duration::from_secs(5))
            .expect("a reader blocked");
        for (error, name) in errors.iter().zip(["STORY-1.yaml", "metadata.yaml"]) {
            assert!(
                error.contains(name) && error.contains("regular file"),
                "{error}"
            );
        }
    }

    #[test]
    fn test_shard_number() {
        assert_eq!(shard_number(1), 0);
        assert_eq!(shard_number(999), 0);
        assert_eq!(shard_number(1000), 0);
        assert_eq!(shard_number(1001), 1);
        assert_eq!(shard_number(2000), 1);
        assert_eq!(shard_number(2001), 2);
        assert_eq!(shard_number(100_000), 99);
    }

    // trace:STORY-1480 | ai:claude
    #[test]
    fn test_relative_timing_record_path_mirrors_object_sharding() {
        assert_eq!(
            relative_timing_record_path("story-1480").unwrap(),
            "timings/STORY/001/STORY-1480.json"
        );
        assert_eq!(
            relative_timing_record_path("FR-042").unwrap(),
            "timings/FR/000/FR-042.json"
        );
        assert!(relative_timing_record_path("not a spec").is_err());
    }

    #[test]
    fn test_parse_spec_id_centralized() {
        let (prefix, seq) = parse_spec_id("FR-042").unwrap();
        assert_eq!(prefix, "FR");
        assert_eq!(seq, 42);

        let (prefix, seq) = parse_spec_id("FEAT-1500").unwrap();
        assert_eq!(prefix, "FEAT");
        assert_eq!(seq, 1500);
    }

    #[test]
    fn test_parse_spec_id_distributed() {
        let (prefix, seq) = parse_spec_id("FR-7-042").unwrap();
        assert_eq!(prefix, "FR");
        assert_eq!(seq, 42);

        let (prefix, seq) = parse_spec_id("FEAT-3-1500").unwrap();
        assert_eq!(prefix, "FEAT");
        assert_eq!(seq, 1500);
    }

    #[test]
    fn test_parse_spec_id_invalid() {
        assert!(parse_spec_id("FR").is_err());
        assert!(parse_spec_id("FR-abc").is_err());
        assert!(parse_spec_id("FR-7-abc").is_err());
        assert!(parse_spec_id("A-B-C-D").is_err());
    }

    // BUG-599: the public format-validity predicate the CLI uses to tell a
    // typo'd / UUID-shaped argument from a well-formed-but-absent spec id.
    #[test]
    fn test_valid_spec_id_format() {
        assert!(valid_spec_id_format("STORY-1"));
        assert!(valid_spec_id_format("FR-7-42"));
        assert!(valid_spec_id_format("TASK-abc-127"));
        assert!(valid_spec_id_format("TASK-node-a-127"));
        assert!(valid_spec_id_format("story-1")); // case-insensitive
        assert!(!valid_spec_id_format("not-a-real-id"));
        assert!(!valid_spec_id_format("BADID"));
        assert!(!valid_spec_id_format("FR-abc"));
        assert!(!valid_spec_id_format(
            "019ee0ed-2e4d-7652-a71e-d521f071af27"
        ));
    }

    #[test]
    fn test_object_path_centralized() {
        let root = Path::new("/repo/objects");
        let path = object_path(root, "FR-042").unwrap();
        assert_eq!(path, PathBuf::from("/repo/objects/FR/000/FR-042.yaml"));

        let path = object_path(root, "FR-1500").unwrap();
        assert_eq!(path, PathBuf::from("/repo/objects/FR/001/FR-1500.yaml"));

        let path = object_path(root, "BUG-001").unwrap();
        assert_eq!(path, PathBuf::from("/repo/objects/BUG/000/BUG-001.yaml"));
    }

    #[test]
    fn test_object_path_distributed() {
        let root = Path::new("/repo/objects");
        let path = object_path(root, "FR-7-042").unwrap();
        assert_eq!(path, PathBuf::from("/repo/objects/FR/000/FR-7-042.yaml"));

        let path = object_path(root, "FEAT-3-1500").unwrap();
        assert_eq!(
            path,
            PathBuf::from("/repo/objects/FEAT/001/FEAT-3-1500.yaml")
        );

        let path = object_path(root, "TASK-node-a-127").unwrap();
        assert_eq!(
            path,
            PathBuf::from("/repo/objects/TASK/000/TASK-NODE-A-127.yaml")
        );
    }

    #[cfg(feature = "native")]
    #[test]
    fn test_write_read_roundtrip() {
        let dir = tempfile::tempdir().unwrap();
        let objects_root = dir.path().join("objects");

        let mut req = Requirement::new("Test Requirement".into(), "A test description".into());
        req.spec_id = Some("FR-042".into());
        req.owner = "joe".into();
        req.tags.insert("test".into());

        // Write
        let path = write_object(&objects_root, &req).unwrap();
        assert!(path.exists());
        assert_eq!(
            path,
            objects_root.join("FR").join("000").join("FR-042.yaml")
        );

        // Read back
        let loaded = read_object(&objects_root, "FR-042").unwrap();
        assert_eq!(loaded.id, req.id);
        assert_eq!(loaded.title, "Test Requirement");
        assert_eq!(loaded.spec_id, Some("FR-042".into()));
        assert_eq!(loaded.owner, "joe");
        assert!(loaded.tags.contains("test"));
    }

    /// STORY-639: the assignee field round-trips through the YAML object store,
    /// and an unassigned spec omits the key entirely (skip_serializing_if), so
    /// the on-disk shape is unchanged for pre-assignment specs.
    /// trace:STORY-639 | ai:claude
    #[cfg(feature = "native")]
    #[test]
    fn assignee_yaml_roundtrip_and_omitted_when_none() {
        let dir = tempfile::tempdir().unwrap();
        let objects_root = dir.path().join("objects");

        // Unassigned spec: the `assignee:` key must NOT appear in the YAML.
        let mut unassigned = Requirement::new("Unassigned".into(), "body".into());
        unassigned.spec_id = Some("TASK-700".into());
        let yaml = serde_yaml::to_string(&unassigned).expect("serialize");
        assert!(
            !yaml.contains("assignee"),
            "unassigned spec must omit the assignee key:\n{yaml}"
        );

        // Assigned spec: the field round-trips through write/read.
        let mut assigned = Requirement::new("Assigned".into(), "body".into());
        assigned.spec_id = Some("TASK-701".into());
        assigned.assignee = Some("alice".into());
        write_object(&objects_root, &assigned).unwrap();
        let loaded = read_object(&objects_root, "TASK-701").unwrap();
        assert_eq!(loaded.assignee.as_deref(), Some("alice"));
    }

    #[cfg(feature = "native")]
    #[test]
    fn unchanged_object_ignores_checkout_newlines_but_not_real_edits() {
        // Generated YAML is text; Windows checkout conversion must not create
        // a synthetic object-store write. trace:BUG-1555 | ai:codex
        let dir = tempfile::tempdir().unwrap();
        let objects_root = dir.path().join("objects");
        let mut req = Requirement::new("Stable".into(), "body".into());
        req.spec_id = Some("TASK-1555".into());
        let path = write_object(&objects_root, &req).unwrap();
        let lf = std::fs::read_to_string(&path).unwrap();
        std::fs::write(&path, lf.replace('\n', "\r\n")).unwrap();

        assert!(!write_object_if_changed(&objects_root, &req).unwrap());

        let canonical = std::fs::read_to_string(&path).unwrap();
        std::fs::write(&path, format!("{canonical}  ")).unwrap();
        assert!(
            write_object_if_changed(&objects_root, &req).unwrap(),
            "terminal whitespace violates the byte-stable external-writer contract"
        );

        req.title = "Actually changed".into();
        assert!(write_object_if_changed(&objects_root, &req).unwrap());
    }

    /// SPIKE-46 conformance gate: AIDA's on-disk YAML format must stay stable,
    /// because a drift in our serializer breaks every external tool's
    /// byte-identical writes (and makes `write_object_if_changed` see spurious
    /// diffs). This guards the four write-conformance properties from
    /// docs/internal/architecture/spike-46-store-interop/FINDINGS.md plus
    /// serialize→deserialize→serialize idempotence. If a struct/serde change
    /// alters the on-disk shape, this fails on purpose — update it deliberately
    /// and note the format change for downstream consumers. trace:SPIKE-46 | ai:claude
    #[test]
    fn requirement_yaml_holds_the_write_conformance_contract() {
        use crate::models::{Relationship, RelationshipType};

        let mut req = Requirement::new("Conformance fixture".into(), "body".into());
        req.spec_id = Some("TASK-999".into());
        // Insert tags + custom_fields OUT of order — the serializer must sort.
        req.tags.insert("tag-zebra".into());
        req.tags.insert("tag-alpha".into());
        req.tags.insert("tag-mango".into());
        req.custom_fields.insert("z_key".into(), "1".into());
        req.custom_fields.insert("a_key".into(), "2".into());
        // TASK-184: custom relationships serialize as standard mappings so
        // stock YAML loaders can consume canonical objects while AIDA retains
        // Custom identity. trace:TASK-184 | ai:codex
        req.relationships.push(Relationship {
            rel_type: RelationshipType::Custom("verifies-indirectly".into()),
            target_id: Uuid::now_v7(),
            created_at: Some(req.created_at),
            created_by: None,
        });
        // agreed_id stays None → must be omitted, not emitted as null.

        let yaml = serde_yaml::to_string(&req).expect("serialize");

        // 1. Sorted collections (yaml_helpers::serialize_sorted_*).
        let (a, m, z) = (
            yaml.find("tag-alpha").unwrap(),
            yaml.find("tag-mango").unwrap(),
            yaml.find("tag-zebra").unwrap(),
        );
        assert!(a < m && m < z, "tags must serialize sorted:\n{yaml}");
        assert!(
            yaml.find("a_key").unwrap() < yaml.find("z_key").unwrap(),
            "custom_fields keys must serialize sorted:\n{yaml}"
        );

        // 2. RelationshipType::Custom → standard mapping, never a local tag.
        assert!(
            yaml.contains("rel_type:\n    custom: verifies-indirectly"),
            "custom rel must serialize as a standard mapping:\n{yaml}"
        );
        assert!(
            !yaml.contains("!Custom"),
            "local tags are forbidden:\n{yaml}"
        );
        let _: serde_yaml::Value = serde_yaml::from_str(&yaml)
            .expect("canonical object must parse through a generic YAML value loader");

        // 3. Timestamps are RFC3339 Zulu strings (nanosecond-Z), never `+00:00`.
        let created_line = yaml
            .lines()
            .find(|l| l.starts_with("created_at:"))
            .expect("created_at present");
        assert!(
            created_line.trim_end().ends_with('Z'),
            "timestamps must be RFC3339 Zulu: {created_line}"
        );
        assert!(
            !yaml.contains("+00:00"),
            "no offset-form timestamps:\n{yaml}"
        );

        // 4. Optional None fields omitted, not emitted as null.
        assert!(
            !yaml.contains("agreed_id"),
            "None optional fields must be omitted:\n{yaml}"
        );

        // 5. Round-trip idempotence: deserialize → reserialize is byte-stable,
        // so an unchanged spec re-written by AIDA produces no diff.
        let req2: Requirement = serde_yaml::from_str(&yaml).expect("deserialize");
        let yaml2 = serde_yaml::to_string(&req2).expect("reserialize");
        assert_eq!(
            yaml, yaml2,
            "serialize→deserialize→serialize must be byte-stable"
        );
    }

    #[cfg(feature = "native")]
    #[test]
    fn test_write_read_distributed_id() {
        let dir = tempfile::tempdir().unwrap();
        let objects_root = dir.path().join("objects");

        let mut req = Requirement::new("Distributed Req".into(), "Node 7 created this".into());
        req.spec_id = Some("FR-7-048".into());

        write_object(&objects_root, &req).unwrap();
        let loaded = read_object(&objects_root, "FR-7-048").unwrap();
        assert_eq!(loaded.spec_id, Some("FR-7-048".into()));
    }

    #[cfg(feature = "native")]
    #[test]
    fn test_list_objects() {
        let dir = tempfile::tempdir().unwrap();
        let objects_root = dir.path().join("objects");

        let specs = ["FR-001", "FR-002", "BUG-001", "FEAT-001"];
        for spec in &specs {
            let mut req = Requirement::new(format!("Req {}", spec), "desc".into());
            req.spec_id = Some(spec.to_string());
            write_object(&objects_root, &req).unwrap();
        }

        let listed = list_objects(&objects_root).unwrap();
        assert_eq!(listed.len(), 4);

        let spec_ids: Vec<&str> = listed.iter().map(|(s, _)| s.as_str()).collect();
        for spec in &specs {
            assert!(spec_ids.contains(spec), "Missing {}", spec);
        }
    }

    // trace:BUG-1807 | ai:codex
    #[cfg(feature = "native")]
    #[test]
    fn strict_enumeration_missing_after_preliminary_open() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("objects");
        std::fs::create_dir(&root).unwrap();
        let preliminary = std::fs::read_dir(&root).unwrap();
        drop(preliminary);
        std::fs::remove_dir(&root).unwrap();
        let err = list_objects_strict(&root).unwrap_err();
        assert_eq!(
            err.downcast_ref::<std::io::Error>().unwrap().kind(),
            std::io::ErrorKind::NotFound
        );
        assert!(list_objects(&root).unwrap().is_empty());
    }

    // trace:BUG-1807 | ai:codex
    #[cfg(all(feature = "native", unix))]
    #[test]
    fn strict_enumeration_rejects_hidden_shard_and_invalid_filename() {
        use std::os::unix::{ffi::OsStringExt, fs::symlink};
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("objects");
        std::fs::create_dir_all(root.join("STORY")).unwrap();
        symlink(dir.path().join("missing"), root.join("STORY/000")).unwrap();
        assert!(list_objects_strict(&root)
            .unwrap_err()
            .to_string()
            .contains("symlink"));
        std::fs::remove_file(root.join("STORY/000")).unwrap();
        std::fs::create_dir(root.join("STORY/000")).unwrap();
        let name = std::ffi::OsString::from_vec(b"STORY-\xff.yaml".to_vec());
        std::fs::write(root.join("STORY/000").join(name), b"bad").unwrap();
        assert!(list_objects_strict(&root)
            .unwrap_err()
            .to_string()
            .contains("filename"));
    }

    // BUG-664: `count_objects` reports the same total as `list_objects` /
    // `load_all_objects` but never parses a YAML file — it backs the fast
    // `aida cache status` store count.
    #[cfg(feature = "native")]
    #[test]
    fn count_objects_matches_list_without_parse() {
        let dir = tempfile::tempdir().unwrap();
        let objects_root = dir.path().join("objects");

        // Empty / missing store counts zero.
        assert_eq!(count_objects(&objects_root).unwrap(), 0);

        let specs = ["FR-001", "FR-002", "BUG-001", "FEAT-001", "STORY-7-009"];
        for spec in &specs {
            let mut req = Requirement::new(format!("Req {}", spec), "desc".into());
            req.spec_id = Some(spec.to_string());
            write_object(&objects_root, &req).unwrap();
        }

        let count = count_objects(&objects_root).unwrap();
        assert_eq!(count, specs.len());
        assert_eq!(count, list_objects(&objects_root).unwrap().len());
        assert_eq!(count, load_all_objects(&objects_root).unwrap().len());

        // A stray non-yaml file in a shard dir must not be counted.
        let stray = objects_root.join("FR").join("000").join("notes.txt");
        std::fs::write(&stray, "ignore me").unwrap();
        assert_eq!(count_objects(&objects_root).unwrap(), specs.len());
    }

    #[cfg(feature = "native")]
    #[test]
    fn test_delete_object() {
        let dir = tempfile::tempdir().unwrap();
        let objects_root = dir.path().join("objects");

        let mut req = Requirement::new("To Delete".into(), "desc".into());
        req.spec_id = Some("FR-099".into());
        write_object(&objects_root, &req).unwrap();

        assert!(object_exists(&objects_root, "FR-099").unwrap());
        assert!(delete_object(&objects_root, "FR-099").unwrap());
        assert!(!object_exists(&objects_root, "FR-099").unwrap());
        assert!(!delete_object(&objects_root, "FR-099").unwrap()); // already gone
    }

    #[cfg(feature = "native")]
    #[test]
    fn test_find_by_uuid() {
        let dir = tempfile::tempdir().unwrap();
        let objects_root = dir.path().join("objects");

        let mut req = Requirement::new("Findable".into(), "desc".into());
        req.spec_id = Some("FR-001".into());
        let target_uuid = req.id;
        write_object(&objects_root, &req).unwrap();

        let mut req2 = Requirement::new("Other".into(), "desc".into());
        req2.spec_id = Some("FR-002".into());
        write_object(&objects_root, &req2).unwrap();

        let found = find_by_uuid(&objects_root, &target_uuid).unwrap();
        assert!(found.is_some());
        assert_eq!(found.unwrap().title, "Findable");

        let not_found = find_by_uuid(&objects_root, &Uuid::now_v7()).unwrap();
        assert!(not_found.is_none());
    }

    #[cfg(feature = "native")]
    #[test]
    fn test_shard_boundary() {
        let dir = tempfile::tempdir().unwrap();
        let objects_root = dir.path().join("objects");

        // Seq 1000 → shard 000, seq 1001 → shard 001
        let sep = std::path::MAIN_SEPARATOR;
        let mut req_a = Requirement::new("Shard boundary A".into(), "desc".into());
        req_a.spec_id = Some("FR-1000".into());
        let path_a = write_object(&objects_root, &req_a).unwrap();
        assert!(path_a.to_str().unwrap().contains(&format!("{sep}000{sep}")));

        let mut req_b = Requirement::new("Shard boundary B".into(), "desc".into());
        req_b.spec_id = Some("FR-1001".into());
        let path_b = write_object(&objects_root, &req_b).unwrap();
        assert!(path_b.to_str().unwrap().contains(&format!("{sep}001{sep}")));
    }

    // BUG-97 / TASK-223: parse_failure_hint formatter tests.

    #[test]
    fn parse_hint_with_path_names_the_file() {
        let p = Path::new("/store/objects/STORY/000/STORY-86.yaml");
        let h = parse_failure_hint(Some(p));
        assert!(h.contains("File: /store/objects/STORY/000/STORY-86.yaml"));
    }

    #[test]
    fn parse_hint_mentions_binary_version_mismatch() {
        let h = parse_failure_hint(None);
        assert!(h.contains("binary version mismatch"));
        assert!(h.contains("newer aida") || h.contains("new enum variant"));
    }

    #[test]
    fn parse_hint_mentions_aida_version_check() {
        let h = parse_failure_hint(None);
        assert!(h.contains("aida --version"));
    }

    #[test]
    fn parse_hint_mentions_dev_activate_for_rebuild_flow() {
        let h = parse_failure_hint(None);
        assert!(h.contains("aida dev activate") || h.contains("TASK-221"));
    }

    #[test]
    fn parse_hint_mentions_cache_rebuild() {
        let h = parse_failure_hint(None);
        assert!(h.contains("aida cache rebuild"));
    }

    #[test]
    fn parse_hint_path_optional() {
        let h = parse_failure_hint(None);
        // No "File:" line when no path provided — still useful content.
        assert!(!h.contains("File:"));
        assert!(h.contains("Recovery:"));
    }

    // ------------------------------------------------------------- BUG-1673
    // A whole-store load runs against a worktree that a `git checkout` /
    // `git pull` can be rewriting. git replaces a file in place (delete +
    // create), so between `list_objects` and the read of one object the file
    // can be absent or half-written even though the spec exists before and
    // after. `read_atomic` is deliberately zero-wait on Unix (BUG-1660), so
    // the loader itself retries the object once.

    #[cfg(feature = "native")]
    thread_local! {
        /// Test hook run immediately before each of the loader's read
        /// attempts for a listed object, with the attempt index (0 = the
        /// first read, 1 = the retry). Thread-local, so tests running in
        /// parallel never see each other's hook.
        // trace:BUG-1673 | ai:claude
        static BUG_1673_BEFORE_READ: std::cell::RefCell<Option<Box<dyn FnMut(&str, &Path, u32)>>> =
            const { std::cell::RefCell::new(None) };
        static BUG_1673_WARNING_SINK: std::cell::RefCell<Option<Box<dyn FnMut(&str)>>> =
            const { std::cell::RefCell::new(None) };
    }

    /// Called from `load_all_objects_with_fingerprints` under `cfg(test)`.
    // trace:BUG-1673 | ai:claude
    #[cfg(feature = "native")]
    pub(super) fn bug_1673_before_object_read(spec_id: &str, path: &Path, attempt: u32) {
        let hook = BUG_1673_BEFORE_READ.with(|h| h.borrow_mut().take());
        if let Some(mut f) = hook {
            f(spec_id, path, attempt);
            BUG_1673_BEFORE_READ.with(|h| {
                let mut slot = h.borrow_mut();
                if slot.is_none() {
                    *slot = Some(f);
                }
            });
        }
    }

    pub(super) fn bug_1673_capture_warning(message: &str) -> bool {
        BUG_1673_WARNING_SINK.with(|slot| {
            let mut slot = slot.borrow_mut();
            if let Some(sink) = slot.as_mut() {
                sink(message);
                true
            } else {
                false
            }
        })
    }

    /// Clears the thread-local warning sink on drop, so an assertion failure
    /// cannot leave it installed for the next test that runs on this thread.
    /// A manual clear at the end of the test would be skipped during unwinding.
    // trace:BUG-1673 | ai:claude
    struct Bug1673WarningSinkGuard;

    impl Drop for Bug1673WarningSinkGuard {
        fn drop(&mut self) {
            BUG_1673_WARNING_SINK.with(|slot| *slot.borrow_mut() = None);
        }
    }

    #[must_use = "the sink is uninstalled as soon as the guard is dropped"]
    fn bug_1673_install_warning_sink(sink: impl FnMut(&str) + 'static) -> Bug1673WarningSinkGuard {
        BUG_1673_WARNING_SINK.with(|slot| *slot.borrow_mut() = Some(Box::new(sink)));
        Bug1673WarningSinkGuard
    }

    /// A panic unwinding past the guard MUST leave the sink uninstalled.
    ///
    /// This is the assertion the RAII guard exists for, and it is deliberately
    /// non-vacuous: `bug_1673_capture_warning` returns whether a sink took the
    /// message, so if `Drop` stopped clearing the slot the post-unwind call would
    /// return `true` and the old sink would collect a second string. Both are
    /// asserted, so removing `impl Drop for Bug1673WarningSinkGuard` fails this
    /// test rather than silently passing it.
    ///
    /// Without this, a leaked sink outlives its test and captures warnings
    /// belonging to whatever runs next on the thread — the failure mode is a
    /// confusing pass somewhere else, not a failure here.
    // trace:BUG-1673 | ai:claude
    #[test]
    fn bug_1673_warning_sink_is_cleared_when_a_panic_unwinds_past_the_guard() {
        use std::cell::RefCell;
        use std::rc::Rc;

        let captured: Rc<RefCell<Vec<String>>> = Rc::new(RefCell::new(Vec::new()));
        let sink_log = Rc::clone(&captured);

        // The deliberate panic below would otherwise print a scary backtrace line
        // into an otherwise-passing run; silence it just for this scope.
        let previous_hook = std::panic::take_hook();
        std::panic::set_hook(Box::new(|_| {}));
        let unwound = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _guard =
                bug_1673_install_warning_sink(move |m| sink_log.borrow_mut().push(m.to_string()));
            assert!(
                bug_1673_capture_warning("captured while the sink is installed"),
                "precondition: the sink must be live inside the scope, or the test \
                 proves nothing about clearing it"
            );
            panic!("bug-1673: unwind past the warning-sink guard");
        }));
        std::panic::set_hook(previous_hook);

        assert!(
            unwound.is_err(),
            "the scope must actually panic, otherwise this exercises the normal \
             drop path and not the unwind path"
        );
        assert!(
            !bug_1673_capture_warning("emitted after the unwind"),
            "the guard must clear the sink while unwinding: a warning after the \
             panic was still captured, so the sink leaked"
        );
        assert_eq!(
            captured.borrow().as_slice(),
            ["captured while the sink is installed".to_string()],
            "the post-unwind warning must not have reached the old sink"
        );
    }

    /// Install a before-read hook; returns the call counter it increments.
    // trace:BUG-1673 | ai:claude
    #[cfg(feature = "native")]
    fn bug_1673_install_hook(
        mut f: impl FnMut(&str, &Path, u32) + 'static,
    ) -> std::rc::Rc<std::cell::Cell<usize>> {
        let calls = std::rc::Rc::new(std::cell::Cell::new(0usize));
        let counter = calls.clone();
        BUG_1673_BEFORE_READ.with(|h| {
            *h.borrow_mut() = Some(Box::new(move |spec_id, path, attempt| {
                counter.set(counter.get() + 1);
                f(spec_id, path, attempt);
            }));
        });
        calls
    }

    // trace:BUG-1673 | ai:claude
    #[cfg(feature = "native")]
    fn bug_1673_clear_hook() {
        BUG_1673_BEFORE_READ.with(|h| *h.borrow_mut() = None);
    }

    // trace:BUG-1673 | ai:claude
    #[cfg(feature = "native")]
    fn bug_1673_spec(spec_id: &str, title: &str) -> Requirement {
        let mut req = Requirement::new(title.into(), "desc".into());
        req.spec_id = Some(spec_id.into());
        req
    }

    // trace:BUG-1673 | ai:claude
    #[cfg(feature = "native")]
    fn bug_1673_titles(reqs: &[Requirement]) -> Vec<String> {
        let mut titles: Vec<String> = reqs.iter().map(|r| r.title.clone()).collect();
        titles.sort();
        titles
    }

    /// The bug: a spec whose object file is momentarily absent — a checkout
    /// has deleted it and is about to write it back — was warned about and
    /// dropped from that load. It must survive instead.
    // trace:BUG-1673 | ai:claude
    #[cfg(feature = "native")]
    #[test]
    fn bug_1673_loader_keeps_object_recreated_between_listing_and_reading() {
        let dir = tempfile::tempdir().unwrap();
        let objects_root = dir.path().join("objects");
        write_object(&objects_root, &bug_1673_spec("BUG-1", "untouched")).unwrap();
        write_object(&objects_root, &bug_1673_spec("BUG-2", "recreated")).unwrap();

        // Stand in for the checkout: delete the file before the first read,
        // write it back before the retry.
        let saved = std::fs::read_to_string(object_path(&objects_root, "BUG-2").unwrap()).unwrap();
        let calls = bug_1673_install_hook(move |spec_id, path, attempt| {
            if spec_id != "BUG-2" {
                return;
            }
            if attempt == 0 {
                std::fs::remove_file(path).unwrap();
            } else {
                std::fs::write(path, &saved).unwrap();
            }
        });

        let loaded = load_all_objects_with_fingerprints(&objects_root);
        bug_1673_clear_hook();
        let (reqs, fingerprints) = loaded.unwrap();

        assert_eq!(
            bug_1673_titles(&reqs),
            vec!["recreated".to_string(), "untouched".to_string()],
            "the recreated object must not be dropped from the load"
        );
        assert!(
            fingerprints.contains_key("BUG-2"),
            "the retried object belongs in the load snapshot, or a later \
             whole-store save cannot tell it was loaded"
        );
        assert_eq!(
            calls.get(),
            3,
            "one read for the untouched object, two for the recreated one"
        );
    }

    /// The other half of the same race: the checkout has created the file but
    /// not finished writing it, so the read succeeds and the parse fails.
    // trace:BUG-1673 | ai:claude
    #[cfg(feature = "native")]
    #[test]
    fn bug_1673_loader_keeps_half_written_object_after_retry() {
        let dir = tempfile::tempdir().unwrap();
        let objects_root = dir.path().join("objects");
        write_object(&objects_root, &bug_1673_spec("BUG-3", "half-written")).unwrap();

        let saved = std::fs::read_to_string(object_path(&objects_root, "BUG-3").unwrap()).unwrap();
        let truncated = saved[..saved.len() / 2].to_string();
        let restored = saved.clone();
        let calls = bug_1673_install_hook(move |_spec_id, path, attempt| {
            if attempt == 0 {
                std::fs::write(path, &truncated).unwrap();
            } else {
                std::fs::write(path, &restored).unwrap();
            }
        });

        let loaded = load_all_objects_with_fingerprints(&objects_root);
        bug_1673_clear_hook();
        let (reqs, fingerprints) = loaded.unwrap();

        assert_eq!(bug_1673_titles(&reqs), vec!["half-written".to_string()]);
        assert_eq!(
            fingerprints.get("BUG-3").copied(),
            Some(content_fingerprint(&saved)),
            "the snapshot fingerprints the text the retry actually read"
        );
        assert_eq!(calls.get(), 2, "exactly one retry");
    }

    /// An object that is really gone still gets omitted — the retry costs one
    /// short wait, not a hang — and it is reported as a removal, never with
    /// the parse-failure hint, whose binary-version narrative would
    /// misdiagnose it. No fingerprint is recorded, which is what makes a later
    /// whole-store save treat the spec as `kept_unloaded` (BUG-1612) instead
    /// of deleting it.
    // trace:BUG-1673 | ai:claude
    #[cfg(feature = "native")]
    #[test]
    fn bug_1673_loader_omits_object_deleted_for_good_without_parse_hint() {
        let warnings = std::rc::Rc::new(std::cell::RefCell::new(Vec::<String>::new()));
        let captured = warnings.clone();
        let _sink_guard =
            bug_1673_install_warning_sink(move |line| captured.borrow_mut().push(line.to_owned()));

        let dir = tempfile::tempdir().unwrap();
        let objects_root = dir.path().join("objects");
        write_object(&objects_root, &bug_1673_spec("BUG-4", "survivor")).unwrap();
        write_object(&objects_root, &bug_1673_spec("BUG-5", "doomed")).unwrap();

        let calls = bug_1673_install_hook(|spec_id, path, _attempt| {
            if spec_id == "BUG-5" && path.exists() {
                std::fs::remove_file(path).unwrap();
            }
        });

        let loaded = load_with_skips(&objects_root);
        bug_1673_clear_hook();
        let warnings = warnings.borrow().join("\n");
        assert!(
            warnings.contains("BUG-5 was removed while loading"),
            "missing spec-specific removal warning: {warnings}"
        );
        assert!(
            !warnings.contains("binary version mismatch"),
            "a deletion must not be reported with the parse-failure hint: {warnings}"
        );
        let (reqs, fingerprints, skipped) = loaded.unwrap();
        assert!(skipped.is_empty());

        assert_eq!(bug_1673_titles(&reqs), vec!["survivor".to_string()]);
        assert!(
            !fingerprints.contains_key("BUG-5"),
            "an omitted object must NOT be fingerprinted, or a whole-store \
             save would think the caller deleted it"
        );
        assert!(fingerprints.contains_key("BUG-4"));
        assert_eq!(
            calls.get(),
            3,
            "the doomed object is retried once, then given up on"
        );
    }

    /// The BUG-1612 contract survives the retry: an object that is
    /// unparseable on both attempts is still fingerprinted, so a whole-store
    /// save preserves rather than deletes it.
    // trace:BUG-1673 | ai:claude
    #[cfg(feature = "native")]
    #[test]
    fn bug_1673_loader_fingerprints_persistently_unparseable_object() {
        let dir = tempfile::tempdir().unwrap();
        let objects_root = dir.path().join("objects");
        write_object(&objects_root, &bug_1673_spec("BUG-6", "fine")).unwrap();

        let corrupt = "not: [a, valid, requirement\n";
        let path = objects_root.join("BUG").join("000").join("BUG-7.yaml");
        std::fs::write(&path, corrupt).unwrap();

        let (reqs, fingerprints) = load_all_objects_with_fingerprints(&objects_root).unwrap();

        assert_eq!(bug_1673_titles(&reqs), vec!["fine".to_string()]);
        assert_eq!(
            fingerprints.get("BUG-7").copied(),
            Some(content_fingerprint(corrupt)),
            "an unparseable object stays in the load snapshot"
        );
    }

    /// `write_object` stages and renames, so it leaves no `.tmp.` sibling and
    /// `list_objects` / `count_objects` never see one.
    // trace:BUG-1673 | ai:claude
    #[cfg(feature = "native")]
    #[test]
    fn bug_1673_write_object_is_atomic_and_leaves_no_temp_file() {
        let dir = tempfile::tempdir().unwrap();
        let objects_root = dir.path().join("objects");
        let path = write_object(&objects_root, &bug_1673_spec("BUG-8", "atomic")).unwrap();
        // A second write exercises the rename-over-existing path.
        assert!(
            write_object_if_changed(&objects_root, &bug_1673_spec("BUG-8", "atomic 2")).unwrap()
        );

        let shard = path.parent().unwrap();
        let strays: Vec<String> = std::fs::read_dir(shard)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .filter(|n| n.contains(".tmp."))
            .collect();
        assert!(strays.is_empty(), "staging files left behind: {strays:?}");
        assert_eq!(list_objects(&objects_root).unwrap().len(), 1);
        assert_eq!(count_objects(&objects_root).unwrap(), 1);
    }

    /// The fixture forces a write between synchronous reads and proves the
    /// loader's read follows that write without observing a torn object.
    // trace:BUG-1673 | ai:claude
    #[cfg(feature = "native")]
    #[test]
    fn bug_1673_concurrent_write_object_is_never_read_torn() {
        let dir = tempfile::tempdir().unwrap();
        let objects_root = dir.path().join("objects");
        write_object(&objects_root, &bug_1673_spec("BUG-9", "seed")).unwrap();

        let hook_root = objects_root.clone();
        let interleavings = std::rc::Rc::new(std::cell::Cell::new(0usize));
        let seen = interleavings.clone();
        let calls = bug_1673_install_hook(move |spec_id, _path, attempt| {
            if spec_id == "BUG-9" && attempt == 0 {
                assert_eq!(read_object(&hook_root, "BUG-9").unwrap().title, "seed");
                write_object(&hook_root, &bug_1673_spec("BUG-9", "written-between-reads")).unwrap();
                assert_eq!(
                    read_object(&hook_root, "BUG-9").unwrap().title,
                    "written-between-reads"
                );
                seen.set(seen.get() + 1);
            }
        });

        let loaded = load_all_objects_with_fingerprints(&objects_root).unwrap();
        bug_1673_clear_hook();
        assert_eq!(bug_1673_titles(&loaded.0), vec!["written-between-reads"]);
        assert_eq!(
            calls.get(),
            1,
            "the fixture ran immediately before the loader read"
        );
        assert_eq!(
            interleavings.get(),
            1,
            "the hook observed reads on both sides of its write"
        );
    }

    // ------------------------------------------------------------- BUG-2936
    /// Specs (sorted), fingerprints and warnings of one load.
    type Seen = (Vec<String>, String, Vec<String>);

    #[cfg(feature = "native")]
    fn bug_2936_load(root: &Path) -> Seen {
        let warnings = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
        let sink = warnings.clone();
        let _sink = bug_1673_install_warning_sink(move |m| sink.borrow_mut().push(m.to_owned()));
        let (reqs, fingerprints) = load_all_objects_with_fingerprints(root).unwrap();
        let yaml = |r: &Requirement| serde_yaml::to_string(r).unwrap();
        let mut reqs: Vec<String> = reqs.iter().map(yaml).collect();
        reqs.sort();
        (reqs, format!("{fingerprints:?}"), warnings.take())
    }

    /// A load in the caller's scope must equal an unscoped one (on another
    /// thread). Returns it with the number of files it read and parsed.
    #[cfg(feature = "native")]
    fn bug_2936_check(root: &Path) -> (Seen, (usize, usize)) {
        OBJECT_READS.set(0);
        OBJECT_PARSES.set(0);
        let seen = bug_2936_load(root);
        let other = root.to_owned();
        let plain = std::thread::spawn(move || bug_2936_load(&other));
        assert_eq!(seen, plain.join().unwrap(), "differs from an unscoped load");
        (seen, (OBJECT_READS.get(), OBJECT_PARSES.get()))
    }

    #[cfg(feature = "native")]
    fn bug_2936_store() -> (tempfile::TempDir, PathBuf, PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("objects");
        write_object(&root, &bug_1673_spec("BUG-1", "one")).unwrap();
        let two = write_object(&root, &bug_1673_spec("BUG-2", "two")).unwrap();
        (dir, root, two)
    }

    // trace:BUG-2936 | ai:claude
    #[cfg(feature = "native")]
    #[test]
    fn bug_2936_scope_parses_once_reads_always_and_sees_every_change() {
        let (_dir, root, two) = bug_2936_store();
        let _scope = ParseScope::enter();
        let count = |root: &Path| bug_2936_check(root).1;
        assert_eq!(count(&root), (2, 2));
        assert_eq!(count(&root), (2, 0), "read again, not parsed again");

        // Same length and same file time: only the text tells them apart.
        let text = std::fs::read_to_string(&two).unwrap();
        let time = std::fs::metadata(&two).unwrap().modified().unwrap();
        std::fs::write(&two, text.replace("title: two", "title: TWO")).unwrap();
        let file = std::fs::File::options().write(true).open(&two).unwrap();
        file.set_modified(time).unwrap();
        let meta = std::fs::metadata(&two).unwrap();
        assert!(meta.len() == text.len() as u64 && meta.modified().unwrap() == time);
        assert_eq!(count(&root), (2, 1), "the rewritten file is parsed");
        write_object(&root, &bug_1673_spec("BUG-3", "three")).unwrap();
        assert_eq!(count(&root), (3, 1), "an added file is parsed");

        // Broken: read, retried and warned about at every load, then repaired.
        let good = std::fs::read_to_string(&two).unwrap();
        std::fs::write(&two, "not: [a, requirement\n").unwrap();
        for _ in 0..2 {
            let ((reqs, _, warnings), counts) = bug_2936_check(&root);
            assert!(warnings[0].contains("BUG-2 (parse error)"), "{warnings:?}");
            assert_eq!((reqs.len(), counts), (2, (4, 2)));
        }
        std::fs::write(&two, &good).unwrap();
        assert_eq!(count(&root), (3, 1), "a failed parse drops the memory");
        std::fs::remove_file(&two).unwrap();
        assert_eq!(count(&root), (2, 0));
        std::fs::write(&two, &good).unwrap();
        assert_eq!(count(&root), (3, 1), "a removed file is forgotten");
    }

    // trace:BUG-2936 | ai:claude
    #[cfg(feature = "native")]
    #[test]
    fn bug_2936_scope_hands_out_copies_and_ends_with_the_outermost_guard() {
        let (_dir, root, _) = bug_2936_store();
        let parses = || bug_2936_check(&root).1 .1;
        assert_eq!((parses(), parses()), (2, 2), "no memory without a scope");
        let outer = ParseScope::enter();
        let mut reqs = load_all_objects(&root).unwrap();
        reqs[0].title = "changed by the caller".into();
        let nested = ParseScope::enter();
        assert_eq!(parses(), 0, "shared with the outer scope");
        drop(nested);
        assert_eq!(parses(), 0, "a nested scope does not clear the outer one");
        let nested = ParseScope::enter();
        drop(outer);
        assert_eq!(parses(), 2, "a nested scope does not prolong the outer one");
        drop(nested);
        let unwound = std::panic::catch_unwind(|| {
            let _scope = ParseScope::enter();
            load_all_objects(&root).unwrap();
            std::panic::resume_unwind(Box::new("end the scope by a panic"));
        });
        assert!(unwound.is_err() && !ParseScope::active());
        assert_eq!(parses(), 2, "nothing is remembered after the scope");
    }
}
