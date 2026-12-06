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
const MIRROR_REL: &str = ".aida/work-dispenser-mirror.toml";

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
    let (root, gitdir, common) = crate::allocation_authority::git_identity(root)?;
    // trace:BUG-2849 | ai:claude
    if gitdir == common && common != root.join(".git") {
        let mut roots = CLONE_ROOTS
            .lock()
            .map_err(|_| anyhow::anyhow!("WORK clone root registry unavailable"))?;
        let known = roots.entry(common.clone()).or_insert_with(|| root.clone());
        anyhow::ensure!(
            *known == root,
            "conflicting WORK clone roots for Git directory"
        );
    }
    Ok(common.join(COUNTER_FILE))
}

/// Check the original provider path before following any leaf link. Opaque
/// bound state is read by bounded O_NOFOLLOW/O_NONBLOCK handle on every read.
pub fn bound_counter_state(path: &Path) -> Result<Option<DispenserState>> {
    let parent = path.parent().context("invalid counter path")?;
    let root = counter_worktree(path)?.unwrap_or_else(|| parent.to_path_buf());
    if !crate::allocation_authority::in_git_clone(&root)? {
        return Ok(None);
    }
    if crate::allocation_authority::resolve(&root)?.authoritative {
        return Ok(None);
    }
    let Some(binding) = load(&root)? else {
        return Ok(None);
    };
    let original = parent
        .canonicalize()?
        .join(path.file_name().context("invalid counter file")?);
    anyhow::ensure!(
        original == counter_path(&root)?,
        "alternate WORK counter path refused"
    );
    let state: DispenserState =
        read(&original)?.context("bound WORK counter missing; explicit recovery required")?;
    ensure_bound(&state, &binding.node_id, &original)?;
    Ok(Some(state))
}

/// A separate Git directory does not name its work tree, so `counter_path`
/// remembers the one each such common directory was reached from.
// trace:BUG-2849 | ai:claude
static CLONE_ROOTS: std::sync::Mutex<std::collections::BTreeMap<PathBuf, PathBuf>> =
    std::sync::Mutex::new(std::collections::BTreeMap::new());

pub(crate) fn counter_worktree(counter: &Path) -> Result<Option<PathBuf>> {
    if !counter.ends_with(COUNTER_FILE) {
        return Ok(None);
    }
    let parent = counter.parent().context("invalid WORK counter path")?;
    let common = match parent.canonicalize() {
        Ok(common) => common,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e.into()),
    };
    let roots = CLONE_ROOTS
        .lock()
        .map_err(|_| anyhow::anyhow!("WORK clone root registry unavailable"))?;
    Ok(roots.get(&common).cloned())
}

/// The clone root's `.aida/`, pinned: every mirror read and write goes
/// through `path`, under this handle, never back through the directory name.
// trace:BUG-2849 | ai:claude
struct Mirror {
    root: PathBuf,
    common: PathBuf,
    root_pin: std::fs::File,
    shown: PathBuf,
    path: PathBuf,
    pin: std::fs::File,
}

/// `None` for a common directory with no work tree, or (unless `create`)
/// no `.aida/` yet. A linked or foreign-owned `.aida` refuses.
// trace:BUG-2849 | ai:claude
fn mirror(common: &Path, create: bool) -> Result<Option<Mirror>> {
    use std::os::fd::AsRawFd;
    use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
    let root = match counter_worktree(&common.join(COUNTER_FILE))? {
        Some(root) => root,
        None if common.ends_with(".git") => common
            .parent()
            .context("cannot locate the WORK clone for mirror access")?
            .to_path_buf(),
        None => bail!("cannot locate the WORK clone for mirror access"),
    };
    let open_directory = |path: &Path| {
        std::fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
            .open(path)
    };
    let root_pin = open_directory(&root)?;
    anyhow::ensure!(
        crate::allocation_authority::common_dir(&root)? == common,
        "WORK mirror clone identity changed"
    );
    let dir = PathBuf::from(format!("/proc/self/fd/{}", root_pin.as_raw_fd())).join(".aida");
    if create {
        let _ = std::fs::create_dir(&dir);
    }
    let pin = match open_directory(&dir) {
        Ok(pin) => pin,
        Err(e) if !create && e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => bail!("cannot pin the runtime directory {}: {e}", dir.display()),
    };
    anyhow::ensure!(
        pin.metadata()?.uid() == unsafe { libc::geteuid() },
        "runtime directory {} is not owned by the current user",
        dir.display()
    );
    let path = match cfg!(target_os = "linux") {
        true => PathBuf::from(format!("/proc/self/fd/{}", pin.as_raw_fd())),
        false => bail!("pinned WORK mirror access requires Linux"),
    };
    Ok(Some(Mirror {
        shown: root.join(".aida").join(MIRROR_FILE),
        root,
        path: path.join(MIRROR_FILE),
        common: common.to_path_buf(),
        root_pin,
        pin,
    }))
}

impl Mirror {
    fn git(root: &Path) -> std::process::Command {
        let mut cmd = crate::git_ops::host_fetch_git_command(root);
        cmd.env_remove("GIT_DIR")
            .env_remove("GIT_COMMON_DIR")
            .env_remove("GIT_WORK_TREE")
            .env_remove("GIT_INDEX_FILE");
        cmd
    }

    fn ignored(&self, rel: &str) -> Result<bool> {
        let tracked = Self::git(&self.root)
            .args(["ls-files", "--", rel])
            .output()?;
        anyhow::ensure!(
            tracked.status.success(),
            "WORK mirror tracking probe failed"
        );
        if !tracked.stdout.is_empty() {
            return Ok(false);
        }
        let ignored = Self::git(&self.root)
            .args(["check-ignore", "--", rel])
            .output()?;
        Ok(ignored.status.success() && ignored.stdout == format!("{rel}\n").as_bytes())
    }

    fn verify_directory(&self) -> Result<()> {
        use std::os::unix::fs::MetadataExt;
        let named_root = std::fs::symlink_metadata(&self.root)?;
        let pinned_root = self.root_pin.metadata()?;
        anyhow::ensure!(
            named_root.is_dir()
                && named_root.dev() == pinned_root.dev()
                && named_root.ino() == pinned_root.ino()
                && crate::allocation_authority::common_dir(&self.root)? == self.common,
            "WORK mirror clone identity changed"
        );
        let named = std::fs::symlink_metadata(self.shown.parent().unwrap())?;
        let pinned = self.pin.metadata()?;
        anyhow::ensure!(
            named.is_dir() && named.dev() == pinned.dev() && named.ino() == pinned.ino(),
            "WORK mirror directory changed"
        );
        Ok(())
    }
}

// Called under the shared dispense lock before computing the next sequence.
// trace:BUG-2849 | ai:codex
pub(crate) fn merge_mirror(counter: &Path, state: &mut DispenserState) -> Result<()> {
    if !counter.ends_with(COUNTER_FILE) {
        return Ok(());
    }
    if let Some(m) = mirror(
        counter.parent().context("invalid WORK counter path")?,
        false,
    )? {
        if m.ignored(MIRROR_REL)? {
            m.verify_directory()?;
            if let Some(saved) = read::<DispenserState>(&m.path)
                .context("cannot read WORK mirror; no ID was issued")?
            {
                anyhow::ensure!(
                    saved.mode == state.mode,
                    "WORK mirror belongs to another node; preserve it before dispensing"
                );
                for (prefix, n) in saved.sequences {
                    let high = state.sequences.entry(prefix).or_default();
                    *high = (*high).max(n);
                }
            }
        }
    }
    Ok(())
}

/// Publish the exact counter document before returning a sequence.
// trace:BUG-2849 | ai:codex
pub(crate) fn mirror_bytes(counter: &Path, bytes: &[u8], update_exclude: bool) -> Result<()> {
    if !counter.ends_with(COUNTER_FILE) {
        return Ok(());
    }
    let common = counter.parent().context("invalid WORK counter path")?;
    let m = mirror(common, true)?.context("WORK mirror destination unavailable")?;
    if update_exclude {
        crate::git_ops::ensure_git_dir_excludes(common, "/.aida/work-dispenser-mirror*.toml")?;
    }
    anyhow::ensure!(
        m.ignored(MIRROR_REL)?,
        "the ID counter mirror {} is tracked or not ignored by Git, so no ID was issued",
        m.shown.display()
    );
    m.verify_directory()?;
    let new: DispenserState = toml::from_str(std::str::from_utf8(bytes)?)?;
    if let Some(old) = read::<DispenserState>(&m.path)? {
        anyhow::ensure!(
            old.mode == new.mode
                && old
                    .sequences
                    .iter()
                    .all(|(p, n)| new.sequences.get(p) >= Some(n)),
            "WORK mirror belongs to another node or its high-water would decrease"
        );
    }
    let suffix = format!("{}.toml", uuid::Uuid::new_v4().simple());
    let rel = format!(".aida/work-dispenser-mirror.{suffix}");
    anyhow::ensure!(m.ignored(&rel)?, "unsafe WORK mirror staging path");
    m.verify_directory()?;
    candidate::publish_bytes(&m.path, &m.path.with_extension(suffix), bytes)
        .context("cannot persist WORK mirror, so no ID was issued")?;
    m.verify_directory()?;
    m.root_pin.sync_all()?;
    Ok(())
}

pub(crate) fn mirror_counter(counter: &Path, state: &DispenserState) -> Result<()> {
    if state.sequences.is_empty() {
        return Ok(());
    }
    crate::work_binding::mirror_bytes(counter, toml::to_string_pretty(state)?.as_bytes(), true)
}

/// The counter a clone that lost its own should resume: the mirror of
/// `node`, each type raised to the highest number that node has persisted in
/// the store (object names and `metadata.yaml`). `None` without a mirror
/// Git positively ignores; Git is asked before the file is read. An
/// incomplete store inventory refuses, as does a mirror with no high-water
/// at all: never infer zero.
// trace:BUG-2849 | ai:claude
fn recover(root: &Path, common: &Path, node: &str) -> Result<Option<DispenserState>> {
    let Some(m) = mirror(common, false)? else {
        return Ok(None);
    };
    if !m.ignored(MIRROR_REL)? {
        return Ok(None);
    }
    m.verify_directory()?;
    let Some(mut state) = read::<DispenserState>(&m.path)? else {
        return Ok(None);
    };
    ensure_bound(&state, node, &m.shown)?;
    let objects = root.join("objects");
    anyhow::ensure!(
        std::fs::symlink_metadata(&objects)?.is_dir(),
        "unsafe store object inventory"
    );
    let inventory = crate::object_store::list_objects_strict(&objects)?;
    let materialized: std::collections::HashSet<_> = inventory
        .iter()
        .map(|(_, path)| path.strip_prefix(root))
        .collect::<std::result::Result<_, _>>()?;
    let tracked = Mirror::git(root)
        .args(["ls-files", "-z", "--", "objects/", "metadata.yaml"])
        .output()?;
    anyhow::ensure!(tracked.status.success(), "cannot verify store inventory");
    let mut tracked_metadata = false;
    for name in tracked.stdout.split(|b| *b == 0).filter(|b| !b.is_empty()) {
        if name == b"metadata.yaml" {
            tracked_metadata = true;
        } else if name.ends_with(b".yaml") {
            anyhow::ensure!(
                materialized.contains(Path::new(std::str::from_utf8(name)?)),
                "tracked store object absent from recovery inventory: {}",
                String::from_utf8_lossy(name)
            );
        }
    }
    #[derive(Default, Deserialize)]
    #[serde(default)]
    struct MetadataIds {
        users: Vec<MetadataId>,
        teams: Vec<MetadataId>,
    }
    #[derive(Deserialize)]
    struct MetadataId {
        spec_id: Option<String>,
    }
    let metadata: MetadataIds = match crate::seat_clone_detect::read_regular_file_result_with_limit(
        &root.join("metadata.yaml"),
        16 * 1024 * 1024,
    ) {
        Ok(text) => serde_yaml::from_str(&text)?,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound && !tracked_metadata => {
            MetadataIds::default()
        }
        Err(e) => bail!("cannot read the store metadata, so recovery is refused: {e}"),
    };
    let suffix = format!("-{}", node.to_ascii_uppercase());
    let ids = inventory.into_iter().map(|(stem, _)| stem).chain(
        metadata
            .users
            .into_iter()
            .chain(metadata.teams)
            .filter_map(|row| row.spec_id),
    );
    for key in ids.filter_map(|id| crate::id_identity::IdKey::parse(&id)) {
        if let Some(prefix) = key.prefix.strip_suffix(&suffix) {
            let seq: u32 = key.seq.parse().context("unreadable issued ID sequence")?;
            let high = state.sequences.entry(prefix.to_string()).or_default();
            *high = (*high).max(seq);
        }
    }
    anyhow::ensure!(
        state.sequences.values().any(|n| *n > 0),
        "WORK counter mirror {} records no issued ID for node {node}; remove it to bind a fresh node",
        m.shown.display()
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
        merge_mirror(&counter, &mut state)?;
        let mut changed = false;
        for (typ, n) in floor {
            let e = state.sequences.entry(typ.to_ascii_uppercase()).or_insert(0);
            if *e < *n {
                *e = *n;
                changed = true;
            }
        }
        if changed {
            mirror_counter(&counter, &state)?; // trace:BUG-2849 | ai:claude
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
    crate::work_binding::bootstrap_as(root, None)
}

/// [`bootstrap`], where naming `node` is the operator's authorization for an
/// unbound clone to resume that node from its mirror. Naming it asserts that
/// the old clone has been retired and this clone owns the namespace.
// trace:BUG-2849 | ai:claude
pub fn bootstrap_as(root: &Path, node: Option<&str>) -> Result<Option<WorkBinding>> {
    #[cfg(unix)]
    crate::transport_policy::refuse_unsupported(root)?;
    if crate::allocation_authority::resolve(root)?.authoritative {
        return Ok(None);
    }
    crate::db::with_store_write_lock(root, || {
        let common = crate::allocation_authority::common_dir(root)?;
        let counter = counter_path(root)?;
        crate::BlockRegistry::with_dispense_lock(&counter, || {
            crate::git_ops::ensure_git_dir_excludes(&common, "/.aida/work-dispenser-mirror*.toml")?;
            if let Some(b) = load(root)? {
                anyhow::ensure!(
                    node.is_none_or(|n| n == b.node_id),
                    "this clone is already bound to node {}",
                    b.node_id
                );
                let state: DispenserState = match read(&counter)? {
                    Some(state) => state,
                    // trace:BUG-2849 | ai:claude
                    None => {
                        let state = recover(root, &common, &b.node_id)?
                            .context("WORK counter missing; explicit recovery required")?;
                        mirror_counter(&counter, &state)?;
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
                None => match node {
                    Some(node) => recover(root, &common, node)?.with_context(|| {
                        format!("no usable ID counter mirror for node {node}; nothing was bound")
                    })?,
                    None => DispenserState::new(IdMode::Distributed {
                        node_id: uuid::Uuid::new_v4().simple().to_string(),
                    }),
                },
            };
            let node_id = match &state.mode {
                IdMode::Distributed { node_id } => node_id.clone(),
                _ => bail!("invalid WORK counter mode"),
            };
            anyhow::ensure!(
                node.is_none_or(|n| n == node_id),
                "WORK counter names a different node"
            );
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
                mirror_counter(&counter, &state)?; // trace:BUG-2849 | ai:claude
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
        root.join(".aida").join(MIRROR_FILE)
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
        std::fs::create_dir(d.path().join("objects")).unwrap();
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
        assert!(exclude.contains("/.aida/work-dispenser-mirror*.toml\n"));
        // Counter alone lost: the kept binding resumes its mirrored counter.
        std::fs::remove_file(counter_path(d.path()).unwrap()).unwrap();
        assert_eq!(bootstrap(d.path()).unwrap().unwrap().node_id, first.node_id);
        assert_eq!(next_id(d.path()), format!("BUG-{}-004", first.node_id));
        // Counter and binding both lost, as after a new `.git`.
        lose_git_state(d.path());
        let named = bootstrap_as(d.path(), Some(&first.node_id))
            .unwrap()
            .unwrap();
        assert_eq!(named.node_id, first.node_id);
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
        bootstrap_as(d.path(), Some(&first.node_id))
            .unwrap()
            .unwrap();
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
        lose_git_state(d.path());
        std::fs::remove_file(&mirror).unwrap();
        let second = bootstrap(d.path()).unwrap().unwrap();
        assert_ne!(second.node_id, first.node_id);
        assert_eq!(next_id(d.path()), format!("BUG-{}-001", second.node_id));
    }

    /// One clone that has issued `BUG-<node>-001`, so its mirror exists.
    // trace:BUG-2849 | ai:claude
    fn issued_one() -> (tempfile::TempDir, String) {
        let d = tempfile::tempdir().unwrap();
        crate::git_ops::init(d.path()).unwrap();
        std::fs::create_dir(d.path().join("objects")).unwrap();
        let node = bootstrap(d.path()).unwrap().unwrap().node_id;
        assert_eq!(next_id(d.path()), format!("BUG-{node}-001"));
        (d, node)
    }
    fn try_next(root: &Path) -> Result<String> {
        crate::allocation_authority::dispenser(root, None)
            .unwrap()
            .next_id("BUG")
    }
    /// Lose the counter (binding kept) and report what bootstrap says.
    fn recovered(root: &Path) -> Result<Option<WorkBinding>> {
        std::fs::remove_file(counter_path(root).unwrap()).unwrap();
        bootstrap(root)
    }

    #[test]
    fn bug_2849_f1_a_failed_mirror_fails_the_dispense() {
        let (d, node) = issued_one();
        let (mirror, counter) = (mirror_of(d.path()), counter_path(d.path()).unwrap());
        let before = std::fs::read(&counter).unwrap();
        let ignore = d.path().join(".gitignore");
        std::fs::write(&ignore, "!/.aida/work-dispenser-mirror.*.toml\n").unwrap();
        let refused = try_next(d.path()).unwrap_err();
        assert!(refused
            .to_string()
            .contains("unsafe WORK mirror staging path"));
        assert_eq!(std::fs::read(&counter).unwrap(), before);
        assert_eq!(std::fs::read(&mirror).unwrap(), before);
        std::fs::remove_file(ignore).unwrap();
        if unsafe { libc::geteuid() } != 0 {
            use std::os::unix::fs::PermissionsExt;
            let dir = mirror.parent().unwrap();
            let original = std::fs::metadata(dir).unwrap().permissions();
            std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o500)).unwrap();
            let result = try_next(d.path());
            std::fs::set_permissions(dir, original).unwrap();
            assert!(result.unwrap_err().to_string().contains("no ID was issued"));
            assert_eq!(std::fs::read(&counter).unwrap(), before);
            assert_eq!(std::fs::read(&mirror).unwrap(), before);
        }
        recovered(d.path()).unwrap();
        assert_eq!(next_id(d.path()), format!("BUG-{node}-002"));
    }

    #[test]
    fn bug_2849_f2_separate_git_dir_mirrors_into_its_work_tree() {
        for name in ["meta.git", ".git"] {
            let d = tempfile::tempdir().unwrap();
            let (git, tree) = (d.path().join(name), d.path().join("tree"));
            let out = crate::test_git::git_command()
                .args(["init", "-q", "-b", "aida-store", "--separate-git-dir"])
                .args([&git, &tree])
                .output()
                .unwrap();
            assert!(out.status.success());
            std::fs::create_dir(tree.join("objects")).unwrap();
            let node = bootstrap(&tree).unwrap().unwrap().node_id;
            assert_eq!(next_id(&tree), format!("BUG-{node}-001"));
            assert!(mirror_of(&tree).is_file());
            assert!(!mirror_of(d.path()).exists());
            assert_eq!(recovered(&tree).unwrap().unwrap().node_id, node);
            assert_eq!(next_id(&tree), format!("BUG-{node}-002"));
        }
    }

    #[test]
    fn bug_2849_f4_metadata_ids_raise_the_recovered_floor() {
        let (d, node) = issued_one();
        let meta = format!(
            "users:\n- spec_id: $USER-{node}-020\n  name: $USER-{node}-900\nteams:\n- spec_id: $TEAM-{node}-030\n"
        );
        std::fs::write(d.path().join("metadata.yaml"), meta).unwrap();
        recovered(d.path()).unwrap();
        let provider = crate::allocation_authority::dispenser(d.path(), None).unwrap();
        assert_eq!(provider.next("$USER").unwrap(), 21);
        assert_eq!(provider.next("$TEAM").unwrap(), 31);
    }

    #[test]
    fn bug_2849_f5_an_incomplete_object_listing_refuses_recovery() {
        let (d, _) = issued_one();
        std::os::unix::fs::symlink(d.path(), d.path().join("objects/BUG")).unwrap();
        assert!(recovered(d.path()).is_err());
        assert!(!counter_path(d.path()).unwrap().exists());
    }

    #[test]
    fn bug_2849_f5_an_absent_tracked_object_refuses_recovery() {
        let (d, node) = issued_one();
        let path = crate::object_store::relative_object_path(&format!("BUG-{node}-020")).unwrap();
        let object = d.path().join(&path);
        std::fs::create_dir_all(object.parent().unwrap()).unwrap();
        std::fs::write(&object, "fixture").unwrap();
        let out = crate::test_git::git_command()
            .arg("-C")
            .arg(d.path())
            .args(["add", "--", &path])
            .output()
            .unwrap();
        assert!(out.status.success());
        std::fs::remove_file(object).unwrap();
        let error = recovered(d.path()).unwrap_err();
        assert!(error.to_string().contains("tracked store object absent"));
        assert!(!counter_path(d.path()).unwrap().exists());
    }

    #[test]
    fn bug_2849_f6_a_mirror_git_does_not_ignore_is_not_trusted() {
        let (d, _) = issued_one();
        std::fs::write(
            d.path().join(".gitignore"),
            "!/.aida/work-dispenser-mirror.toml\n",
        )
        .unwrap();
        let refused = format!("{:#}", recovered(d.path()).unwrap_err());
        assert!(refused.contains("explicit recovery required"), "{refused}");
        assert!(!counter_path(d.path()).unwrap().exists());
    }

    #[test]
    fn bug_2849_f6_a_git_policy_refusal_is_not_an_empty_index() {
        let (d, node) = issued_one();
        let common = crate::allocation_authority::common_dir(d.path()).unwrap();
        std::fs::write(d.path().join(crate::seat_clone_detect::MARKER_RELATIVE), "").unwrap();
        let error = recover(d.path(), &common, &node).unwrap_err();
        assert!(error.to_string().contains("tracking probe failed"));
    }

    #[test]
    fn bug_2849_f7_automatic_bootstrap_never_adopts_a_copied_mirror() {
        let (a, node) = issued_one();
        let b = tempfile::tempdir().unwrap();
        crate::git_ops::init(b.path()).unwrap();
        std::fs::create_dir(b.path().join(".aida")).unwrap();
        std::fs::copy(mirror_of(a.path()), mirror_of(b.path())).unwrap();
        let fresh = bootstrap(b.path()).unwrap().unwrap().node_id;
        assert_ne!(fresh, node);
        assert!(try_next(b.path()).is_err());
    }

    #[test]
    fn bug_2849_f8_linked_exclude_or_runtime_dir_refuses_the_write() {
        let (d, _) = issued_one();
        let outside = tempfile::tempdir().unwrap();
        let exclude = d.path().join(".git/info/exclude");
        std::fs::rename(&exclude, outside.path().join("rules")).unwrap();
        std::os::unix::fs::symlink(outside.path().join("rules"), &exclude).unwrap();
        assert!(try_next(d.path()).is_err());
        std::fs::remove_file(&exclude).unwrap();
        std::fs::remove_dir_all(d.path().join(".aida")).unwrap();
        std::os::unix::fs::symlink(outside.path(), d.path().join(".aida")).unwrap();
        assert!(try_next(d.path()).is_err());
        assert_eq!(std::fs::read_dir(outside.path()).unwrap().count(), 1);
    }

    #[test]
    fn bug_2849_f9_an_unreadable_exclude_is_kept_and_reported() {
        let (d, _) = issued_one();
        let exclude = d.path().join(".git/info/exclude");
        std::fs::write(&exclude, b"\xff-latin1-pattern\n").unwrap();
        assert!(try_next(d.path()).is_err());
        assert_eq!(std::fs::read(&exclude).unwrap(), b"\xff-latin1-pattern\n");
    }

    #[test]
    fn bug_2849_f10_f12_prepared_mirror_is_sealed_and_keeps_evidence() {
        let (d, _) = issued_one();
        candidate::with_unspent(d.path(), |c| {
            c.dispenser().next("BUG")?;
            let sealed = c.seal()?;
            assert!(sealed.private_artifacts().any(|(n, _)| n == MIRROR_REL));
            sealed.apply()
        })
        .unwrap();
        let old = std::fs::read(mirror_of(d.path())).unwrap();
        assert_eq!(old, std::fs::read(counter_path(d.path()).unwrap()).unwrap());
        lose_git_state(d.path());
        let err = candidate::with_unspent(d.path(), |c| {
            c.dispenser().next("BUG")?;
            c.seal()?.apply()
        })
        .unwrap_err();
        assert!(err.to_string().contains("aida node acquire"));
        assert_eq!(std::fs::read(mirror_of(d.path())).unwrap(), old);
        assert!(load(d.path()).unwrap().is_none());
    }

    #[test]
    fn bug_2849_f12_prepared_retry_respects_a_newer_mirror() {
        let (d, _) = issued_one();
        let counter = counter_path(d.path()).unwrap();
        let first = std::fs::read(&counter).unwrap();
        try_next(d.path()).unwrap();
        // Simulate an interrupted publish: reservation is durable, Git state lags.
        std::fs::write(&counter, first).unwrap();
        std::fs::remove_file(counter.with_file_name(BINDING_FILE)).unwrap();
        candidate::with_unspent(d.path(), |c| {
            assert_eq!(c.dispenser().next("BUG")?, 3);
            c.seal()?.apply()
        })
        .unwrap();
        assert_eq!(
            std::fs::read(mirror_of(d.path())).unwrap(),
            std::fs::read(counter).unwrap()
        );
    }

    /// A mirror Git tracks is never read (malformed here) and never written.
    #[test]
    fn bug_2849_f11_a_tracked_mirror_is_neither_read_nor_overwritten() {
        let d = tempfile::tempdir().unwrap();
        crate::git_ops::init(d.path()).unwrap();
        std::fs::create_dir(d.path().join(".aida")).unwrap();
        std::fs::write(mirror_of(d.path()), "not toml").unwrap();
        let out = crate::test_git::git_command()
            .arg("-C")
            .arg(d.path())
            .args(["add", "-f", ".aida"])
            .output()
            .unwrap();
        assert!(out.status.success());
        bootstrap(d.path()).unwrap().unwrap();
        let refused = format!("{:#}", try_next(d.path()).unwrap_err());
        assert!(refused.contains("tracked or not ignored"), "{refused}");
        assert_eq!(std::fs::read(mirror_of(d.path())).unwrap(), b"not toml");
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
