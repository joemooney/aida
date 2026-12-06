//! Explicit WORK lifecycle bootstrap; ordinary backend reads never invent identity.
// trace:BUG-2017 | ai:codex
use crate::dispenser::{DispenserState, IdMode};
use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

pub const BINDING_FILE: &str = "aida-work-node.toml";
pub const COUNTER_FILE: &str = "aida-work-dispenser.toml";
/// The counter's copy outside `.git`, in the clone root's `.aida/`.
// trace:BUG-2849 | ai:claude
pub const MIRROR_FILE: &str = "work-dispenser-mirror.toml";

/// Additive representation: legacy NodeConfig keeps its original meanings.
/// No host, user, email, friendly name or path can enter this serialization.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WorkBinding {
    pub version: u32,
    pub node_id: String,
}
impl WorkBinding {
    fn validate(&self) -> Result<()> {
        anyhow::ensure!(self.version == 1, "unsupported WORK binding version");
        anyhow::ensure!(
            self.node_id.len() == 32 && self.node_id.bytes().all(|b| b.is_ascii_hexdigit()),
            "invalid opaque WORK node"
        );
        uuid::Uuid::parse_str(&self.node_id)?;
        Ok(())
    }
}

/// Bounded handle read: links, pipes, foreign/shared writers and malformed state refuse.
fn read<T: serde::de::DeserializeOwned>(path: &Path) -> Result<Option<T>> {
    use std::os::unix::fs::OpenOptionsExt;
    match std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
    {
        Ok(f) => read_handle(f, path).map(Some),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(anyhow::Error::new(e).context(format!(
            "cannot open WORK allocation state {}",
            path.display()
        ))),
    }
}

/// Why `read_handle` refuses an allocation state file, with its repair.
// trace:BUG-b6b1278890774ef993d2ebc327862470-001 | ai:claude
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UnsafeState {
    pub problem: String,
    pub repair: String,
}

impl std::fmt::Display for UnsafeState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}; {}", self.problem, self.repair)
    }
}

/// Why `read_handle` would refuse this file, or `None` when it is safe.
/// Shared by the reader and `aida doctor`; repair commands quote the path.
// trace:BUG-b6b1278890774ef993d2ebc327862470-001 | ai:claude
pub fn unsafe_state(m: &std::fs::Metadata, path: &Path) -> Option<UnsafeState> {
    use std::os::unix::fs::MetadataExt;
    let p = path.display();
    let q = shell_quote(&path.to_string_lossy());
    let euid = unsafe { libc::geteuid() };
    let (problem, repair) = if !m.is_file() {
        (
            format!("{p} is not a regular file"),
            "explicit recovery required".to_string(),
        )
    } else if m.nlink() > 1 {
        (
            format!("{p} has {} hard links", m.nlink()),
            "replace it with a single-link copy".to_string(),
        )
    } else if m.uid() != euid {
        (
            format!(
                "{p} is owned by uid {}, not the current user (uid {euid})",
                m.uid()
            ),
            format!("run `chown {euid} {q}`"),
        )
    } else if m.mode() & 0o022 != 0 {
        (
            format!(
                "{p} is group- or other-writable (mode {:04o})",
                m.mode() & 0o7777
            ),
            format!("run `chmod go-w {q}`"),
        )
    } else if m.len() > 1024 * 1024 {
        (
            format!("{p} exceeds 1 MiB"),
            "explicit recovery required".to_string(),
        )
    } else {
        return None;
    };
    Some(UnsafeState { problem, repair })
}

/// Atomic replacement can unlink the inode between open and fstat. That
/// handle is still the complete snapshot that was at the path when it was
/// opened, so read it: a bounded reopen loop lost to a busy writer under
/// load. Writers and read-modify-write readers hold the dispense lock, so no
/// replacement races them. Hard links and every unsafe type still refuse.
// trace:BUG-2017 trace:BUG-b6b1278890774ef993d2ebc327862470-004 | ai:claude
fn read_handle<T: serde::de::DeserializeOwned>(mut f: std::fs::File, path: &Path) -> Result<T> {
    use std::io::Read;
    // trace:BUG-b6b1278890774ef993d2ebc327862470-001 | ai:claude
    if let Some(problem) = unsafe_state(&f.metadata()?, path) {
        bail!("unsafe WORK allocation state: {problem}");
    }
    let mut s = String::new();
    f.by_ref().take(1024 * 1024 + 1).read_to_string(&mut s)?;
    anyhow::ensure!(s.len() <= 1024 * 1024, "oversize WORK allocation state");
    Ok(toml::from_str(&s)?)
}

pub fn load(root: &Path) -> Result<Option<WorkBinding>> {
    let binding: Option<WorkBinding> =
        read(&crate::allocation_authority::common_dir(root)?.join(BINDING_FILE))?;
    if let Some(b) = &binding {
        b.validate()?;
    }
    Ok(binding)
}

pub fn counter_path(root: &Path) -> Result<PathBuf> {
    Ok(crate::allocation_authority::common_dir(root)?.join(COUNTER_FILE))
}

/// Check the original provider path before following any leaf link. Opaque
/// bound state is read by bounded O_NOFOLLOW/O_NONBLOCK handle on every read.
pub fn bound_counter_state(path: &Path) -> Result<Option<DispenserState>> {
    let parent = path.parent().context("invalid counter path")?;
    if !crate::allocation_authority::in_git_clone(parent)? {
        return Ok(None);
    }
    if crate::allocation_authority::resolve(parent)?.authoritative {
        return Ok(None);
    }
    let Some(binding) = load(parent)? else {
        return Ok(None);
    };
    let original = parent
        .canonicalize()?
        .join(path.file_name().context("invalid counter file")?);
    anyhow::ensure!(
        original == counter_path(parent)?,
        "alternate WORK counter path refused"
    );
    let state: DispenserState =
        read(&original)?.context("bound WORK counter missing; explicit recovery required")?;
    ensure_bound(&state, &binding.node_id, &original)?;
    Ok(Some(state))
}

/// Where `common`'s counter is mirrored: the clone root's `.aida/`, which
/// outlives `.git`. `None` for a bare or separate Git directory.
// trace:BUG-2849 | ai:claude
pub fn mirror_path(common: &Path) -> Option<PathBuf> {
    (common.file_name()? == ".git").then_some(())?;
    Some(common.parent()?.join(".aida").join(MIRROR_FILE))
}

/// Copy the bound counter's node and high-water outside `.git`, before the
/// counter itself is replaced, so the mirror is never behind it. A failed
/// copy warns and never fails the dispense. Each copy also keeps the file
/// excluded from Git: a mirror that reached a shared branch would hand this node
/// to every clone of it.
// trace:BUG-2849 | ai:claude
pub(crate) fn mirror_counter(counter: &Path, state: &DispenserState) {
    let Some(common) = counter.parent() else {
        return;
    };
    let Some(mirror) = mirror_path(common) else {
        return;
    };
    if counter.file_name().is_none_or(|n| n != COUNTER_FILE) || state.sequences.is_empty() {
        return;
    }
    let write = || -> Result<()> {
        std::fs::create_dir_all(mirror.parent().context("invalid mirror path")?)?;
        let exclude = common.join("info/exclude");
        let line = format!("/.aida/{MIRROR_FILE}");
        let text = std::fs::read_to_string(&exclude).unwrap_or_default();
        if !text.lines().any(|l| l.trim() == line) {
            std::fs::create_dir_all(common.join("info"))?;
            let sep = if text.is_empty() || text.ends_with('\n') {
                ""
            } else {
                "\n"
            };
            std::fs::write(&exclude, format!("{text}{sep}{line}\n"))?;
        }
        crate::write_atomic_mode(
            &mirror,
            toml::to_string_pretty(state)?,
            crate::OWNER_WRITABLE_MODE,
        )?;
        Ok(())
    };
    if let Err(e) = write() {
        eprintln!(
            "warning: cannot mirror the ID counter to {}: {e:#}",
            mirror.display()
        );
    }
}

/// The counter a clone that lost its own should resume: the mirror's node,
/// with each type raised to the highest number that node has filed in the
/// store. `None` without a mirror, or when Git tracks it (it arrived with a
/// clone, so it is another clone's). With `bound`, the mirror must name that
/// node. A mirror with no high-water at all refuses: never infer zero.
// trace:BUG-2849 | ai:claude
fn recover(root: &Path, common: &Path, bound: Option<&str>) -> Result<Option<DispenserState>> {
    let Some(mirror) = mirror_path(common) else {
        return Ok(None);
    };
    let Some(mut state) = read::<DispenserState>(&mirror)? else {
        return Ok(None);
    };
    let IdMode::Distributed { node_id } = state.mode.clone() else {
        bail!("invalid WORK counter mirror mode in {}", mirror.display());
    };
    WorkBinding {
        version: 1,
        node_id: node_id.clone(),
    }
    .validate()?;
    if let Some(bound) = bound {
        ensure_bound(&state, bound, &mirror)?;
    }
    let clone_root = common.parent().context("invalid clone root")?;
    let tracked = crate::git_ops::host_fetch_git_command(clone_root)
        .args(["ls-files", "--error-unmatch", "--"])
        .arg(&mirror)
        .output()?;
    match tracked.status.code() {
        Some(0) => return Ok(None),
        Some(1) => {}
        _ => bail!(
            "cannot tell whether Git tracks {}: {}",
            mirror.display(),
            String::from_utf8_lossy(&tracked.stderr).trim()
        ),
    }
    for (stem, _) in crate::object_store::list_objects(&root.join("objects"))? {
        let Some(key) = crate::id_identity::IdKey::parse(&stem) else {
            continue;
        };
        let Some((typ, node)) = key.prefix.rsplit_once('-') else {
            continue;
        };
        if let (true, Ok(seq)) = (node.eq_ignore_ascii_case(&node_id), key.seq.parse::<u32>()) {
            let high = state.sequences.entry(typ.to_string()).or_default();
            *high = (*high).max(seq);
        }
    }
    anyhow::ensure!(
        state.sequences.values().any(|n| *n > 0),
        "WORK counter mirror {} records no issued ID for node {node_id}; remove it to bind a fresh node",
        mirror.display()
    );
    Ok(Some(state))
}

/// Raise the bound clone's counter so each type's next dispense is above
/// `floor[type]` (a counter already past it is left alone), under the
/// counter's dispense lock. Returns the counter file's prior text so a
/// caller can roll back with [`restore_counter`]. A missing or mismatched
/// counter refuses; it is never recreated here.
// trace:STORY-B6B1278890774EF993D2EBC327862470-105 | ai:claude
pub fn raise_counter(
    root: &Path,
    floor: &std::collections::BTreeMap<String, u32>,
) -> Result<String> {
    let binding = load(root)?.context("this clone has no node binding")?;
    let counter = counter_path(root)?;
    crate::BlockRegistry::with_dispense_lock(&counter, || {
        let prior = std::fs::read_to_string(&counter).with_context(|| {
            format!(
                "WORK counter {} missing; explicit recovery required",
                counter.display()
            )
        })?;
        let mut state: DispenserState = toml::from_str(&prior)
            .with_context(|| format!("invalid WORK counter {}", counter.display()))?;
        ensure_bound(&state, &binding.node_id, &counter)?;
        let mut changed = false;
        for (typ, n) in floor {
            let e = state.sequences.entry(typ.to_ascii_uppercase()).or_insert(0);
            if *e < *n {
                *e = *n;
                changed = true;
            }
        }
        if changed {
            mirror_counter(&counter, &state); // trace:BUG-2849 | ai:claude
                                              // trace:BUG-2555 | ai:claude
            crate::write_atomic_mode(
                &counter,
                toml::to_string_pretty(&state)?,
                crate::OWNER_WRITABLE_MODE,
            )?;
        }
        Ok(prior)
    })
}

/// Put back a counter text [`raise_counter`] returned, under the same lock.
// trace:STORY-B6B1278890774EF993D2EBC327862470-105 | ai:claude
pub fn restore_counter(root: &Path, prior: &str) -> Result<()> {
    let counter = counter_path(root)?;
    crate::BlockRegistry::with_dispense_lock(&counter, || {
        crate::write_atomic_mode(&counter, prior, crate::OWNER_WRITABLE_MODE)?;
        Ok(())
    })
}

/// Establish binding and persistent provider before init's first allocation.
/// Store writer precedes the common dispenser lock. Restart after publishing
/// the counter but before publishing the binding recovers that same UUID.
/// A clone whose counter is gone resumes its mirrored node (see [`recover`]).
pub fn bootstrap(root: &Path) -> Result<Option<WorkBinding>> {
    #[cfg(unix)]
    crate::transport_policy::refuse_unsupported(root)?;
    if crate::allocation_authority::resolve(root)?.authoritative {
        return Ok(None);
    }
    crate::db::with_store_write_lock(root, || {
        let common = crate::allocation_authority::common_dir(root)?;
        let counter = common.join(COUNTER_FILE);
        crate::BlockRegistry::with_dispense_lock(&counter, || {
            if let Some(b) = load(root)? {
                let state: DispenserState = match read(&counter)? {
                    Some(state) => state,
                    // trace:BUG-2849 | ai:claude
                    None => {
                        let state = recover(root, &common, Some(&b.node_id))?
                            .context("WORK counter missing; explicit recovery required")?;
                        mirror_counter(&counter, &state);
                        crate::write_atomic_mode(
                            &counter,
                            toml::to_string_pretty(&state)?,
                            crate::OWNER_WRITABLE_MODE,
                        )?;
                        state
                    }
                };
                ensure_bound(&state, &b.node_id, &counter)?;
                return Ok(Some(b));
            }
            let mut state: DispenserState = match read(&counter)? {
                Some(state) => state,
                // trace:BUG-2849 | ai:claude
                None => match recover(root, &common, None)? {
                    Some(state) => state,
                    None => DispenserState::new(IdMode::Distributed {
                        node_id: uuid::Uuid::new_v4().simple().to_string(),
                    }),
                },
            };
            let node_id = match &state.mode {
                IdMode::Distributed { node_id } => node_id.clone(),
                _ => bail!("invalid WORK counter mode"),
            };
            let binding = WorkBinding {
                version: 1,
                node_id,
            };
            binding.validate()?;
            // Legacy counter state is read once under its own permanent lock.
            // Old native IDs/aliases/UUIDs are never rewritten by migration.
            let legacy = root.join(".aida/dispenser.toml");
            crate::BlockRegistry::with_dispense_lock(&legacy, || {
                // A legacy node without its provider may have lost consumed
                // counters. Require the complete original pair; only absence of
                // both records is cold bootstrap. Never infer a zero high-water.
                // trace:BUG-2017 | ai:codex
                merge_legacy_state(root, &legacy, &mut state)?;
                mirror_counter(&counter, &state); // trace:BUG-2849 | ai:claude
                                                  // trace:BUG-2555 | ai:claude
                crate::write_atomic_mode(
                    &counter,
                    toml::to_string_pretty(&state)?,
                    crate::OWNER_WRITABLE_MODE,
                )?;
                crate::write_atomic_mode(
                    &common.join(BINDING_FILE),
                    toml::to_string_pretty(&binding)?,
                    crate::OWNER_WRITABLE_MODE,
                )?;
                Ok(())
            })?;
            Ok(Some(binding))
        })
    })
}

// Shared by ordinary bootstrap and the unspent prepared candidate path.
// trace:BUG-2017 | ai:codex
// trace:STORY-1742 | ai:codex
fn merge_legacy_state(root: &Path, legacy: &Path, state: &mut DispenserState) -> Result<()> {
    let node = read::<crate::node::NodeConfig>(&root.join(".aida/node.toml"))?;
    let old = read::<DispenserState>(&legacy)?;
    match (&node, &old) {
        (None, None) => {}
        (Some(node), Some(old)) => {
            crate::node::validate_node_id(&node.node_id).map_err(anyhow::Error::msg)?;
            // trace:BUG-b6b1278890774ef993d2ebc327862470-001 | ai:claude
            anyhow::ensure!(
                old.mode == node.id_mode(),
                "legacy node/provider binding mismatch: {} is bound to node {} but {} records {}; \
                 set its mode to node {} only if no IDs were dispensed under the other node",
                root.join(".aida/node.toml").display(),
                node.node_id,
                legacy.display(),
                mode_label(&old.mode),
                node.node_id
            );
        }
        _ => bail!("incomplete legacy node/provider pair; explicit recovery required"),
    }
    if let Some(old) = old {
        for (prefix, n) in old.sequences {
            let high = state.sequences.entry(prefix).or_default();
            *high = (*high).max(n);
        }
    }
    Ok(())
}

/// Quote `s` as one POSIX shell word, so a path pasted from a repair hint
/// names exactly that file. Plain paths stay unquoted.
// trace:BUG-b6b1278890774ef993d2ebc327862470-001 | ai:claude
pub fn shell_quote(s: &str) -> String {
    let plain = !s.is_empty()
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"/._-+:=@,%".contains(&b));
    if plain {
        s.to_string()
    } else {
        format!("'{}'", s.replace('\'', "'\\''"))
    }
}

/// Refuse a WORK counter recorded under a node other than the binding's,
/// naming both nodes.
// trace:BUG-b6b1278890774ef993d2ebc327862470-001 | ai:claude
fn ensure_bound(state: &DispenserState, node_id: &str, counter: &Path) -> Result<()> {
    anyhow::ensure!(
        state.mode
            == IdMode::Distributed {
                node_id: node_id.to_string()
            },
        "WORK counter binding mismatch: this clone is bound to node {node_id} but {} records {}; \
         explicit recovery required",
        counter.display(),
        mode_label(&state.mode)
    );
    Ok(())
}

/// The doctor check that diagnoses a refused allocation, named by refusals.
// trace:BUG-b6b1278890774ef993d2ebc327862470-001 | ai:claude
pub const DOCTOR_ALLOCATION_COMMAND: &str = "aida doctor check allocation";

/// Human label for a dispenser mode in diagnostics.
pub fn mode_label(mode: &IdMode) -> String {
    match mode {
        IdMode::Distributed { node_id } => format!("node {node_id}"),
        other => format!("{other:?}").to_lowercase(),
    }
}

#[path = "work_candidate.rs"]
pub(crate) mod candidate;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dispenser::Dispenser;
    #[test]
    fn bootstrap_restart_is_opaque_and_never_resets_consumed_sequences() {
        let d = tempfile::tempdir().unwrap();
        crate::git_ops::init(d.path()).unwrap();
        let first = bootstrap(d.path()).unwrap().unwrap();
        let serial = toml::to_string(&first).unwrap();
        assert_eq!(
            toml::from_str::<toml::Value>(&serial)
                .unwrap()
                .as_table()
                .unwrap()
                .len(),
            2
        );
        let handle = crate::allocation_authority::dispenser(d.path(), None).unwrap();
        assert_eq!(
            handle.next_id("BUG").unwrap(),
            format!("BUG-{}-001", first.node_id)
        );
        let second = bootstrap(d.path()).unwrap().unwrap();
        assert_eq!(second.node_id, first.node_id);
        assert_eq!(
            crate::allocation_authority::dispenser(d.path(), None)
                .unwrap()
                .next_id("BUG")
                .unwrap(),
            format!("BUG-{}-002", first.node_id)
        );
        assert!(!d.path().join("registry/nodes.toml").exists());
        assert!(!d.path().join(".git/aida-allocation.toml").exists());
    }
    #[test]
    fn legacy_high_water_survives_one_time_migration_and_retry() {
        let d = tempfile::tempdir().unwrap();
        crate::git_ops::init(d.path()).unwrap();
        std::fs::create_dir_all(d.path().join(".aida")).unwrap();
        std::fs::write(
            d.path().join(".aida/node.toml"),
            "node_id='7'\nuser_id=0\nhostname=''\nregistered_at='2026-01-01T00:00:00Z'\n",
        )
        .unwrap();
        let old = "[mode.Distributed]\nnode_id='7'\n[sequences]\nBUG=91\nFR=8\n";
        std::fs::write(d.path().join(".aida/dispenser.toml"), old).unwrap();
        let b = bootstrap(d.path()).unwrap().unwrap();
        assert_eq!(
            crate::allocation_authority::dispenser(d.path(), None)
                .unwrap()
                .next_id("BUG")
                .unwrap(),
            format!("BUG-{}-092", b.node_id)
        );
        bootstrap(d.path()).unwrap();
        assert_eq!(
            crate::allocation_authority::dispenser(d.path(), None)
                .unwrap()
                .next("BUG")
                .unwrap(),
            93
        );
        assert_eq!(
            std::fs::read_to_string(d.path().join(".aida/dispenser.toml")).unwrap(),
            old
        );
    }
    /// The real retired-clone shape after the agreed-ID backfill (the home
    /// clone): both legacy files stay, `.aida/node.toml` is re-pointed at the
    /// bound node, and `.aida/dispenser.toml` still names the retired node.
    /// A node.toml without dispenser.toml never occurs there. The bound clone
    /// never re-reads the legacy pair, so bootstrap keeps the binding and the
    /// WORK counter instead of refusing the now-mismatched pair.
    // trace:BUG-2378 | ai:claude
    #[test]
    fn bound_clone_bootstrap_ignores_the_backfill_repointed_legacy_pair() {
        let d = tempfile::tempdir().unwrap();
        crate::git_ops::init(d.path()).unwrap();
        std::fs::create_dir_all(d.path().join(".aida")).unwrap();
        std::fs::write(
            d.path().join(".aida/node.toml"),
            "node_id='7'\nuser_id=0\nhostname=''\nregistered_at='2026-01-01T00:00:00Z'\n",
        )
        .unwrap();
        let old = "[mode.Distributed]\nnode_id='7'\n[sequences]\nBUG=91\n";
        std::fs::write(d.path().join(".aida/dispenser.toml"), old).unwrap();
        let bound = bootstrap(d.path()).unwrap().unwrap();
        let next = crate::allocation_authority::dispenser(d.path(), None)
            .unwrap()
            .next("BUG")
            .unwrap();
        // The backfill's step 6: node.toml now names the bound node.
        let mut config = crate::node::NodeConfig::load(&d.path().join(".aida/node.toml")).unwrap();
        config.node_id = bound.node_id.clone();
        config.save(&d.path().join(".aida/node.toml")).unwrap();
        let again = bootstrap(d.path()).unwrap().unwrap();
        assert_eq!(again.node_id, bound.node_id);
        assert_eq!(
            crate::allocation_authority::dispenser(d.path(), None)
                .unwrap()
                .next("BUG")
                .unwrap(),
            next + 1
        );
        assert_eq!(
            std::fs::read_to_string(d.path().join(".aida/dispenser.toml")).unwrap(),
            old
        );
    }
    #[test]
    fn legacy_bootstrap_refuses_invalid_or_incomplete_pairs_without_writes() {
        let valid = "node_id='7'\nuser_id=0\nhostname=''\nregistered_at='2026-01-01T00:00:00Z'\n";
        let provider = "[mode.Distributed]\nnode_id='7'\n[sequences]\nBUG=91\n";
        for (node, counter) in [
            (
                Some(valid),
                Some(provider.replace("node_id='7'", "node_id='8'")),
            ),
            (
                Some(valid),
                Some("mode='Centralized'\n[sequences]\nBUG=91\n".into()),
            ),
            (Some("node_id='7'\nhostname=''\n"), Some(provider.into())),
            (Some("invalid toml !"), Some(provider.into())),
            (Some(valid), None),
            (None, Some(provider.into())),
        ] {
            let d = tempfile::tempdir().unwrap();
            crate::git_ops::init(d.path()).unwrap();
            std::fs::create_dir(d.path().join(".aida")).unwrap();
            if let Some(n) = node {
                std::fs::write(d.path().join(".aida/node.toml"), n).unwrap();
            }
            if let Some(c) = counter {
                std::fs::write(d.path().join(".aida/dispenser.toml"), c).unwrap();
            }
            let files = [
                ".aida/node.toml",
                ".aida/dispenser.toml",
                "metadata.yaml",
                "oplog.yaml",
                ".git/HEAD",
            ];
            let before: Vec<_> = files
                .iter()
                .map(|p| std::fs::read(d.path().join(p)).ok())
                .collect();
            assert!(bootstrap(d.path()).is_err());
            let after: Vec<_> = files
                .iter()
                .map(|p| std::fs::read(d.path().join(p)).ok())
                .collect();
            assert_eq!(before, after);
            assert!(!d.path().join(".git").join(BINDING_FILE).exists());
            assert!(!counter_path(d.path()).unwrap().exists());
            assert!(!d.path().join("objects").exists());
        }
    }

    #[test]
    fn linked_worktrees_share_one_opaque_binding_and_concurrent_counter() {
        let d = tempfile::tempdir().unwrap();
        let root = d.path().join("main");
        std::fs::create_dir(&root).unwrap();
        crate::git_ops::init(&root).unwrap();
        let git = |args: &[&str]| {
            let out = crate::test_git::git_command()
                .arg("-C")
                .arg(&root)
                .args(args)
                .output()
                .unwrap();
            assert!(
                out.status.success(),
                "{}",
                String::from_utf8_lossy(&out.stderr)
            );
        };
        git(&[
            "-c",
            "user.name=test",
            "-c",
            "user.email=test@example.invalid",
            "commit",
            "--allow-empty",
            "-m",
            "init",
        ]);
        let linked = d.path().join("linked");
        git(&[
            "worktree",
            "add",
            "-b",
            "aida-store",
            linked.to_str().unwrap(),
        ]);
        let handles: Vec<_> = (0..8)
            .map(|n| {
                let path = if n % 2 == 0 {
                    root.clone()
                } else {
                    linked.clone()
                };
                std::thread::spawn(move || {
                    let node = bootstrap(&path)
                        .unwrap_or_else(|e| panic!("bootstrap {}: {e:#}", path.display()))
                        .unwrap()
                        .node_id;
                    let dispenser = crate::allocation_authority::dispenser(&path, None).unwrap();
                    (
                        node,
                        (0..20)
                            .map(|_| {
                                dispenser
                                    .next("BUG")
                                    .unwrap_or_else(|e| panic!("next {}: {e:#}", path.display()))
                            })
                            .collect::<Vec<_>>(),
                    )
                })
            })
            .collect();
        let results: Vec<_> = handles.into_iter().map(|h| h.join().unwrap()).collect();
        assert!(results.iter().all(|(node, _)| node == &results[0].0));
        let mut numbers: Vec<_> = results.into_iter().flat_map(|(_, ns)| ns).collect();
        numbers.sort_unstable();
        assert_eq!(numbers, (1..=160).collect::<Vec<_>>());
        assert_eq!(
            crate::allocation_authority::dispenser(&linked, None)
                .unwrap()
                .next("BUG")
                .unwrap(),
            161
        );
    }

    /// Unlocked readers (provider admission, `state`, `peek`) race `next`'s
    /// atomic replacement. A handle superseded between open and fstat is a
    /// complete snapshot; it used to refuse as "unsafe WORK allocation state".
    // trace:BUG-b6b1278890774ef993d2ebc327862470-004 | ai:claude
    #[test]
    fn superseded_counter_handle_reads_its_snapshot() {
        let d = tempfile::tempdir().unwrap();
        crate::git_ops::init(d.path()).unwrap();
        bootstrap(d.path()).unwrap();
        let path = counter_path(d.path()).unwrap();
        let before = std::fs::File::open(&path).unwrap();
        let provider = crate::allocation_authority::dispenser(d.path(), None).unwrap();
        assert_eq!(provider.next("BUG").unwrap(), 1);
        let old: DispenserState = read_handle(before, &path).unwrap();
        assert!(old.sequences.is_empty());
        let linked = d.path().join("linked.toml");
        std::fs::hard_link(&path, &linked).unwrap();
        assert!(read_handle::<DispenserState>(std::fs::File::open(&path).unwrap(), &path).is_err());
    }

    #[test]
    fn home_promotion_preserves_native_alias_uuid_links_and_is_idempotent() {
        use crate::DatabaseBackend;
        let d = tempfile::tempdir().unwrap();
        let root = d.path();
        crate::git_ops::init(root).unwrap();
        crate::git_ops::configure_user(root, "Synthetic HOME", "home@example.invalid").unwrap();
        bootstrap(root).unwrap();
        let backend = crate::GitBackend::new(root)
            .unwrap()
            .with_auto_commit(false);
        let mut store = backend.load().unwrap();
        let mut req = crate::Requirement::new("work item".into(), "trace:BUG-2017".into());
        req.req_type = crate::RequirementType::Bug;
        let uuid = req.id;
        store.add_requirement_with_id(req, None, Some("BUG"));
        backend.save(&store).unwrap();
        let native = store.requirements[0].spec_id.clone().unwrap();
        let before = std::fs::read(root.join("metadata.yaml")).unwrap();
        assert!(crate::git_ops::merge_gate(root).is_err());
        assert_eq!(std::fs::read(root.join("metadata.yaml")).unwrap(), before);
        // Synthetic exact HOME; production enrollment is never invoked here.
        std::fs::write(
            root.join(".git/aida-allocation.toml"),
            "version=1\nauthoritative=true\n",
        )
        .unwrap();
        let pairs = crate::git_ops::merge_gate(root).unwrap();
        assert_eq!(pairs.len(), 1);
        let after = backend.load().unwrap();
        let old = after.get_requirement_by_spec_id(&native).unwrap();
        assert_eq!(old.id, uuid);
        assert_eq!(old.description, "trace:BUG-2017");
        assert_eq!(old.spec_id.as_deref(), Some(native.as_str()));
        assert_eq!(
            after.get_requirement_by_spec_id(&pairs[0].1).unwrap().id,
            uuid
        );
        assert!(crate::git_ops::merge_gate(root).unwrap().is_empty());
    }

    #[test]
    fn opaque_lowercase_ids_survive_full_save_and_keep_snapshot_cas() {
        use crate::DatabaseBackend;
        let d = tempfile::tempdir().unwrap();
        crate::git_ops::init(d.path()).unwrap();
        bootstrap(d.path()).unwrap();
        let backend = crate::GitBackend::new(d.path())
            .unwrap()
            .with_auto_commit(false);
        let mut store = backend.load().unwrap();
        store.add_requirement_with_id(
            crate::Requirement::new("first".into(), "".into()),
            None,
            Some("BUG"),
        );
        backend.save(&store).unwrap();
        let old = store.requirements[0].clone();
        let mut loaded = backend.load().unwrap();
        loaded.add_requirement_with_id(
            crate::Requirement::new("second".into(), "".into()),
            None,
            Some("BUG"),
        );
        backend.save(&loaded).unwrap();
        backend.save(&loaded).unwrap();
        let after = backend.load().unwrap();
        assert_eq!(after.requirements.len(), 2);
        assert_eq!(
            after
                .get_requirement_unambiguous(old.spec_id.as_deref().unwrap())
                .unwrap()
                .unwrap()
                .id,
            old.id
        );
        let mut stale = backend.load().unwrap();
        let mut changed = stale.clone();
        changed.requirements[0].title = "concurrent".into();
        backend.save(&changed).unwrap();
        stale.requirements[0].title = "stale edit".into();
        assert!(backend.save(&stale).is_err());
        assert_eq!(backend.load().unwrap().requirements[0].title, "concurrent");
    }

    #[test]
    fn redirected_and_hardlinked_bound_counters_refuse_without_reading_or_writing() {
        use std::os::unix::fs::symlink;
        let d = tempfile::tempdir().unwrap();
        let root = d.path().join("clone");
        std::fs::create_dir(&root).unwrap();
        crate::git_ops::init(&root).unwrap();
        bootstrap(&root).unwrap();
        let path = counter_path(&root).unwrap();
        let original = std::fs::read(&path).unwrap();
        let outside = d.path().join("outside.toml");
        std::fs::write(&outside, &original).unwrap();
        std::fs::remove_file(&path).unwrap();
        symlink(&outside, &path).unwrap();
        let provider = crate::allocation_authority::dispenser(&root, None).unwrap();
        assert!(provider.next("BUG").is_err());
        assert_eq!(std::fs::read(&outside).unwrap(), original);
        std::fs::remove_file(&path).unwrap();
        std::fs::hard_link(&outside, &path).unwrap();
        assert!(provider.next("BUG").is_err());
        std::fs::remove_file(&path).unwrap();
        assert_eq!(std::fs::read(&outside).unwrap(), original);
    }

    #[test]
    fn bound_fifo_refusal_has_process_watchdog() {
        const CHILD_ROOT: &str = "AIDA_WORK_BINDING_FIFO_CHILD";
        if let Some(root) = std::env::var_os(CHILD_ROOT) {
            let provider = crate::allocation_authority::dispenser(Path::new(&root), None).unwrap();
            assert!(provider.next("BUG").is_err());
            return;
        }
        let d = tempfile::tempdir().unwrap();
        crate::git_ops::init(d.path()).unwrap();
        bootstrap(d.path()).unwrap();
        let path = counter_path(d.path()).unwrap();
        std::fs::remove_file(&path).unwrap();
        let cpath = std::ffi::CString::new(path.as_os_str().as_encoded_bytes()).unwrap();
        assert_eq!(unsafe { libc::mkfifo(cpath.as_ptr(), 0o600) }, 0);
        let mut child = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "work_binding::tests::bound_fifo_refusal_has_process_watchdog",
                "--nocapture",
            ])
            .env(CHILD_ROOT, d.path())
            .spawn()
            .unwrap();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        loop {
            if let Some(status) = child.try_wait().unwrap() {
                assert!(status.success());
                break;
            }
            if std::time::Instant::now() > deadline {
                child.kill().unwrap();
                child.wait().unwrap();
                panic!("bound counter FIFO blocked instead of refusing");
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
    }

    #[test]
    fn explicit_home_transition_keeps_work_binding_but_opens_home_provider() {
        let d = tempfile::tempdir().unwrap();
        crate::git_ops::init(d.path()).unwrap();
        let binding = bootstrap(d.path()).unwrap().unwrap();
        std::fs::write(
            d.path().join(".git/aida-allocation.toml"),
            "version=1\nauthoritative=true\n",
        )
        .unwrap();
        let provider = crate::dispenser::FileDispenser::open(
            d.path().join(".aida/dispenser.toml"),
            IdMode::Distributed {
                node_id: "1".into(),
            },
        )
        .unwrap();
        assert_eq!(provider.next("BUG").unwrap(), 1);
        assert_eq!(load(d.path()).unwrap().unwrap().node_id, binding.node_id);
        assert!(bootstrap(d.path()).unwrap().is_none());
    }

    #[test]
    fn lifecycle_load_and_rejected_global_identity_do_not_migrate_legacy_counters() {
        use crate::DatabaseBackend;
        let d = tempfile::tempdir().unwrap();
        crate::git_ops::init(d.path()).unwrap();
        std::fs::create_dir_all(d.path().join(".aida")).unwrap();
        let node = "node_id='7'\nuser_id=0\nhostname=''\nregistered_at='2026-01-01T00:00:00Z'\n";
        std::fs::write(d.path().join(".aida/node.toml"), node).unwrap();
        let old = "[mode.Distributed]\nnode_id='7'\n[sequences]\nBUG=41\n";
        std::fs::write(d.path().join(".aida/dispenser.toml"), old).unwrap();
        let backend = crate::GitBackend::new(d.path())
            .unwrap()
            .with_auto_commit(false)
            .with_dispenser(crate::allocation_authority::lifecycle_dispenser(d.path()));
        let mut store = backend.load().unwrap();
        let mut bad = crate::Requirement::new("global refusal".into(), "".into());
        bad.spec_id = Some("BUG-001".into());
        store.add_requirement_with_id(bad, None, Some("BUG"));
        assert!(backend.save(&store).is_err());
        assert!(load(d.path()).unwrap().is_none());
        assert!(!counter_path(d.path()).unwrap().exists());
        assert_eq!(
            std::fs::read_to_string(d.path().join(".aida/dispenser.toml")).unwrap(),
            old
        );
        let mut store = backend.load().unwrap();
        store.add_requirement_with_id(
            crate::Requirement::new("local admitted".into(), "".into()),
            None,
            Some("BUG"),
        );
        backend.save(&store).unwrap();
        let binding = load(d.path()).unwrap().unwrap();
        assert_eq!(
            store.requirements[0].spec_id.as_deref(),
            Some(format!("BUG-{}-042", binding.node_id).as_str())
        );
        assert_eq!(
            std::fs::read_to_string(d.path().join(".aida/node.toml")).unwrap(),
            node
        );
    }

    #[test]
    fn partial_bootstrap_recovers_counter_uuid_and_missing_counter_refuses() {
        let d = tempfile::tempdir().unwrap();
        crate::git_ops::init(d.path()).unwrap();
        let b = bootstrap(d.path()).unwrap().unwrap();
        let common = crate::allocation_authority::common_dir(d.path()).unwrap();
        std::fs::remove_file(common.join(BINDING_FILE)).unwrap();
        assert_eq!(bootstrap(d.path()).unwrap().unwrap().node_id, b.node_id);
        std::fs::remove_file(common.join(COUNTER_FILE)).unwrap();
        let provider = crate::allocation_authority::dispenser(d.path(), None).unwrap();
        assert!(provider.next("BUG").is_err());
        assert!(crate::dispenser::FileDispenser::open(
            common.join(COUNTER_FILE),
            crate::dispenser::IdMode::Distributed {
                node_id: b.node_id.clone()
            }
        )
        .is_err());
        assert!(!common.join(COUNTER_FILE).exists());
        assert!(bootstrap(d.path()).is_err());
    }

    // trace:BUG-2849 | ai:claude
    fn mirror_of(root: &Path) -> PathBuf {
        mirror_path(&crate::allocation_authority::common_dir(root).unwrap()).unwrap()
    }
    fn lose_git_state(root: &Path) {
        let common = crate::allocation_authority::common_dir(root).unwrap();
        std::fs::remove_file(common.join(COUNTER_FILE)).unwrap();
        std::fs::remove_file(common.join(BINDING_FILE)).unwrap();
    }
    fn next_id(root: &Path) -> String {
        crate::allocation_authority::dispenser(root, None)
            .unwrap()
            .next_id("BUG")
            .unwrap()
    }

    /// AC1-AC3: every dispense mirrors the node and high-water outside
    /// `.git`; with the counter (and binding) gone, bootstrap re-binds the
    /// same node and the next ID is above every issued one.
    // trace:BUG-2849 | ai:claude
    #[test]
    fn bug_2849_recovers_the_same_node_above_every_issued_id() {
        let d = tempfile::tempdir().unwrap();
        crate::git_ops::init(d.path()).unwrap();
        let first = bootstrap(d.path()).unwrap().unwrap();
        assert!(!mirror_of(d.path()).exists());
        let issued: Vec<_> = (0..3).map(|_| next_id(d.path())).collect();
        assert_eq!(issued[2], format!("BUG-{}-003", first.node_id));
        let mirror = mirror_of(d.path());
        assert!(!mirror.starts_with(d.path().join(".git")));
        assert_eq!(
            std::fs::read(&mirror).unwrap(),
            std::fs::read(counter_path(d.path()).unwrap()).unwrap()
        );
        let exclude = std::fs::read_to_string(d.path().join(".git/info/exclude")).unwrap();
        assert!(exclude.contains("/.aida/work-dispenser-mirror.toml\n"));
        // Counter alone lost: the kept binding resumes its mirrored counter.
        std::fs::remove_file(counter_path(d.path()).unwrap()).unwrap();
        assert_eq!(bootstrap(d.path()).unwrap().unwrap().node_id, first.node_id);
        assert_eq!(next_id(d.path()), format!("BUG-{}-004", first.node_id));
        // Counter and binding both lost, as after a new `.git`.
        lose_git_state(d.path());
        assert_eq!(bootstrap(d.path()).unwrap().unwrap().node_id, first.node_id);
        assert_eq!(next_id(d.path()), format!("BUG-{}-005", first.node_id));
        // A mirror for another node never satisfies a kept binding.
        std::fs::remove_file(counter_path(d.path()).unwrap()).unwrap();
        let other = std::fs::read_to_string(&mirror)
            .unwrap()
            .replace(&first.node_id, &"a".repeat(32));
        std::fs::write(&mirror, other).unwrap();
        let refused = format!("{:#}", bootstrap(d.path()).unwrap_err());
        assert!(refused.contains("binding mismatch"), "{refused}");
        assert!(!counter_path(d.path()).unwrap().exists());
    }

    /// A mirror behind the store never lowers the high-water: the highest
    /// number the node filed in the store wins, per type.
    // trace:BUG-2849 | ai:claude
    #[test]
    fn bug_2849_store_max_wins_over_a_stale_mirror() {
        let d = tempfile::tempdir().unwrap();
        crate::git_ops::init(d.path()).unwrap();
        let first = bootstrap(d.path()).unwrap().unwrap();
        assert_eq!(next_id(d.path()), format!("BUG-{}-001", first.node_id));
        let upper = first.node_id.to_ascii_uppercase();
        let shard = d.path().join("objects/BUG/000");
        std::fs::create_dir_all(&shard).unwrap();
        for stem in [
            format!("BUG-{upper}-637"),
            format!("BUG-{upper}-040"),
            format!("TASK-{upper}-012"),
            format!("BUG-{}-900", "A".repeat(32)),
            "BUG-2849".to_string(),
        ] {
            std::fs::write(shard.join(format!("{stem}.yaml")), "").unwrap();
        }
        lose_git_state(d.path());
        assert_eq!(bootstrap(d.path()).unwrap().unwrap().node_id, first.node_id);
        assert_eq!(next_id(d.path()), format!("BUG-{}-638", first.node_id));
        let provider = crate::allocation_authority::dispenser(d.path(), None).unwrap();
        assert_eq!(provider.next("TASK").unwrap(), 13);
    }

    /// No mirror, or one Git tracks (it came with a clone, so it is another
    /// clone's): today's behaviour, a fresh node.
    // trace:BUG-2849 | ai:claude
    #[test]
    fn bug_2849_no_mirror_binds_a_fresh_node() {
        let d = tempfile::tempdir().unwrap();
        crate::git_ops::init(d.path()).unwrap();
        let first = bootstrap(d.path()).unwrap().unwrap();
        next_id(d.path());
        let mirror = mirror_of(d.path());
        let kept = std::fs::read(&mirror).unwrap();
        lose_git_state(d.path());
        std::fs::remove_file(&mirror).unwrap();
        let second = bootstrap(d.path()).unwrap().unwrap();
        assert_ne!(second.node_id, first.node_id);
        assert_eq!(next_id(d.path()), format!("BUG-{}-001", second.node_id));

        lose_git_state(d.path());
        std::fs::write(&mirror, kept).unwrap();
        let out = crate::test_git::git_command()
            .arg("-C")
            .arg(d.path())
            .args(["add", "-f", "--"])
            .arg(&mirror)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        let third = bootstrap(d.path()).unwrap().unwrap();
        assert_ne!(third.node_id, first.node_id);
        assert_ne!(third.node_id, second.node_id);
    }

    // Under a umask of 002 (dell1's shells) every rewrite of the counter
    // left it group-writable, and the next allocation refused it. A umask is
    // process-wide, so the check runs in a child of this test binary and the
    // test process's own umask is never touched.
    // trace:BUG-2555 | ai:claude
    #[cfg(unix)]
    #[test]
    fn bug_2555_counter_stays_owner_writable_under_umask_002() {
        use std::os::unix::fs::PermissionsExt;
        // The child is told it is the child by its working directory, which
        // holds this marker; the environment is not consulted.
        const CHILD: &str = "bug-2555-umask-child";
        if !std::path::Path::new(CHILD).exists() {
            let cwd = tempfile::tempdir().unwrap();
            std::fs::write(cwd.path().join(CHILD), "").unwrap();
            let mut child = std::process::Command::new(std::env::current_exe().unwrap());
            child
                .args([
                    "--exact",
                    "work_binding::tests::bug_2555_counter_stays_owner_writable_under_umask_002",
                    "--test-threads=1",
                ])
                .current_dir(cwd.path());
            let out = child.output().unwrap();
            let text = format!(
                "{}{}",
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&out.stderr)
            );
            assert!(out.status.success(), "{text}");
            assert!(text.contains("1 passed"), "the child ran no test: {text}");
            return;
        }
        // The child sets the umask itself: the test binary's startup hook
        // (test_umask.rs) resets it to 022 before main, so one inherited from
        // the parent would not survive. This process runs only this test, on
        // one thread.
        // SAFETY: `umask` only swaps the process file-creation mask.
        unsafe { libc::umask(0o002) };
        let d = tempfile::tempdir().unwrap();
        crate::git_ops::init(d.path()).unwrap();
        bootstrap(d.path()).unwrap().unwrap();
        let common = crate::allocation_authority::common_dir(d.path()).unwrap();
        let mode = |name: &str| {
            std::fs::metadata(common.join(name))
                .unwrap()
                .permissions()
                .mode()
                & 0o777
        };
        // The umask is in force: a file written the ordinary way gets it.
        std::fs::write(common.join("plain"), "x").unwrap();
        assert_eq!(mode("plain"), 0o664);
        assert_eq!(mode(COUNTER_FILE), 0o644);
        assert_eq!(mode(BINDING_FILE), 0o644);
        for _ in 0..3 {
            crate::allocation_authority::dispenser(d.path(), None)
                .unwrap()
                .next_id("BUG")
                .unwrap();
            assert_eq!(mode(COUNTER_FILE), 0o644);
        }
        let floor = [("BUG".to_string(), 50)].into_iter().collect();
        let prior = raise_counter(d.path(), &floor).unwrap();
        assert_eq!(mode(COUNTER_FILE), 0o644);
        restore_counter(d.path(), &prior).unwrap();
        assert_eq!(mode(COUNTER_FILE), 0o644);

        // A counter someone else made writable is still refused, not repaired.
        std::fs::set_permissions(
            common.join(COUNTER_FILE),
            std::fs::Permissions::from_mode(0o664),
        )
        .unwrap();
        let refused = crate::allocation_authority::dispenser(d.path(), None)
            .unwrap()
            .next_id("BUG")
            .unwrap_err();
        assert!(
            format!("{refused:#}").contains("group- or other-writable"),
            "{refused:#}"
        );
        assert_eq!(mode(COUNTER_FILE), 0o664);
    }
}
