//! STORY-1700 (ADR-77): the human gates a drive mandate never acts past.
//!
//! `[mandate.human_gates] ops = [...]` lists the actions that stay human
//! even under a mandate; it is empty by default (gates are opt-in). Agents
//! must not be able to loosen them (R1), so the layers are:
//!
//! - the COMMITTED layer, read from the `origin/main` blob (or an operator-selected ref) of
//!   `.aida/config.toml` — never the working tree, so an edit on a branch or
//!   an uncommitted edit in the main checkout changes nothing;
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
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::process::Command;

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
    pub named_ref: Option<String>,
}

impl HumanGates {
    pub(crate) fn gates(&self, op: GateOp) -> bool {
        self.ops.contains(&op)
    }

    pub(crate) fn describe(&self) -> String {
        let ops = if self.ops.is_empty() {
            "none".into()
        } else {
            self.ops
                .iter()
                .map(|op| op.as_str())
                .collect::<Vec<_>>()
                .join(", ")
        };
        format!("{ops}{}", self.committed_ref_note())
    }

    pub(crate) fn committed_ref_note(&self) -> String {
        self.named_ref
            .as_ref()
            .map(|name| format!(" (committed gates from {name})"))
            .unwrap_or_default()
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
    // Only mandate branch selection consumes this setting.
    gate_branches: Option<std::result::Result<BTreeMap<String, String>, String>>,
}

/// Parse the `[mandate]` table of one config layer. An unknown op, an
/// unknown key under `[mandate]`, `[mandate.human_gates]` or `[mandate.drive]`,
/// or a mistyped value is an error.
// trace:STORY-1700 | ai:claude
pub(crate) fn parse_layer(text: &str, source: &str) -> Result<GateLayer> {
    let value: toml::Value =
        toml::from_str(text).with_context(|| format!("{source} is not valid TOML"))?;
    parse_mandate(&value, source)
}

fn parse_mandate(value: &toml::Value, source: &str) -> Result<GateLayer> {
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
    union_at_ref(committed, operator, None)
}

fn union_at_ref(
    committed: GateLayer,
    operator: GateLayer,
    named_ref: Option<String>,
) -> HumanGates {
    let mut ops = committed.ops;
    ops.extend(operator.ops);
    let mut protected = ProtectedPaths::floor();
    let source = named_ref.as_ref().map_or(PathSource::Committed, |name| {
        PathSource::NamedCommitted(format!("{name}:{CONFIG_PATH}"))
    });
    protected.extend(source, committed.protected_paths);
    protected.extend(PathSource::Operator, operator.protected_paths);
    HumanGates {
        ops,
        max_actions_per_tick: operator.max_actions_per_tick,
        protected,
        named_ref,
    }
}

pub(crate) const COMMITTED_REF: &str = "refs/remotes/origin/main";
const CONFIG_PATH: &str = ".aida/config.toml";

/// Committed gate reads and held-PR diffs use the project root and the builder's
/// Git settings. Local grafts, replacement objects and a shallow file can't
/// change the history; Git fails if a commit it needs is really missing.
// trace:BUG-2841 | ai:codex
pub(in crate::gate) fn gate_git_command(root: &Path) -> Command {
    let mut cmd = aida_core::git_ops::host_git_command(root);
    scrub_inherited_git_env(&mut cmd);
    cmd.env("GIT_TERMINAL_PROMPT", "0");
    cmd.env("GIT_NO_REPLACE_OBJECTS", "1");
    cmd.env("GIT_GRAFT_FILE", "/dev/null");
    cmd.env("GIT_SHALLOW_FILE", ""); // Empty: use no shallow file.
    cmd
}

fn scrub_inherited_git_env(cmd: &mut Command) {
    // Keep fetch limits. Git verifies fetched objects against their hashes.
    for (key, _) in aida_core::exec_context::Environment::capture().to_pairs() {
        if key.as_encoded_bytes().starts_with(b"GIT_")
            && !matches!(
                key.as_encoded_bytes(),
                b"GIT_ALLOW_PROTOCOL" | b"GIT_NO_LAZY_FETCH" | b"GIT_PROTOCOL_FROM_USER"
            )
            && !cmd.get_envs().any(|(name, _)| name == key)
        {
            cmd.env_remove(key);
        }
    }
}

/// The repository's Git directory as Git reports it: the same from the main
/// checkout and every linked worktree. Git does not record the main checkout's path.
fn git_directory(project_root: &Path) -> Result<std::path::PathBuf> {
    let mut cmd = gate_git_command(project_root);
    cmd.args(["rev-parse", "--path-format=absolute", "--git-common-dir"]);
    let output = crate::gate::kernel_deps::local_output(cmd).context("git failed to run")?;
    if !output.status.success() {
        let detail = git_stderr_suffix(&output.stderr);
        bail!("cannot locate the Git directory{detail}");
    }
    let bytes = output.stdout.strip_suffix(b"\n");
    use std::os::unix::ffi::OsStrExt;
    let path = Path::new(std::ffi::OsStr::from_bytes(
        bytes.context("invalid Git directory")?,
    ));
    anyhow::ensure!(path.is_absolute(), "Git directory must be absolute");
    Ok(path.canonicalize()?)
}

fn branch_proposal(project_root: &Path) -> Option<String> {
    let git_dir = git_directory(project_root).ok()?;
    let mut cmd = gate_git_command(project_root);
    cmd.args(["symbolic-ref", "--quiet", "refs/remotes/origin/HEAD"]);
    let output = crate::gate::kernel_deps::local_output(cmd).ok()?;
    let target = std::str::from_utf8(output.stdout.strip_suffix(b"\n")?).ok()?;
    let branch = target.strip_prefix("refs/remotes/origin/")?;
    if !output.status.success() || matches!(branch, "" | "HEAD" | "main") {
        return None;
    }
    tracking_commit(project_root, &format!("origin/{branch}"), false).ok()?;
    let entry = branch_entry(git_dir.to_str()?, branch).ok()?;
    Some(format!(". The operator can name the branch: add these lines to ~/.aida/config.toml, only the second if [gate_branches] is there already:\n[gate_branches]\n{entry}"))
}

/// The refusal every mandate gets in this repository when only the operator's
/// missing `[gate_branches]` line causes it. Setup shows it before the first one.
// trace:TASK-HOME-2195 | ai:codex
// trace:TASK-4405 | ai:codex
pub(crate) fn missing_gate_branch_note(project_root: &Path) -> Option<String> {
    let refusal = committed_tip(project_root).err()?.to_string();
    let proposal = branch_proposal(project_root)?;
    let reason = refusal.strip_suffix(&proposal)?;
    let (_, entry) = proposal.split_once("\n[gate_branches]\n")?;
    let Some(mut branches) = operator_layer().ok()?.gate_branches.transpose().ok()? else {
        let hint = format!("{reason}. Add these lines to ~/.aida/config.toml:");
        return Some(format!("{hint}\n[gate_branches]\n{entry}"));
    };
    branches.extend(toml::from_str::<BTreeMap<String, String>>(entry).ok()?);
    let entries = branches
        .into_iter()
        .map(|(path, branch)| format!("{} = {}", toml_basic(&path), toml_basic(&branch)))
        .collect::<Vec<_>>()
        .join(", ");
    Some(format!("{reason}. In ~/.aida/config.toml, remove the entire gate_branches declaration (every line of an inline assignment, the whole [gate_branches] table, or all gate_branches dotted keys). Paste the following before the first table header, or at the end if there are no tables:\ngate_branches = {{ {entries} }}"))
}

/// One `[gate_branches]` line. The path is written as a TOML key, which can't
/// use every form a TOML value can.
fn branch_entry(git_dir: &str, branch: &str) -> Result<String> {
    Ok(format!("{} = {}", toml_basic(git_dir), toml_basic(branch)))
}

/// Our own one-line TOML basic string: the TOML writer panics on some values
/// (with overflow checks), so no advisory line is passed to it.
// trace:TASK-4405 | ai:claude
fn toml_basic(text: &str) -> String {
    let esc = |c: char| match c {
        '"' | '\\' => format!("\\{c}"),
        c if c.is_control() => format!("\\u{:04X}", c as u32),
        c => c.to_string(),
    };
    format!("\"{}\"", text.chars().map(esc).collect::<String>())
}

fn git_stderr_suffix(stderr: &[u8]) -> String {
    let stderr = String::from_utf8_lossy(stderr);
    let stderr = stderr.trim();
    if stderr.is_empty() {
        String::new()
    } else {
        format!(": {stderr}")
    }
}

// trace:BUG-2841 | ai:codex
#[derive(Debug)]
pub(crate) struct CommittedTip {
    pub commit: String,
    named_ref: Option<String>,
    operator: GateLayer,
}

/// An entry for a checkout would match no Git directory and so do nothing.
/// Refuse it for every project, also when its folder can't be checked.
fn refuse_checkout_entry(entry: &str) -> Result<()> {
    use std::io::ErrorKind::{NotADirectory, NotFound};
    match std::fs::symlink_metadata(Path::new(entry).join(".git")) {
        Ok(_) => bail!(
            "[gate_branches] entry {entry:?} in ~/.aida/config.toml names a checkout. Use its Git directory, as printed there by `git rev-parse --path-format=absolute --git-common-dir`"
        ),
        Err(e) if matches!(e.kind(), NotFound | NotADirectory) => Ok(()),
        Err(e) => bail!("cannot check [gate_branches] entry {entry:?} in ~/.aida/config.toml: {e}"),
    }
}

/// The operator's `[gate_branches]` ref for this repository, with the operator
/// layer it came from. `None`: the committed gates are on `origin/main`.
// trace:TASK-4030 | ai:claude
fn choose_gate_ref(project_root: &Path) -> Result<(Option<String>, GateLayer)> {
    let mut operator = operator_layer()?;
    let branches = operator
        .gate_branches
        .take()
        .transpose()
        .map_err(anyhow::Error::msg)?;
    let mut named_ref = None;
    if let Some(branches) = branches.filter(|entries| !entries.is_empty()) {
        for entry in branches.keys() {
            refuse_checkout_entry(entry)?;
        }
        let git_dir = git_directory(project_root)?;
        let key = git_dir.to_str();
        if let Some(branch) = key.and_then(|key| branches.get(key)) {
            named_ref = Some(format!("origin/{branch}"));
        } else if let Some((_, branch)) = branches.iter().find(|(alias, _)| {
            Path::new(alias)
                .canonicalize()
                .is_ok_and(|path| path == git_dir)
        }) {
            let entry = branch_entry(key.context("non-UTF-8 Git directory path")?, branch)?;
            bail!("[gate_branches] must use the path of the Git directory:\n{entry}");
        }
    }
    Ok((named_ref, operator))
}

pub(crate) fn committed_tip(project_root: &Path) -> Result<CommittedTip> {
    let (named_ref, operator) = choose_gate_ref(project_root)?;
    let name = named_ref.as_deref().unwrap_or("origin/main");
    let commit = tracking_commit(project_root, name, named_ref.is_none())?;
    Ok(CommittedTip {
        commit,
        named_ref,
        operator,
    })
}

impl CommittedTip {
    // trace:STORY-2914 | ai:codex
    pub(crate) fn gate_branch(&self) -> &str {
        self.named_ref
            .as_deref()
            .and_then(|reference| reference.strip_prefix("origin/"))
            .unwrap_or("main")
    }

    /// The commit held PRs are compared with: always `origin/main`. A named gate
    /// branch can already hold a change that is still pending on `origin/main`.
    pub(crate) fn held_paths_base(&self, project_root: &Path) -> Option<String> {
        match self.named_ref.as_deref() {
            None | Some("origin/main") => Some(self.commit.clone()),
            Some(_) => tracking_commit(project_root, "origin/main", false).ok(),
        }
    }
}

fn tracking_commit(project_root: &Path, name: &str, propose: bool) -> Result<String> {
    let reference = format!("refs/remotes/{name}");
    let mut cmd = gate_git_command(project_root);
    cmd.args(["show-ref", "--verify", "--hash", "--", &reference]);
    let found = crate::gate::kernel_deps::local_output(cmd).context("git failed to run")?;
    if !found.status.success() {
        let proposal = if propose {
            branch_proposal(project_root).unwrap_or_default()
        } else {
            String::new()
        };
        bail!(
            "no {name} ref to read the committed gate layer from{}{proposal}",
            git_stderr_suffix(&found.stderr)
        );
    }
    let commit = std::str::from_utf8(&found.stdout)?.trim_end_matches('\n');
    let mut cmd = gate_git_command(project_root);
    cmd.args(["cat-file", "-t", commit]);
    let object = crate::gate::kernel_deps::local_output(cmd).context("git failed to run")?;
    if !object.status.success() || object.stdout != b"commit\n" {
        bail!(
            "{name} does not name an available commit{}",
            git_stderr_suffix(&object.stderr)
        );
    }
    Ok(commit.to_owned())
}

/// The committed layer: `origin/main:.aida/config.toml`. `Err` when the ref
/// cannot be read; a ref whose tree has no config file is an empty layer.
// trace:STORY-1700 | ai:claude
#[cfg(test)]
pub(crate) fn committed_layer(project_root: &Path) -> Result<GateLayer> {
    committed_layer_at(project_root, &committed_tip(project_root)?.commit)
}

// trace:TASK-3653 | ai:codex
fn committed_layer_at(project_root: &Path, revision: &str) -> Result<GateLayer> {
    let mut cmd = gate_git_command(project_root);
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
    let blob = format!("{revision}:{CONFIG_PATH}");
    let mut cmd = gate_git_command(project_root);
    cmd.args(["show", &blob]);
    let out = crate::forge_lookup::deadline_output(cmd, std::process::Command::output)
        .with_context(|| format!("failed to run git in {}", project_root.display()))?;
    if !out.status.success() {
        bail!(
            "git show {blob} failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    let text = String::from_utf8_lossy(&out.stdout);
    parse_layer(&text, &blob)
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
    let value: toml::Value =
        toml::from_str(&text).with_context(|| format!("{source} is not valid TOML"))?;
    let mut layer = parse_mandate(&value, &source)?;
    layer.gate_branches = value
        .get("gate_branches")
        .map(|table| parse_gate_branches(table).map_err(|e| format!("{e:#}")));
    Ok(layer)
}

fn parse_gate_branches(value: &toml::Value) -> Result<BTreeMap<String, String>> {
    let branches: BTreeMap<String, String> = value
        .clone()
        .try_into()
        .context("invalid [gate_branches]")?;
    for (key, branch) in &branches {
        if !Path::new(key).is_absolute() || matches!(branch.as_str(), "" | "HEAD") {
            bail!("invalid [gate_branches] entry for {key:?}: {branch:?}");
        }
    }
    Ok(branches)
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
    human_gates_from_commit(project_root, committed_tip(project_root)?)
}

// trace:TASK-3653 | ai:codex
pub(crate) fn load_human_gates_at(repo: &Path, tip: &str) -> Result<HumanGates> {
    let mut cmd = gate_git_command(repo);
    cmd.args(["rev-parse", "--verify", "--quiet"])
        .arg(format!("{tip}^{{commit}}"));
    let has_ref = crate::gate::kernel_deps::local_output(cmd).context("git failed to run")?;
    if !has_ref.status.success() {
        bail!(
            "no {tip} ref to read the committed gate layer from{}",
            git_stderr_suffix(&has_ref.stderr)
        );
    }
    Ok(union(committed_layer_at(repo, tip)?, operator_layer()?))
}

/// The gates a live train on `base` reads, for `aida pr train --check`. The train
/// fetches `origin/<base>` first, so when the gates are on that branch they are
/// read at `tip`, its fetched tip; any other branch is read as
/// [`load_human_gates`] does. Never falls back from one branch to another.
// trace:TASK-4030 | ai:claude
pub(crate) fn load_human_gates_for_base(repo: &Path, base: &str, tip: &str) -> Result<HumanGates> {
    let (named_ref, _) = choose_gate_ref(repo)?;
    if named_ref.as_deref().unwrap_or("origin/main") == format!("origin/{base}") {
        load_human_gates_at(repo, tip)
    } else {
        load_human_gates(repo)
    }
}

// trace:BUG-2841 | ai:codex
pub(crate) fn human_gates_from_commit(repo: &Path, tip: CommittedTip) -> Result<HumanGates> {
    let committed = committed_layer_at(repo, &tip.commit)?;
    Ok(union_at_ref(committed, tip.operator, tip.named_ref))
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
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum PathSource {
    BuiltIn,
    Committed,
    NamedCommitted(String),
    Operator,
}

impl PathSource {
    pub(crate) fn as_str(&self) -> &str {
        match self {
            Self::BuiltIn => "built-in",
            Self::Committed => "origin/main:.aida/config.toml",
            Self::NamedCommitted(source) => source,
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
                let source = source.clone();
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
                    source: e.source.clone(),
                })
        })
}

#[cfg(test)]
#[path = "../tests/story_1888_gate_paths_tests.rs"]
mod story_1888_gate_paths_tests;
