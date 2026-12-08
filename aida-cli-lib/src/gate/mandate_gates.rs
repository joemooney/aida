//! STORY-1700 (ADR-77): the human gates a drive mandate never acts past.
//!
//! `[mandate.human_gates] ops = [...]` lists the actions that stay human
//! even under a mandate; it is empty by default (gates are opt-in). Agents
//! must not be able to loosen them (R1), so the layers are:
//!
//! - the COMMITTED layer, read from `.aida/config.toml` at `origin/main`.
//!   Only confirmed absence permits fallback to the tracking branch named
//!   by `origin/HEAD`, which local remote-tracking ref writers control;
//! - the OPERATOR layer, `~/.aida/config.toml`.
//!
//! The result is their union: a layer can only add gates. An unreadable
//! committed layer is an `Err`, which every caller treats as "every op
//! gated" (fail closed). [`GATE_PROTECTED_PATHS`] names the files a PR may
//! not touch and still ship under a mandate; `protected_paths = [...]` in
//! either layer adds to it, never removes from it (STORY-1888).
// trace:STORY-1700 | ai:claude
// mandate-gate

use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;
use std::path::Path;

/// An action a human gate can keep human.
// trace:STORY-1700 | ai:claude
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub(crate) enum GateOp {
    Ship,
    SketchSignoff,
    Dispatch,
    /// Listed so an operator can state it; drive never clears holds.
    HoldClear,
    /// The drive tick's restart of a crashed relay.
    // trace:STORY-1706 | ai:claude
    RelayRestart,
}

impl GateOp {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::Ship => "ship",
            Self::SketchSignoff => "sketch-signoff",
            Self::Dispatch => "dispatch",
            Self::HoldClear => "hold-clear",
            Self::RelayRestart => "relay-restart",
        }
    }

    fn parse(raw: &str) -> Option<Self> {
        [
            Self::Ship,
            Self::SketchSignoff,
            Self::Dispatch,
            Self::HoldClear,
            Self::RelayRestart,
        ]
        .into_iter()
        .find(|op| op.as_str() == raw.trim())
    }
}

/// The union of both layers.
// trace:STORY-1700 | ai:claude
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct HumanGates {
    pub ops: BTreeSet<GateOp>,
    /// `[mandate.drive] max_actions_per_tick`, honoured from the operator
    /// layer only.
    pub max_actions_per_tick: Option<usize>,
    /// The floor plus both layers' `protected_paths` (STORY-1888).
    pub protected: ProtectedPaths,
}

impl HumanGates {
    pub(crate) fn gates(&self, op: GateOp) -> bool {
        self.ops.contains(&op)
    }

    pub(crate) fn describe(&self) -> String {
        if self.ops.is_empty() {
            "none".into()
        } else {
            self.ops
                .iter()
                .map(|op| op.as_str())
                .collect::<Vec<_>>()
                .join(", ")
        }
    }
}

/// One parsed layer.
#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct GateLayer {
    pub ops: BTreeSet<GateOp>,
    pub max_actions_per_tick: Option<usize>,
    /// `[mandate.human_gates] protected_paths`, validated by
    /// [`parse_protected_entry`].
    pub protected_paths: BTreeSet<String>,
}

/// Parse the `[mandate]` table of one config layer. An unknown op, an
/// unknown key under `[mandate]`, `[mandate.human_gates]` or `[mandate.drive]`,
/// or a mistyped value is an error.
// trace:STORY-1700 | ai:claude
pub(crate) fn parse_layer(text: &str, source: &str) -> Result<GateLayer> {
    let value: toml::Value =
        toml::from_str(text).with_context(|| format!("{source} is not valid TOML"))?;
    let mut layer = GateLayer::default();
    let Some(mandate) = value.get("mandate") else {
        return Ok(layer);
    };
    let mandate = mandate
        .as_table()
        .with_context(|| format!("{source}: [mandate] must be a table"))?;
    for (key, section) in mandate {
        let table = section
            .as_table()
            .with_context(|| format!("{source}: [mandate.{key}] must be a table"))?;
        match key.as_str() {
            "human_gates" => {
                for (k, v) in table {
                    match k.as_str() {
                        "ops" => {
                            let ops = v.as_array().with_context(|| {
                                format!("{source}: [mandate.human_gates] ops must be a list")
                            })?;
                            for op in ops {
                                let raw = op.as_str().with_context(|| {
                                    format!(
                                        "{source}: [mandate.human_gates] ops holds a non-string"
                                    )
                                })?;
                                let Some(op) = GateOp::parse(raw) else {
                                    bail!(
                                        "{source}: [mandate.human_gates] unknown op `{raw}` (known: ship, sketch-signoff, dispatch, hold-clear, relay-restart)"
                                    );
                                };
                                layer.ops.insert(op);
                            }
                        }
                        // trace:STORY-1888 | ai:claude
                        "protected_paths" => {
                            let entries = v.as_array().with_context(|| {
                                format!(
                                    "{source}: [mandate.human_gates] protected_paths must be a list"
                                )
                            })?;
                            for entry in entries {
                                let raw = entry.as_str().with_context(|| {
                                    format!(
                                        "{source}: [mandate.human_gates] protected_paths holds a non-string"
                                    )
                                })?;
                                let entry = parse_protected_entry(raw).with_context(|| {
                                    format!(
                                        "{source}: [mandate.human_gates] protected_paths entry `{raw}`"
                                    )
                                })?;
                                layer.protected_paths.insert(entry);
                            }
                        }
                        other => bail!("{source}: [mandate.human_gates] unknown key `{other}`"),
                    }
                }
            }
            "drive" => {
                for (k, v) in table {
                    match k.as_str() {
                        "max_actions_per_tick" => {
                            let n = v.as_integer().filter(|n| *n > 0).with_context(|| {
                                format!(
                                    "{source}: [mandate.drive] max_actions_per_tick must be a positive integer"
                                )
                            })?;
                            layer.max_actions_per_tick = Some(n as usize);
                        }
                        other => bail!("{source}: [mandate.drive] unknown key `{other}`"),
                    }
                }
            }
            other => bail!("{source}: unknown table [mandate.{other}]"),
        }
    }
    Ok(layer)
}

/// The union of the two layers. Only the operator layer sets the budget.
// trace:STORY-1700 | ai:claude
pub(crate) fn union(committed: GateLayer, operator: GateLayer) -> HumanGates {
    let mut ops = committed.ops;
    ops.extend(operator.ops);
    let mut protected = ProtectedPaths::floor();
    protected.extend(PathSource::Committed, committed.protected_paths);
    protected.extend(PathSource::Operator, operator.protected_paths);
    HumanGates {
        ops,
        max_actions_per_tick: operator.max_actions_per_tick,
        protected,
    }
}

pub(crate) const COMMITTED_REF: &str = "refs/remotes/origin/main";
const CONFIG_PATH: &str = ".aida/config.toml";

// trace:BUG-2841 | ai:codex
pub(crate) fn committed_tip(project_root: &Path) -> Result<String> {
    if let Some(commit) = checked_commit(project_root, COMMITTED_REF)? {
        return Ok(commit);
    }
    check_main_missing(project_root)?;
    let mut cmd = aida_core::git_ops::host_git_command(project_root);
    cmd.args([
        "config",
        "--get-regexp",
        r"^(extensions\.partialclone|remote\..*\.(promisor|partialclonefilter))$",
    ]);
    let context = "origin/main is missing and the default branch requires a full clone";
    let config = crate::gate::kernel_deps::local_output(cmd).context(context)?;
    if config.status.code() != Some(1) {
        bail!("{context} (partial-clone config check: {})", config.status);
    }

    let default_tip = || {
        let mut cmd = aida_core::git_ops::host_git_command(project_root);
        cmd.args(["symbolic-ref", "--quiet", "refs/remotes/origin/HEAD"]);
        let head =
            crate::gate::kernel_deps::local_output(cmd).context("cannot read origin/HEAD")?;
        let reference = std::str::from_utf8(head.stdout.strip_suffix(b"\n").unwrap_or(b""))?;
        if !head.status.success()
            || !matches!(reference.strip_prefix("refs/remotes/origin/"), Some(branch) if !branch.is_empty() && branch != "HEAD")
        {
            bail!("origin/HEAD does not name an origin tracking branch");
        }
        checked_commit(project_root, reference)?
            .with_context(|| format!("cannot verify {reference}"))
    };
    let commit = default_tip().map_err(|err| anyhow::anyhow!(
        "origin/main is missing and the default branch could not be used: {err:#}; refresh with `git remote set-head origin -a`"
    ))?;
    check_main_missing(project_root)?;
    Ok(commit)
}

fn check_main_missing(project_root: &Path) -> Result<()> {
    let mut cmd = aida_core::git_ops::host_git_command(project_root);
    cmd.args(["show-ref", "--exists", COMMITTED_REF]);
    let out = crate::gate::kernel_deps::local_output(cmd).context("git show-ref failed")?;
    let status = out.status;
    match status.code() {
        code if confirmed_missing(code) => Ok(()),
        Some(0) => bail!("origin/main appeared while checking the default branch; retry"),
        _ => bail!("cannot prove origin/main is missing ({status}); need Git 2.43+"),
    }
}

pub(super) fn confirmed_missing(code: Option<i32>) -> bool {
    code == Some(2)
}

fn checked_commit(project_root: &Path, reference: &str) -> Result<Option<String>> {
    let mut cmd = aida_core::git_ops::host_git_command(project_root);
    cmd.args(["show-ref", "--verify", "--hash", "--", reference]);
    let found = crate::gate::kernel_deps::local_output(cmd).context("git failed to run")?;
    // --verify uses 128 for both missing and broken refs.
    if found.status.code() == Some(128) {
        return Ok(None);
    }
    if !found.status.success() {
        bail!("cannot verify {reference} ({})", found.status);
    }
    let commit = std::str::from_utf8(&found.stdout)?.trim_end_matches('\n');
    let mut cmd = aida_core::git_ops::host_git_command(project_root);
    cmd.args(["cat-file", "-t", commit]);
    let object = crate::gate::kernel_deps::local_output(cmd).context("git failed to run")?;
    if !object.status.success() || object.stdout != b"commit\n" {
        bail!("{reference} does not name an available commit");
    }
    Ok(Some(commit.to_owned()))
}

/// The committed layer at the checked tip. `Err` when the ref
/// cannot be read; a ref whose tree has no config file is an empty layer.
// trace:STORY-1700 | ai:claude
pub(crate) fn committed_layer(project_root: &Path) -> Result<GateLayer> {
    committed_layer_at(project_root, &committed_tip(project_root)?)
}

// trace:TASK-3653 | ai:codex
fn committed_layer_at(project_root: &Path, revision: &str) -> Result<GateLayer> {
    let mut cmd = aida_core::git_ops::host_git_command(project_root);
    cmd.args(["ls-tree", "--name-only", revision, "--", CONFIG_PATH]);
    let listed = crate::gate::kernel_deps::local_output(cmd).context("git failed to run")?;
    if !listed.status.success() {
        bail!(
            "cannot list {revision}:{CONFIG_PATH}: {}",
            String::from_utf8_lossy(&listed.stderr).trim()
        );
    }
    if String::from_utf8_lossy(&listed.stdout).trim().is_empty() {
        return Ok(GateLayer::default());
    }
    let text = crate::history::git_show_blob(project_root, revision, CONFIG_PATH)?;
    parse_layer(&text, &format!("{revision}:{CONFIG_PATH}"))
}

/// The operator layer: `~/.aida/config.toml`; absent = empty.
// trace:STORY-1700 | ai:claude
pub(crate) fn operator_layer() -> Result<GateLayer> {
    let home = crate::gate::kernel_deps::aida_home_dir()
        .context("cannot locate the user's home directory")?;
    let path = home.join(".aida").join("config.toml");
    // SAFETY: geteuid only reads the current process credentials.
    self::operator_layer_at(&path, unsafe { libc::geteuid() })
}

// trace:TASK-3653 | ai:codex
fn operator_layer_at(path: &Path, euid: u32) -> Result<GateLayer> {
    use std::io::{ErrorKind, Read};
    use std::os::unix::fs::{MetadataExt, OpenOptionsExt};

    const LIMIT: u64 = 1024 * 1024;
    match path.symlink_metadata() {
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(GateLayer::default()),
        result => result.with_context(|| format!("cannot inspect {}", path.display()))?,
    };
    let resolved = match path.canonicalize() {
        Err(e) if e.kind() == ErrorKind::NotFound => {
            let target = path
                .read_link()
                .with_context(|| format!("cannot resolve {}", path.display()))?;
            let target = path.with_file_name(target);
            bail!("{} -> {}: target missing", path.display(), target.display());
        }
        result => result.with_context(|| format!("cannot resolve {}", path.display()))?,
    };
    let source = format!("{} -> {}", path.display(), resolved.display());
    let file = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK | libc::O_NOFOLLOW)
        .open(&resolved)
        .map_err(|e| anyhow::anyhow!("{source}: {e}"))?;
    let md = file
        .metadata()
        .map_err(|e| anyhow::anyhow!("{source}: {e}"))?;
    anyhow::ensure!(md.is_file(), "{source}: not a regular file");
    anyhow::ensure!(
        md.uid() == euid,
        "{source}: owned by uid {}, expected {euid}",
        md.uid()
    );
    anyhow::ensure!(md.mode() & 0o022 == 0, "{source}: group- or other-writable");
    anyhow::ensure!(md.len() <= LIMIT, "{source}: exceeds 1 MiB");
    #[cfg(test)]
    if let Some(grow) = BEFORE_OPERATOR_READ.take() {
        grow();
    }
    let mut text = String::new();
    file.take(LIMIT + 1)
        .read_to_string(&mut text)
        .map_err(|e| anyhow::anyhow!("{source}: {e}"))?;
    anyhow::ensure!(text.len() as u64 <= LIMIT, "{source}: exceeds 1 MiB");
    parse_layer(&text, &source)
}

#[cfg(test)]
thread_local! {
    static BEFORE_OPERATOR_READ: std::cell::Cell<Option<Box<dyn FnOnce()>>> = const { std::cell::Cell::new(None) };
}

#[cfg(test)]
#[test]
// trace:TASK-3653 | ai:codex
fn task3653_operator_symlink_validates_opened_target() {
    use std::os::unix::fs::{symlink, MetadataExt, PermissionsExt};
    let dir = tempfile::tempdir().unwrap();
    let target = dir.path().join("dotfile");
    let link = dir.path().join("config.toml");
    let uid = dir.path().metadata().unwrap().uid();
    assert_eq!(operator_layer_at(&link, uid).unwrap(), GateLayer::default());
    symlink("dotfile", &link).unwrap();
    assert_eq!(
        operator_layer_at(&link, uid).unwrap_err().to_string(),
        format!("{} -> {}: target missing", link.display(), target.display())
    );
    std::fs::write(&target, "[mandate.human_gates]\nops = ['ship']").unwrap();
    std::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o600)).unwrap();
    assert!(operator_layer_at(&link, uid)
        .unwrap()
        .ops
        .contains(&GateOp::Ship));
    let refused = |uid, reason: &str| {
        let err = operator_layer_at(&link, uid).unwrap_err().to_string();
        assert!(
            err.contains(target.to_str().unwrap()) && err.contains(reason),
            "{err}"
        );
    };
    let mut padded = std::fs::read(&target).unwrap();
    padded.extend_from_slice(b"\n#");
    padded.resize(1024 * 1024, b'x');
    std::fs::write(&target, &padded).unwrap();
    assert!(operator_layer_at(&link, uid)
        .unwrap()
        .ops
        .contains(&GateOp::Ship));
    std::fs::write(&target, &padded[..padded.len() - 1]).unwrap();
    let growing = target.clone();
    BEFORE_OPERATOR_READ.set(Some(Box::new(move || {
        use std::io::Write;
        // The first extra byte is valid UTF-8. An uncapped read reaches 0xff.
        std::fs::OpenOptions::new()
            .append(true)
            .open(growing)
            .unwrap()
            .write_all(&[b'x', b'x', 0xff])
            .unwrap();
    })));
    refused(uid, "exceeds 1 MiB");
    padded.push(b'x');
    std::fs::write(&target, padded).unwrap();
    refused(uid, "exceeds 1 MiB");
    refused(uid ^ 1, "owned by uid");
    std::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o620)).unwrap();
    refused(uid, "group- or other-writable");
    std::fs::remove_file(&target).unwrap();
    assert!(std::process::Command::new("mkfifo")
        .arg(&target)
        .status()
        .unwrap()
        .success());
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || tx.send(operator_layer_at(&link, uid)).unwrap());
    let err = rx
        .recv_timeout(std::time::Duration::from_secs(5))
        .expect("FIFO open blocked")
        .unwrap_err();
    assert!(err.to_string().contains("not a regular file"));
}

/// Both layers, unioned. `Err` = treat every op as gated.
// trace:STORY-1700 | ai:claude
pub(crate) fn load_human_gates(project_root: &Path) -> Result<HumanGates> {
    Ok(union(committed_layer(project_root)?, operator_layer()?))
}

// trace:TASK-3653 | ai:codex
pub(crate) fn load_human_gates_at(repo: &Path, tip: &str) -> Result<HumanGates> {
    let mut cmd = aida_core::git_ops::host_git_command(repo);
    cmd.args(["rev-parse", "--verify", "--quiet"])
        .arg(format!("{tip}^{{commit}}"));
    let has_ref = crate::gate::kernel_deps::local_output(cmd).context("git failed to run")?;
    if !has_ref.status.success() {
        bail!("no {tip} ref to read the committed gate layer from");
    }
    human_gates_from_commit(repo, tip)
}

// trace:BUG-2841 | ai:codex
pub(crate) fn human_gates_from_commit(repo: &Path, tip: &str) -> Result<HumanGates> {
    Ok(union(committed_layer_at(repo, tip)?, operator_layer()?))
}

/// Why `op` is gated, if it is. `Err` gates everything.
// trace:STORY-1700 | ai:claude
pub(crate) fn gate_reason(
    gates: &std::result::Result<HumanGates, String>,
    op: GateOp,
) -> Option<String> {
    match gates {
        Err(why) => Some(format!("gate config unreadable: {why}")),
        Ok(g) if g.gates(op) => Some(format!(
            "`{}` is listed in [mandate.human_gates]",
            op.as_str()
        )),
        Ok(_) => None,
    }
}

/// Files a PR may not change and still ship under a mandate (R1, condition
/// C1). `.aida/config.toml` counts whole: the gate table lives in it and a
/// path filter cannot see which table a hunk touches. This floor is never
/// read from config, so no layer can shrink it (STORY-1888).
// trace:STORY-1700 | ai:claude
// trace:STORY-1889 | ai:agy
pub(crate) const GATE_PROTECTED_PATHS: &[&str] = &[
    ".aida/config.toml",
    // Gate authority, code and its tests together (STORY-1889).
    "aida-cli-lib/src/gate/",
    "aida-cli-lib/src/admission_owner.rs",
    "aida-cli-lib/src/advisor_code_gate.rs",
    "aida-cli-lib/src/team_cmd.rs",
    // The drift ratchet that keeps this list complete (STORY-1888 C1).
    "aida-cli-lib/src/tests/story_1888_gate_paths_tests.rs",
];

/// STORY-1889: functions whose NAME reads as gate authority but which decide
/// no ship, merge, hold, verdict or seat outcome: `(path, fn, reason)`. The
/// drift ratchet skips exactly these functions, so a new matching function
/// in the same file is still caught. Shrink-only: an entry whose function no
/// longer exists, or no longer matches, fails the ratchet. Growing it needs
/// a human merge (this file is on the floor).
// trace:STORY-1889 | ai:claude
pub(crate) const NOT_GATE_AUTHORITY: &[(&str, &str, &str)] = &[
    (
        "aida-core/src/git_ops.rs",
        "merge_gate",
        "assigns agreed store ids on merge; no ship or merge authority",
    ),
    (
        "aida-cli-lib/src/human.rs",
        "pr_review_decision",
        "classifies a PR's review state for the awaiting view; display only",
    ),
    (
        "aida-cli-lib/src/status_prs.rs",
        "detect_pr_review_decision",
        "probes the forge's review decision for display",
    ),
    (
        "aida-cli-lib/src/leases.rs",
        "review_source_branch_conflict_decision",
        "lease coexistence on reviewer pickup; reviewer independence is decided by identity in review_authority.rs",
    ),
    (
        "aida-cli-lib/src/session_start.rs",
        "review_pickup_conflict_decision",
        "lease coexistence on reviewer pickup; reviewer independence is decided by identity in review_authority.rs",
    ),
    (
        "aida-cli-lib/src/pr_cmd/mod.rs",
        "pr_head_sha_for_merge_gate",
        "reads the PR head sha from the forge; the gate that uses it lives in gate/",
    ),
];

/// Where a protected path comes from, strongest first.
// trace:STORY-1888 | ai:claude
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum PathSource {
    BuiltIn,
    Committed,
    Operator,
}

impl PathSource {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::BuiltIn => "built-in",
            Self::Committed => "origin/main:.aida/config.toml",
            Self::Operator => "~/.aida/config.toml",
        }
    }
}

/// One protected entry: an exact path, or a directory prefix ending in `/`.
// trace:STORY-1888 | ai:claude
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ProtectedEntry {
    pub pattern: String,
    pub source: PathSource,
}

impl ProtectedEntry {
    /// Match on a path-component boundary: `foo/` matches `foo/x.rs` and
    /// never `foobar/x.rs` or `foo`; an entry without a trailing `/` matches
    /// the exact path and any file under that directory (`foo/x.rs`), never
    /// `foobar/x.rs` or `bar.rs.bak` (TASK-2299).
    // trace:TASK-2168 trace:TASK-2299 | ai:agy
    fn matches(&self, path: &str) -> bool {
        if self.pattern.ends_with('/') {
            path.starts_with(&self.pattern)
        } else {
            path == self.pattern
                || path
                    .strip_prefix(&self.pattern)
                    .is_some_and(|rest| rest.starts_with('/'))
        }
    }
}

/// The effective protected set: the floor, then each layer's additions.
/// There is no way to remove an entry, and the floor is always seeded first,
/// so a layer listing a floor path leaves it `BuiltIn`.
// trace:STORY-1888 | ai:claude
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ProtectedPaths {
    entries: Vec<ProtectedEntry>,
}

impl Default for ProtectedPaths {
    fn default() -> Self {
        Self::floor()
    }
}

impl ProtectedPaths {
    pub(crate) fn floor() -> Self {
        Self {
            entries: GATE_PROTECTED_PATHS
                .iter()
                .map(|p| ProtectedEntry {
                    pattern: (*p).to_string(),
                    source: PathSource::BuiltIn,
                })
                .collect(),
        }
    }

    /// The floor, shared (for callers and tests that need a `'static` set).
    pub(crate) fn floor_ref() -> &'static Self {
        static FLOOR: std::sync::OnceLock<ProtectedPaths> = std::sync::OnceLock::new();
        FLOOR.get_or_init(Self::floor)
    }

    pub(crate) fn extend(
        &mut self,
        source: PathSource,
        patterns: impl IntoIterator<Item = String>,
    ) {
        for pattern in patterns {
            if !self.entries.iter().any(|e| e.pattern == pattern) {
                self.entries.push(ProtectedEntry { pattern, source });
            }
        }
    }

    pub(crate) fn entries(&self) -> &[ProtectedEntry] {
        &self.entries
    }

    /// The protected set of a gate load; an unreadable load still checks
    /// the floor (fail closed).
    pub(crate) fn of<E>(gates: &std::result::Result<HumanGates, E>) -> Self {
        gates
            .as_ref()
            .map(|g| g.protected.clone())
            .unwrap_or_else(|_| Self::floor())
    }

    pub(crate) fn to_json(&self) -> serde_json::Value {
        self.entries
            .iter()
            .map(|e| serde_json::json!({ "path": e.pattern, "source": e.source.as_str() }))
            .collect()
    }
}

/// Validate one `protected_paths` entry: a relative, forward-slash path with
/// no `..` segment and no glob characters. A leading `./` is dropped.
// trace:STORY-1888 | ai:claude
pub(crate) fn parse_protected_entry(raw: &str) -> Result<String> {
    let entry = raw.trim();
    let entry = entry.strip_prefix("./").unwrap_or(entry);
    if entry.is_empty() || entry == "/" {
        bail!("is empty");
    }
    if entry.starts_with('/') || entry.contains(':') {
        bail!("must be relative to the repository root");
    }
    if entry.contains('\\') {
        bail!("must use `/` separators");
    }
    if entry.contains(['*', '?', '[', ']']) {
        bail!("globs are not supported; use an exact path or a `dir/` prefix");
    }
    // At most one trailing `/` marks a prefix; `foo//` keeps an empty
    // segment and is refused (it could never match a normalised path).
    if entry
        .strip_suffix('/')
        .unwrap_or(entry)
        .split('/')
        .any(|seg| seg.is_empty() || seg == "." || seg == "..")
    {
        bail!("has an empty, `.` or `..` segment");
    }
    Ok(entry.to_string())
}

/// The protected entry a PR path hits.
// trace:STORY-1888 | ai:claude
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct GateMatch {
    pub path: String,
    pub entry: String,
    pub source: PathSource,
}

impl GateMatch {
    /// "`path`, protected by `entry` (source)", for refusal messages.
    pub(crate) fn describe(&self) -> String {
        if self.entry == self.path {
            format!("`{}` (protected, {})", self.path, self.source.as_str())
        } else {
            format!(
                "`{}`, protected by `{}` ({})",
                self.path,
                self.entry,
                self.source.as_str()
            )
        }
    }
}

/// The first path in `paths` that `protected` covers, if any.
// trace:STORY-1700 | ai:claude
// trace:STORY-1888 | ai:claude
pub(crate) fn touches_gates(paths: &[String], protected: &ProtectedPaths) -> Option<GateMatch> {
    paths
        .iter()
        .map(|p| p.trim().trim_start_matches("./"))
        .find_map(|p| {
            protected
                .entries
                .iter()
                .find(|e| e.matches(p))
                .map(|e| GateMatch {
                    path: p.to_string(),
                    entry: e.pattern.clone(),
                    source: e.source,
                })
        })
}

#[cfg(test)]
#[path = "../tests/story_1888_gate_paths_tests.rs"]
mod story_1888_gate_paths_tests;
