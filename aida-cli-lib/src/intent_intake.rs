//! Independent, clone-local observation transport. Envelope prose is data only.
// trace:TASK-3096 | ai:codex
use crate::observation_envelope::{self as envelope, ENVELOPE_LIMIT};
use crate::review_envelope::Payload::Verdict;
use aida_core::transport_policy::{self as transport_process, Private};
use anyhow::{bail, Context, Result};
use chrono::{DateTime, Utc};
use clap::{Subcommand, ValueEnum};
use serde::{Deserialize, Serialize};
use std::cell::{Cell, RefCell};
use std::collections::{btree_map::Entry, BTreeMap, BTreeSet};
use std::fs;
use std::os::unix::fs::{DirBuilderExt, MetadataExt};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

const LEGACY_BRANCH: &str = "refs/heads/aida-intent";
const INCOMING: &str = "refs/intake/incoming";
const PROFILE: &str = "profile.json";
const REPO_CONFIG: &[u8] = b"[core]\n\trepositoryformatversion = 0\n\tfilemode = true\n\tbare = false\n\tlogallrefupdates = true\n";
// Bound inventory work on cold, fingerprint-invalidated and incremental passes.
// trace:STORY-2480 | ai:codex
const CI_HISTORY_REVALIDATION_ATTEMPTS: usize = 32;

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Checkpoint {
    validator: String,
    // Binds the checkpoint to this profile and branch. trace:BUG-2877 | ai:claude
    enrollment: String,
    tip: String,
    // One bit per lexically sorted CI path at tip; <=8192 bytes, well below
    // Private's 64-KiB cap even when every retained result has been verified.
    verified_ci: String,
}

const CAP: usize = 8 * 1024 * 1024;

#[derive(Debug, Subcommand)]
pub(crate) enum IntakeCommand {
    /// Configure or run the restricted work CI return channel.
    Ci {
        /// Emit a JSON result object.
        #[clap(long = "json", global = true)]
        ci_json: bool,
        #[clap(subcommand)]
        command: crate::ci_relay::CiCommand,
    },
    /// Enroll an independent pinned URL and reviewed deny patterns; no store required.
    Enroll {
        /// Explicit absolute local path, HTTPS URL, or SSH URL.
        #[clap(long)]
        remote: String,
        /// Opt into per-writer histories (omitting this preserves legacy enrollment).
        #[clap(long, value_enum)]
        role: Option<IntakeRole>,
        /// Mark a fresh processor clone for create/comment. The post-write check
        /// only gates the receipt: a child push can precede it and miss a URL
        /// change. Plain aida push, aida db sync and other writes are unchecked.
        #[clap(long, requires = "role")]
        inbox: bool,
        /// Stable opaque writer ID; defaults to WORK binding or a clone-local UUID.
        #[clap(long, requires = "role")]
        writer_id: Option<String>,
        /// Producer to read; required for a processor, otherwise the writer itself.
        #[clap(long, requires = "role")]
        producer_id: Option<String>,
        /// Authorized receipt writer to read (repeatable; currently one processor).
        #[clap(long, requires = "role")]
        receipt_writer: Vec<String>,
        /// Confirm review of the destination and policy, including an empty policy.
        #[clap(long, required = true)]
        reviewed: bool,
        /// Reviewed regex refusing matching title or body text (repeatable).
        #[clap(long)]
        deny_pattern: Vec<String>,
        /// Emit machine-readable JSON.
        #[clap(long)]
        json: bool,
    },
    /// Commit a reviewed envelope and push only the enrolled producer branch.
    Publish {
        /// Exact envelope JSON; omit to publish retained commits and receipts.
        #[clap(long)]
        file: Option<PathBuf>,
        /// Required for observation/finding text. Fixed verdicts need no confirmation.
        #[clap(long, requires = "file")]
        reviewed: bool,
        /// Emit machine-readable JSON.
        #[clap(long)]
        json: bool,
    },
    /// Fetch into quarantine, validate all history, then accept only a fast-forward.
    Pull {
        /// Emit machine-readable JSON.
        #[clap(long)]
        json: bool,
    },
    /// List pending observations, or include processed observations with --all.
    List {
        /// Include processed observations.
        #[clap(long)]
        all: bool,
        /// Emit machine-readable JSON.
        #[clap(long)]
        json: bool,
    },
    /// Explicitly keep pending, dismiss, create a draft task, or comment on a spec.
    Process {
        /// Full SHA-256 digest (not the abbreviated human label).
        checksum: String,
        /// Explicit processing decision.
        #[clap(long, value_enum)]
        action: Action,
        /// Existing destination spec for --action comment.
        #[clap(long)]
        target: Option<String>,
        /// Confirm the prior writer has stopped; reconcile its journal with store evidence.
        #[clap(long)]
        reconcile: bool,
        /// Emit machine-readable JSON.
        #[clap(long)]
        json: bool,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ValueEnum)]
#[serde(rename_all = "kebab-case")]
pub(crate) enum Action {
    Pending,
    Dismiss,
    Create,
    Comment,
}

// trace:STORY-2652 | ai:codex
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ValueEnum)]
#[serde(rename_all = "kebab-case")]
pub(crate) enum IntakeRole {
    Producer,
    Processor,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Profile {
    version: u32,
    remote: String,
    deny_patterns: Vec<String>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    inbox: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    writer_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    role: Option<IntakeRole>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    producer_branch: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    receipt_branches: Vec<String>,
}

// IDs label writers; neither the ID nor a branch name authenticates a writer.
// trace:STORY-2652 | ai:codex
fn writer_id_valid(id: &str) -> bool {
    id.len() == 32
        && id
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

impl Profile {
    fn branch(&self) -> &str {
        match self.role {
            None => LEGACY_BRANCH,
            Some(IntakeRole::Producer) => self.producer_branch.as_deref().unwrap(),
            Some(IntakeRole::Processor) => &self.receipt_branches[0],
        }
    }

    fn output_branch(&self) -> &str {
        if self.version == 1 {
            "aida-intent"
        } else {
            self.branch()
        }
    }

    fn branches(&self) -> Vec<&str> {
        if self.version == 1 {
            vec![LEGACY_BRANCH]
        } else {
            std::iter::once(self.producer_branch.as_deref().unwrap())
                .chain(self.receipt_branches.iter().map(String::as_str))
                .collect()
        }
    }

    fn validate(&self) -> Result<()> {
        anyhow::ensure!(
            !self.inbox || self.role == Some(IntakeRole::Processor),
            "--inbox requires --role processor"
        );
        if self.version == 1 {
            if self.role.is_some()
                || self.writer_id.is_some()
                || self.producer_branch.is_some()
                || !self.receipt_branches.is_empty()
            {
                bail!("Legacy enrollment cannot contain per-writer routing");
            }
            return Ok(());
        }
        if self.version != 2
            || self.role.is_none()
            || !self.writer_id.as_deref().is_some_and(writer_id_valid)
        {
            bail!("Unsupported or invalid intake writer profile");
        }
        let producer = self
            .producer_branch
            .as_deref()
            .context("Missing producer branch")?;
        if !producer
            .strip_prefix("refs/heads/aida-feedback-")
            .is_some_and(writer_id_valid)
            || self.receipt_branches.len() > 1
            || self.receipt_branches.iter().any(|b| {
                !b.strip_prefix("refs/heads/aida-feedback-receipts-")
                    .is_some_and(writer_id_valid)
            })
        {
            bail!("Invalid per-writer branches; this enrollment supports one authorized processor");
        }
        let writer = self.writer_id.as_deref().unwrap();
        match self.role.unwrap() {
            IntakeRole::Producer if producer != format!("refs/heads/aida-feedback-{writer}") => {
                bail!("Producer branch does not match enrolled writer")
            }
            IntakeRole::Processor
                if self.receipt_branches
                    != vec![format!("refs/heads/aida-feedback-receipts-{writer}")] =>
            {
                bail!("Processor must enroll its own receipt branch")
            }
            _ => Ok(()),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Receipt {
    version: u32,
    checksum: String,
    action: Action,
    /// Identity of the operation that published this immutable receipt.
    operation: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    destination: Option<String>,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Journal {
    version: u32,
    checksum: String,
    action: Action,
    target: Option<String>,
    /// Random, durable identity, never inferred from imported text.
    operation: String,
    /// Bind retries to the exact destination store, not just a display ID.
    store: PathBuf,
}

fn digest(value: &str) -> bool {
    value.len() == 64
        && value
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

// trace:TASK-3096 | ai:codex
pub(super) fn validate_remote(remote: &str) -> Result<()> {
    if remote.is_empty()
        || remote.starts_with('-')
        || remote.chars().any(char::is_control)
        || remote.contains("::")
        || !(remote.starts_with("https://")
            || remote.starts_with("ssh://")
            || remote.starts_with('/'))
    {
        bail!("Use an explicit absolute local path, https:// URL or ssh:// URL; remote names and helper protocols refuse");
    }
    if let Some(url) = remote.strip_prefix("https://") {
        let authority = url.split(['/', '?', '#']).next().unwrap_or("");
        if authority.contains('@') {
            bail!("HTTPS userinfo is refused; use ssh:// with keys or an SSH agent for authenticated intake destinations");
        }
    }
    Ok(())
}

fn validator_prefix() -> String {
    use sha2::{Digest, Sha256};
    let mut validator = Sha256::new();
    validator.update(include_bytes!("intent_intake.rs"));
    validator.update(include_bytes!("observation_envelope.rs"));
    validator.update(include_bytes!("review_envelope.rs"));
    validator.update(include_bytes!("ci_receipt.rs"));
    validator.update(include_bytes!("ci_relay.rs"));
    validator.update(include_bytes!("ci_inventory.rs"));
    format!("v1:{:x}:", validator.finalize())
}

// Remove ambient Git routing/configuration. Never inherit product indexes,
// alternates, replacement objects, URL rewrites, hooks or extra push refspecs.
pub(super) fn git_command(root: &Path) -> Command {
    let mut cmd = Command::new("git");
    for (key, _) in std::env::vars_os() {
        if key.to_string_lossy().starts_with("GIT_") {
            cmd.env_remove(key);
        }
    }
    cmd.current_dir(root)
        .env("LC_ALL", "C")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_ASKPASS", "/bin/false")
        .env("SSH_ASKPASS", "/bin/false")
        .env("GIT_SSH_COMMAND", "ssh -oBatchMode=yes")
        .env("GIT_NO_REPLACE_OBJECTS", "1")
        .env("GIT_AUTHOR_NAME", "AIDA Intake")
        .env("GIT_AUTHOR_EMAIL", "intake@invalid")
        .env("GIT_COMMITTER_NAME", "AIDA Intake")
        .env("GIT_COMMITTER_EMAIL", "intake@invalid")
        .args(aida_core::git_ops::NO_AUTO_MAINTENANCE)
        .args([
            "-c",
            "core.hooksPath=/dev/null",
            "-c",
            "commit.gpgSign=false",
            "-c",
            "protocol.ext.allow=never",
            "-c",
            "push.followTags=false",
        ]);
    cmd
}

fn git_result(root: &Path, args: &[&str], input: &[u8], cap: usize) -> Result<(bool, Vec<u8>)> {
    let mut cmd = git_command(root);
    cmd.args(args);
    let (status, bytes) =
        transport_process::bounded(cmd, input, cap, Instant::now() + Duration::from_secs(30))?;
    Ok((status.success(), bytes))
}

// trace:BUG-2881 | ai:codex
fn git_lock_recovery(worktree: &Path, stderr: &[u8]) -> Option<String> {
    let reported = std::str::from_utf8(stderr).ok()?.lines().find_map(|line| {
        let diagnostic = line
            .strip_prefix("fatal: ")
            .or_else(|| line.strip_prefix("error: "))?;
        let lock = if diagnostic.starts_with("cannot lock ref '")
            || diagnostic.starts_with("update_ref failed for ref '")
        {
            diagnostic.split_once("': Unable to create '")?.1
        } else {
            diagnostic.strip_prefix("Unable to create '")?
        };
        lock.strip_suffix("': File exists.")
            .or_else(|| lock.strip_suffix("': File exists"))
    })?;
    let git_dir = worktree.join(".git");
    let path = worktree.join(reported);
    let parent = path.parent()?;
    if !reported.ends_with(".lock")
        || reported.split('/').any(|part| part == "..")
        || !parent.starts_with(&git_dir)
        || parent.canonicalize().ok()? != parent
    {
        return None;
    }
    let path = path.to_str()?;
    if path.chars().any(char::is_control) {
        return None;
    }
    let mut command = format!("rm -- '{}'", path.replace('\'', "'\\''"));
    for name in ["packed-refs.lock", "packed-refs.new"] {
        let extra = git_dir.join(name);
        if extra != Path::new(path) && extra.symlink_metadata().is_ok_and(|meta| meta.is_file()) {
            command.push_str(&format!(" '{}'", extra.to_str()?.replace('\'', "'\\''")));
        }
    }
    Some(format!(
        "The Git lock at {path} is left over or still in use. Remove it only when no Git process is still working in the intake:\n  {command}\nThen run the same aida command again."
    ))
}

pub(super) fn git(root: &Path, args: &[&str], input: &[u8]) -> Result<Vec<u8>> {
    run_git(root, args, input, false)
}

fn run_git(root: &Path, args: &[&str], input: &[u8], intake_worktree: bool) -> Result<Vec<u8>> {
    // trace:TASK-3096 | ai:codex
    let mut cmd = git_command(root);
    cmd.args(args);
    let (status, bytes, stderr) = transport_process::bounded_with_stderr(
        cmd,
        input,
        CAP,
        Instant::now() + Duration::from_secs(30),
    )?;
    if !status.success() {
        if intake_worktree {
            if let Some(recovery) = git_lock_recovery(root, &stderr) {
                bail!("Intake Git operation refused ({}): {recovery}", args[0]);
            }
        }
        bail!("Intake Git operation refused ({}): {}; inspect the independent intake repository; no force/rebase is performed", args[0], String::from_utf8_lossy(&stderr));
    }
    Ok(bytes)
}

fn text(bytes: Vec<u8>) -> Result<String> {
    Ok(String::from_utf8(bytes)?.trim().to_string())
}

// trace:BUG-2877 | ai:codex
type CheckedMessages = BTreeMap<(String, String), (&'static str, String, Option<String>)>;

// trace:BUG-2877 | ai:codex
#[cfg(test)]
thread_local! {
    static CONTENT_CHECKS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}
fn check_message(
    cache: &mut CheckedMessages,
    (folder, checksum): (&str, &str),
    (oid, bytes): (&str, &[u8]),
    branch: &str,
    patterns: &[String],
) -> Result<()> {
    let (parsed_folder, parsed_checksum, node) = match cache.entry((folder.into(), oid.into())) {
        Entry::Occupied(entry) => entry.into_mut(),
        Entry::Vacant(entry) => {
            #[cfg(test)]
            CONTENT_CHECKS.with(|count| count.set(count.get() + 1));
            let value = match folder {
                "observations" => (
                    "observations",
                    envelope::parse(bytes, patterns)?.checksum,
                    None,
                ),
                "receipts" => {
                    let receipt: Receipt = serde_json::from_slice(bytes)
                        .map_err(|_| anyhow::anyhow!("Invalid intake receipt schema or JSON"))?;
                    let destination = &receipt.destination;
                    if receipt.version != 1
                        || uuid::Uuid::parse_str(&receipt.operation).is_err()
                        || receipt.action == Action::Pending
                        || matches!(receipt.action, Action::Create | Action::Comment)
                            != destination.is_some()
                        || destination
                            .iter()
                            .any(|d| uuid::Uuid::parse_str(d).is_err())
                    {
                        bail!("Invalid intake receipt fields");
                    }
                    ("receipts", receipt.checksum, None)
                }
                _ => {
                    let review = crate::review_envelope::parse(bytes, patterns)?;
                    let folder = review.folder();
                    let node = match review.payload {
                        Verdict(verdict) => Some(verdict.reviewer_node),
                        _ => None,
                    };
                    (folder, review.checksum, node)
                }
            };
            entry.insert(value)
        }
    };
    if node.is_some() && node.as_deref() != branch.strip_prefix("refs/heads/aida-feedback-") {
        bail!("Verdict node must match enrolled producer identity");
    }
    if *parsed_folder != folder || parsed_checksum != checksum {
        bail!(match folder {
            "observations" => "Intake digest filename mismatch",
            "receipts" => "Invalid intake receipt fields",
            _ => "Review digest filename or kind mismatch",
        });
    }
    Ok(())
}

// All read-aheads of one command together. trace:BUG-2877 | ai:codex
const PREFETCH_LIMIT: Duration = Duration::from_secs(10);

/// One `cat-file --batch-check` line: kind and size, or None for a missing object.
/// Anything that Git does not write is an error. trace:BUG-2877 | ai:codex
fn size_line<'a>(id: &str, line: &'a str) -> Result<Option<(&'a str, usize)>> {
    let rest = line.strip_prefix(id).and_then(|r| r.strip_prefix(' '));
    let rest = rest.context("Intake read-ahead size answer is out of order")?;
    if rest == "missing" {
        return Ok(None);
    }
    let (kind, size) = rest.split_once(' ').unwrap_or_default();
    anyhow::ensure!(
        matches!(kind, "blob" | "commit" | "tag" | "tree")
            && !size.is_empty()
            && size.bytes().all(|b| b.is_ascii_digit()),
        "Intake read-ahead size answer is malformed"
    );
    // A number that does not fit is too large, like any other size over the limit.
    Ok(Some((kind, size.parse().unwrap_or(usize::MAX))))
}

pub(super) struct Intake {
    pub private: Private,
    checkout: Private,
    pub worktree: PathBuf,
    ci_snapshot: RefCell<Option<crate::ci_relay::Snapshot>>,
    verified_ci: RefCell<BTreeSet<String>>,
    profile: Profile,
    _lock: fs::File,
    message_lock: Option<fs::File>,
    blobs: RefCell<BTreeMap<String, Vec<u8>>>,
    // Raw commits, apart from files: a tree entry must never find a commit's bytes.
    // trace:BUG-2877 | ai:claude
    commits: RefCell<BTreeMap<String, Vec<u8>>>,
    prefetch_failed: Cell<bool>,
    prefetch_left: Cell<Duration>,
    checked: RefCell<CheckedMessages>,
}

impl Intake {
    fn git(&self, args: &[&str], input: &[u8]) -> Result<Vec<u8>> {
        run_git(&self.worktree, args, input, true)
    }

    fn open(command: &IntakeCommand) -> Result<Self> {
        let cwd = std::env::current_dir()?;
        let common = PathBuf::from(text(git(
            &cwd,
            &["rev-parse", "--path-format=absolute", "--git-common-dir"],
            &[],
        )?)?);
        let root = common.join("aida-intake");
        match fs::DirBuilder::new().mode(0o700).create(&root) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(e) => return Err(e.into()),
        }
        let private = Private::open(&root)?;
        let message_lock = match command {
            IntakeCommand::Process { checksum, .. } => {
                anyhow::ensure!(digest(checksum), "Supply the full lowercase SHA-256 digest");
                Some(private.try_message_lock(&format!("operation-{checksum}.lock"))?)
            }
            _ => None,
        };
        // This permanent sidecar is in its own directory, separate from the
        // existing store transport's identically named permanent lock.
        let lock = private.lock()?;
        let profile = if let IntakeCommand::Enroll {
            remote,
            reviewed,
            deny_pattern,
            role,
            inbox,
            writer_id,
            producer_id,
            receipt_writer,
            ..
        } = command
        {
            if !reviewed {
                bail!("Enrollment requires --reviewed");
            }
            validate_remote(remote)?;
            envelope::check_patterns("", "", deny_pattern)?;
            let old_profile = private
                .read(PROFILE)?
                .map(|b| serde_json::from_slice::<Profile>(&b))
                .transpose()?;
            let writer = if role.is_some() {
                Some(match writer_id {
                    Some(id) => id.clone(),
                    None => match old_profile.as_ref().and_then(|p| p.writer_id.clone()) {
                        Some(id) => id,
                        None => aida_core::work_binding::load(&cwd)?
                            .map(|b| b.node_id.to_ascii_lowercase())
                            .unwrap_or_else(|| uuid::Uuid::new_v4().simple().to_string()),
                    },
                })
            } else {
                None
            };
            if writer.as_deref().is_some_and(|id| !writer_id_valid(id)) {
                bail!("Invalid writer identity");
            }
            let producer_branch = if let Some(role) = role {
                let producer = match role {
                    IntakeRole::Producer => producer_id.as_ref().or(writer.as_ref()).unwrap(),
                    IntakeRole::Processor => producer_id
                        .as_ref()
                        .context("Processor enrollment requires --producer-id")?,
                };
                if !writer_id_valid(producer) {
                    bail!("Invalid producer identity");
                }
                Some(format!("refs/heads/aida-feedback-{producer}"))
            } else {
                None
            };
            let mut receipts = receipt_writer.clone();
            if *role == Some(IntakeRole::Processor) {
                if !receipts.is_empty() && receipts != vec![writer.clone().unwrap()] {
                    bail!("Processor may enroll only its own receipt branch");
                }
                receipts = vec![writer.clone().unwrap()];
            }
            if receipts.iter().any(|id| !writer_id_valid(id)) {
                bail!("Invalid receipt writer identity");
            }
            let proposed = Profile {
                version: if role.is_some() { 2 } else { 1 },
                remote: remote.clone(),
                deny_patterns: deny_pattern.clone(),
                inbox: *inbox,
                writer_id: writer,
                role: *role,
                producer_branch,
                receipt_branches: receipts
                    .iter()
                    .map(|id| format!("refs/heads/aida-feedback-receipts-{id}"))
                    .collect(),
            };
            proposed.validate()?;
            if let Some(old) = private.read(PROFILE)? {
                if old != serde_json::to_vec(&proposed)? {
                    bail!("Intake already enrolled; destination/policy changes require a separate clone");
                }
            }
            if proposed.inbox {
                check_inbox_urls(&proposed.remote, &canonical_store_path()?)?;
            }
            private.write(PROFILE, &serde_json::to_vec(&proposed)?)?;
            proposed
        } else {
            serde_json::from_slice::<Profile>(&private.read(PROFILE)?.context(
                "Intake is not enrolled; use aida intent enroll --remote ... --reviewed",
            )?)?
        };
        validate_remote(&profile.remote)?;
        profile.validate()?;
        envelope::check_patterns("", "", &profile.deny_patterns)?;
        let worktree = root.join("worktree");
        if !worktree.exists() {
            // A failed run leaves a worktree-new-* folder; none is deleted. trace:BUG-2883 | ai:claude
            let new = format!("worktree-new-{}", uuid::Uuid::new_v4().simple());
            private.create_dirs(&new, &["objects", "refs"])?;
            // A wholly separate object database is stronger isolation than a
            // linked checkout: it cannot accidentally acquire product ancestry.
            git(
                &root,
                &[
                    "init",
                    "--quiet",
                    "--template=",
                    "--initial-branch=aida-intent",
                    &new,
                ],
                &[],
            )?;
            private.revalidate()?;
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(
                root.join(&new).join(".git/config"),
                fs::Permissions::from_mode(0o600),
            )?;
            Private::open(&root.join(&new).join(".git"))?.write("config", REPO_CONFIG)?;
            private.rename_into_place(&new, "worktree")?;
        }
        let meta = fs::symlink_metadata(&worktree)?;
        let git_meta = fs::symlink_metadata(worktree.join(".git"))?;
        if !meta.is_dir() || !git_meta.is_dir() || meta.uid() != unsafe { libc::geteuid() } {
            bail!("Unsafe intake worktree");
        }
        let repo_private = Private::open(&worktree.join(".git"))?;
        if repo_private.read("config")?.as_deref() != Some(REPO_CONFIG) {
            bail!("Intake Git configuration changed; refusing routing or helper overrides");
        }
        for name in ["objects", "refs"] {
            let meta = fs::symlink_metadata(worktree.join(".git").join(name))?;
            if !meta.is_dir()
                || meta.uid() != unsafe { libc::geteuid() }
                || meta.mode() & 0o022 != 0
            {
                bail!("Unsafe intake object or reference directory");
            }
        }
        for forbidden in [
            "commondir",
            "objects/info/alternates",
            "shallow",
            "info/grafts",
        ] {
            if fs::symlink_metadata(worktree.join(".git").join(forbidden)).is_ok() {
                bail!("Intake repository must have an independent complete object database");
            }
        }
        Ok(Self {
            private,
            checkout: repo_private,
            worktree,
            ci_snapshot: RefCell::new(None),
            verified_ci: RefCell::new(BTreeSet::new()),
            profile,
            _lock: lock,
            message_lock,
            blobs: RefCell::new(BTreeMap::new()),
            commits: RefCell::default(),
            prefetch_failed: Cell::default(),
            prefetch_left: Cell::new(PREFETCH_LIMIT),
            checked: RefCell::default(),
        })
    }

    pub(super) fn profile_remote(&self) -> String {
        self.profile.remote.clone()
    }

    fn ci_admit(&self, path: &str) -> Result<()> {
        if self.ci_snapshot.borrow().is_none() {
            *self.ci_snapshot.borrow_mut() = Some(crate::ci_relay::Snapshot::load(self)?);
        }
        self.ci_snapshot.borrow().as_ref().unwrap().admit(path)?;
        Ok(())
    }

    pub(super) fn ci_validate(&self, path: &str, bytes: &[u8]) -> Result<()> {
        if self.ci_snapshot.borrow().is_none() {
            *self.ci_snapshot.borrow_mut() = Some(crate::ci_relay::Snapshot::load(self)?);
        }
        self.ci_snapshot
            .borrow()
            .as_ref()
            .unwrap()
            .validate(path, bytes)?;
        self.verified_ci.borrow_mut().insert(path.to_owned());
        Ok(())
    }

    fn tip(&self) -> Result<Option<String>> {
        self.branch_tip(self.profile.branch())
    }

    fn branch_tip(&self, branch: &str) -> Result<Option<String>> {
        let (ok, bytes) = git_result(&self.worktree, &["rev-parse", "--verify", branch], &[], 128)?;
        if ok {
            Ok(Some(text(bytes)?))
        } else {
            Ok(None)
        }
    }

    fn blob(&self, oid: &str, limit: usize) -> Result<Vec<u8>> {
        if let Some(bytes) = self.blobs.borrow().get(oid) {
            if bytes.len() > limit {
                bail!("Intake object exceeds size limit");
            }
            return Ok(bytes.clone());
        }
        let size: usize = text(git(&self.worktree, &["cat-file", "-s", oid], &[])?)?.parse()?;
        if size > limit {
            bail!("Intake object exceeds size limit");
        }
        let (ok, bytes) = git_result(&self.worktree, &["cat-file", "blob", oid], &[], limit)?;
        if !ok {
            bail!("Unreadable intake blob");
        }
        self.blobs
            .borrow_mut()
            .insert(oid.to_string(), bytes.clone());
        Ok(bytes)
    }

    // The check keeps its full time: what a read-ahead took is added to the deadline,
    // whether it succeeded or not. All of them share PREFETCH_LIMIT, so a command gains
    // no more than that. The loop reads singly what is missing. trace:BUG-2877 | ai:codex
    fn read_ahead(&self, tip: &str, needed: &[&str], deadline: &mut Instant) {
        let left = self.prefetch_left.get();
        if self.prefetch_failed.get() || left.is_zero() {
            return;
        }
        let start = Instant::now();
        let until = (*deadline).min(start + left);
        let failed = self.prefetch(tip, needed, until).is_err();
        let used = start.elapsed();
        self.prefetch_failed.set(failed);
        self.prefetch_left.set(left.saturating_sub(used));
        *deadline += used;
    }

    /// Fills `commits` and `blobs` with one `ls-tree` and two `cat-file` processes. It decides
    /// nothing: the loop reads singly and judges what is missing. All or nothing is kept.
    // trace:BUG-2877 | ai:claude
    fn prefetch(&self, tip: &str, commits: &[&str], deadline: Instant) -> Result<()> {
        let run = |args: &[&str], input: &str, cap: usize| -> Result<Vec<u8>> {
            let mut cmd = git_command(&self.worktree);
            cmd.args(args);
            let (status, bytes) = transport_process::bounded(cmd, input.as_bytes(), cap, deadline)?;
            anyhow::ensure!(status.success(), "Intake read-ahead failed");
            Ok(bytes)
        };
        // Histories only add files, so the newest tree names every valid one.
        let tree = run(&["ls-tree", "-rz", "--full-tree", tip], "", CAP)?;
        let tree = String::from_utf8(tree)?;
        let mut seen = BTreeSet::new();
        let mut want: Vec<(&str, &str)> = commits
            .iter()
            .filter(|id| !self.commits.borrow().contains_key(**id))
            .map(|id| (*id, "commit"))
            .collect();
        want.extend(
            tree.split('\0')
                .filter_map(|e| e.strip_prefix("100644 blob ")?.split_once('\t'))
                .filter(|(id, _)| !self.blobs.borrow().contains_key(*id) && seen.insert(*id))
                .map(|(id, _)| (id, "blob")),
        );
        if want.is_empty() {
            return Ok(());
        }
        let ids: String = want.iter().map(|(id, _)| format!("{id}\n")).collect();
        let sizes = String::from_utf8(run(&["cat-file", "--batch-check"], &ids, CAP)?)?;
        // One line per id, in order, each ended. Missing, another kind, too large: left out singly.
        let lines: Vec<&str> = sizes.split_terminator('\n').collect();
        anyhow::ensure!(
            sizes.ends_with('\n') && lines.len() == want.len(),
            "Intake read-ahead size answer is incomplete"
        );
        let (mut kept, mut input, mut sum) = (vec![], String::new(), 0usize);
        for ((id, kind), line) in want.into_iter().zip(lines) {
            let size = size_line(id, line)?
                .filter(|(found, _)| *found == kind)
                .map(|(_, size)| size)
                .filter(|size| *size <= ENVELOPE_LIMIT && sum + size <= 32 * 1024 * 1024);
            if let Some(size) = size {
                sum += size;
                input += &format!("{id}\n");
                kept.push((id, kind, size));
            }
        }
        if kept.is_empty() {
            return Ok(());
        }
        let cap = sum + 128 * kept.len();
        let bytes = run(&["cat-file", "--batch", "--buffer"], &input, cap)?;
        let (mut rest, mut read) = (bytes.as_slice(), vec![]);
        for (id, kind, size) in kept {
            let header = format!("{id} {kind} {size}\n");
            rest = rest
                .strip_prefix(header.as_bytes())
                .filter(|rest| rest.get(size) == Some(&b'\n'))
                .context("Intake read-ahead is incomplete")?;
            read.push((id, kind, rest[..size].to_vec()));
            rest = &rest[size + 1..];
        }
        anyhow::ensure!(rest.is_empty(), "Intake read-ahead is too long");
        for (id, kind, bytes) in read {
            let memory = if kind == "commit" {
                &self.commits
            } else {
                &self.blobs
            };
            memory.borrow_mut().insert(id.to_owned(), bytes);
        }
        Ok(())
    }

    // One checkpoint per branch; legacy keeps its name. trace:BUG-2877 | ai:claude
    fn checkpoint_name(&self, branch: &str) -> String {
        if self.profile.version == 1 {
            "validated-tip".into()
        } else {
            format!("validated-tip-{}", branch.trim_start_matches("refs/heads/"))
        }
    }

    // Profile (remote, deny patterns, writer, role, branches) and the branch read.
    fn enrollment(&self, branch: &str) -> Result<String> {
        use sha2::{Digest, Sha256};
        let bytes = serde_json::to_vec(&(&self.profile, branch))?;
        Ok(format!("{:x}", Sha256::digest(bytes)))
    }

    /// Validate every reachable commit, including intermediate trees. Linear,
    /// additive history only; exact immutable bytes for observations/receipts.
    fn history(&self, tip: &str) -> Result<BTreeMap<String, Vec<u8>>> {
        self.branch_history(tip, self.profile.branch())
    }

    // Each orphan history is validated independently, before unioning views.
    // trace:STORY-2652 | ai:codex
    fn branch_history(&self, tip: &str, branch: &str) -> Result<BTreeMap<String, Vec<u8>>> {
        let commits = text(git(
            &self.worktree,
            &["rev-list", "--reverse", "--topo-order", "--parents", tip],
            &[],
        )?)?;
        // A checkpoint preserves the exact subset with inventory authority. A
        // validator change (including dirty sources) takes the same bounded cold path.
        // trace:BUG-2877 | ai:claude
        let enrollment = self.enrollment(branch)?;
        // A refused v2 file counts as no checkpoint (full check); v1 still refuses.
        let stored = match self.private.read(&self.checkpoint_name(branch)) {
            Err(_) if self.profile.version != 1 => None,
            stored => stored?,
        };
        let mut checkpoint = stored
            .and_then(|bytes| serde_json::from_slice::<Checkpoint>(&bytes).ok())
            .filter(|c| {
                c.validator == validator_prefix()
                    && c.enrollment == enrollment
                    && (self.profile.version == 1 || c.verified_ci.is_empty())
                    && c.verified_ci.len() <= 8192
                    && c.verified_ci.bytes().all(|b| matches!(b, b'0' | b'1'))
                    && commits
                        .lines()
                        .any(|line| line.split_whitespace().next() == Some(c.tip.as_str()))
            });
        // Skip only commits accepted before this pull; c.tip is a listed commit.
        if let Some(c) = &checkpoint {
            let accepted = self.branch_tip(branch).and_then(|accepted| match accepted {
                Some(accepted) => self.ancestor(&c.tip, &accepted),
                None => Ok(false),
            });
            // For v2 a failed probe is a cache miss too; v1 still refuses.
            if !accepted.or_else(|e| {
                if self.profile.version == 1 {
                    Err(e)
                } else {
                    Ok(false)
                }
            })? {
                checkpoint = None;
            }
        }
        self.verified_ci.borrow_mut().clear();
        // V2 histories hold no CI results. trace:BUG-2877 | ai:claude
        if let Some(c) = checkpoint.as_ref().filter(|_| self.profile.version == 1) {
            let paths = self.ci_paths(&c.tip)?;
            if paths.len() != c.verified_ci.len() {
                bail!("Invalid CI checkpoint verification set");
            }
            *self.verified_ci.borrow_mut() = paths
                .into_iter()
                .zip(c.verified_ci.bytes())
                .filter_map(|(path, bit)| (bit == b'1').then_some(path))
                .collect();
        }
        let checkpoint = checkpoint.map(|c| c.tip);
        let mut reached = checkpoint.is_none();
        let mut deadline = Instant::now() + Duration::from_secs(30);
        let mut blobs: BTreeMap<String, Vec<u8>> = BTreeMap::new();
        let mut read_bytes = 0usize;
        let mut previous: BTreeMap<String, Vec<u8>> = BTreeMap::new();
        let mut parent: Option<&str> = None;
        if commits.lines().count() > 4096 {
            bail!("Intake history exceeds 4096 commits");
        }
        let needed: Vec<&str> = commits
            .lines()
            .filter_map(|line| line.split_whitespace().next())
            .skip_while(|id| checkpoint.as_deref().is_some_and(|tip| tip != *id))
            .collect();
        self.read_ahead(tip, &needed, &mut deadline);
        for line in commits.lines() {
            if Instant::now() >= deadline {
                bail!("Intake validation deadline exceeded");
            }
            let fields: Vec<_> = line.split_whitespace().collect();
            if fields.len() != if parent.is_some() { 2 } else { 1 }
                || parent.is_some_and(|p| fields.get(1).copied() != Some(p))
            {
                bail!("Intake ancestry must be a single orphan linear history");
            }
            if !reached && checkpoint.as_deref() != Some(fields[0]) {
                parent = Some(fields[0]);
                continue;
            }
            reached = true;
            let tree = git(
                &self.worktree,
                &["ls-tree", "-rtz", "--full-tree", fields[0]],
                &[],
            )?;
            let known = self.commits.borrow().get(fields[0]).cloned();
            let raw_commit = match known {
                Some(bytes) => bytes,
                None => git(&self.worktree, &["cat-file", "commit", fields[0]], &[])?,
            };
            let raw_commit = std::str::from_utf8(&raw_commit).context("Invalid intake commit")?;
            let (headers, message) = raw_commit
                .split_once("\n\n")
                .context("Invalid intake commit")?;
            let identity = regex::Regex::new(
                r"^(author|committer) AIDA Intake <intake@invalid> [0-9]+ [+-][0-9]{4}$",
            )?;
            let expected_headers = if parent.is_some() { 4 } else { 3 };
            if message != "Record reviewed intake data\n"
                || headers.lines().count() != expected_headers
                || !headers
                    .lines()
                    .any(|l| l.starts_with("author ") && identity.is_match(l))
                || !headers
                    .lines()
                    .any(|l| l.starts_with("committer ") && identity.is_match(l))
            {
                bail!("Unexpected intake commit metadata; source history is not transferable");
            }
            let mut total = 0usize;
            let mut current = BTreeMap::new();
            for entry in tree.split(|b| *b == 0).filter(|b| !b.is_empty()) {
                let entry = std::str::from_utf8(entry).context("Invalid intake tree")?;
                let (header, path) = entry.split_once('\t').context("Invalid intake entry")?;
                let parts: Vec<_> = header.split_whitespace().collect();
                if self.profile.version == 2 {
                    let allowed = if branch.starts_with("refs/heads/aida-feedback-receipts-") {
                        "receipts"
                    } else {
                        "observations"
                    };
                    let review_path = allowed == "observations"
                        && matches!(path.split('/').next(), Some("findings" | "review-verdicts"));
                    if !review_path && path != allowed && !path.starts_with(&format!("{allowed}/"))
                    {
                        bail!("Path is forbidden for this intake branch role");
                    }
                }
                if parts.len() == 3
                    && parts[0] == "040000"
                    && parts[1] == "tree"
                    && (matches!(
                        path,
                        "observations" | "receipts" | "ci-results" | "findings" | "review-verdicts"
                    ) || path
                        .strip_prefix("ci-results/")
                        .is_some_and(crate::ci_receipt::oid))
                {
                    continue;
                }
                if parts.len() != 3 || parts[0] != "100644" || parts[1] != "blob" {
                    bail!("Intake admits only ordinary non-executable files");
                }
                let (folder, name) = path.split_once('/').context("Unexpected intake path")?;
                let checksum = name
                    .strip_suffix(".json")
                    .context("Unexpected intake filename")?;
                if folder != "ci-results"
                    && (!digest(checksum)
                        || !matches!(
                            folder,
                            "observations" | "receipts" | "findings" | "review-verdicts"
                        ))
                {
                    bail!("Unexpected intake path");
                }
                if Instant::now() >= deadline {
                    bail!("Intake validation deadline exceeded");
                }
                let bytes = if let Some(bytes) = blobs.get(parts[2]) {
                    bytes.clone()
                } else {
                    let bytes = self.blob(parts[2], ENVELOPE_LIMIT)?;
                    read_bytes += bytes.len();
                    if read_bytes > 32 * 1024 * 1024 {
                        bail!("Intake validation exceeds 32 MiB");
                    }
                    blobs.insert(parts[2].to_string(), bytes.clone());
                    bytes
                };
                total += bytes.len();
                if total > 32 * 1024 * 1024 {
                    bail!("Intake tree exceeds 32 MiB");
                }
                if folder == "ci-results" {
                    // Retained refs remain live authority. One remote ref
                    // snapshot checks all identities without fetching sources.
                    self.ci_admit(path)?;
                    let snapshot = self.ci_snapshot.borrow();
                    let (sha, n) = snapshot.as_ref().unwrap().admit(path)?;
                    let r = crate::ci_receipt::Receipt::parse_history(&bytes, sha, n)?;
                    if r.path() != path {
                        bail!("Noncanonical CI result path");
                    }
                    // Bound both cold and warm passes to the newest retained
                    // attempts. Excess new results remain audit data until an
                    // exact reader requests them; cached proof remains valid.
                    // trace:STORY-2480 | ai:codex
                    let recent = snapshot
                        .as_ref()
                        .unwrap()
                        .requests
                        .keys()
                        .rev()
                        .take(CI_HISTORY_REVALIDATION_ATTEMPTS)
                        .any(|attempt| *attempt == n);
                    let selected = recent
                        && (checkpoint.is_none()
                            || (checkpoint.as_deref() != Some(fields[0])
                                && previous.get(path) != Some(&bytes)));
                    drop(snapshot);
                    if selected && !self.ci_verified(path) {
                        // Source validation owns its separate bounded snapshot
                        // budget. Do not charge 48+ MiB parsing against the
                        // intake ancestry/metadata budget as well.
                        // trace:TASK-3232 | ai:codex
                        let started = Instant::now();
                        self.ci_validate(path, &bytes)?;
                        deadline += started.elapsed();
                    }
                } else {
                    check_message(
                        &mut self.checked.borrow_mut(),
                        (folder, checksum),
                        (parts[2], &bytes),
                        branch,
                        &self.profile.deny_patterns,
                    )?;
                }
                if current.insert(path.to_string(), bytes).is_some() {
                    bail!("Duplicate intake path");
                }
                if current.len() > 8192 {
                    bail!("Intake tree exceeds file limit");
                }
            }
            if self.profile.version == 2 && parent.is_some() && current.len() <= previous.len() {
                bail!("Per-writer commits must add immutable files");
            }
            if current.is_empty() {
                bail!("Empty intake commits refuse");
            }
            for (path, bytes) in &previous {
                if current.get(path) != Some(bytes) {
                    bail!("Intake files are immutable; rewrite or deletion refused");
                }
            }
            for path in current.keys().filter(|p| p.starts_with("receipts/")) {
                if self.profile.version == 1
                    && !current.contains_key(&path.replacen("receipts/", "observations/", 1))
                    && !current.contains_key(&path.replacen("receipts/", "findings/", 1))
                {
                    bail!("Receipt without observation refused");
                }
            }
            previous = current;
            parent = Some(fields[0]);
        }
        let unverified = previous
            .keys()
            .filter(|p| p.starts_with("ci-results/") && !self.ci_verified(p))
            .count();
        if unverified > 0 {
            eprintln!("CI intake: {unverified} unverified-history results (audit only; exact attempt/SHA read required)");
        }
        Ok(previous)
    }

    fn ci_paths(&self, tip: &str) -> Result<Vec<String>> {
        let tree = git(
            &self.worktree,
            &["ls-tree", "-rz", "--name-only", "--full-tree", tip],
            &[],
        )?;
        let mut paths: Vec<_> = tree
            .split(|b| *b == 0)
            .filter(|p| p.starts_with(b"ci-results/"))
            .map(|p| String::from_utf8(p.to_vec()))
            .collect::<std::result::Result<_, _>>()?;
        paths.sort();
        Ok(paths)
    }

    // Candidate/quarantine validation never replaces proof of an accepted tip.
    // trace:TASK-3096 | ai:codex
    fn checkpoint(&self, tip: &str, branch: &str) -> Result<()> {
        let paths = if self.profile.version == 1 {
            self.ci_paths(tip)?
        } else {
            vec![]
        };
        let verified_ci = paths
            .iter()
            .map(|path| if self.ci_verified(path) { '1' } else { '0' })
            .collect();
        let bytes = serde_json::to_vec(&Checkpoint {
            validator: validator_prefix(),
            enrollment: self.enrollment(branch)?,
            tip: tip.to_owned(),
            verified_ci,
        })?;
        let written = self.private.write(&self.checkpoint_name(branch), &bytes);
        // A v2 checkpoint is a cache: without it the next read checks everything, and
        // an older one that stays names a commit this clone accepted. trace:BUG-2877 | ai:claude
        if self.profile.version == 1 {
            written?;
        }
        Ok(())
    }

    pub(super) fn ci_verified(&self, path: &str) -> bool {
        self.verified_ci.borrow().contains(path)
    }

    pub(super) fn verify_ci_read(&self, path: &str, bytes: &[u8]) -> Result<()> {
        if !self.ci_verified(path) {
            self.ci_validate(path, bytes)?;
            if let Some(tip) = self.tip()? {
                self.checkpoint(&tip, self.profile.branch())?;
            }
        }
        Ok(())
    }

    pub(super) fn files(&self) -> Result<BTreeMap<String, Vec<u8>>> {
        let files = self.files_without_display_refresh()?;
        self.refresh_ci_skipped(&files);
        Ok(files)
    }

    // Process reports and refreshes the same inventory once, after loading it.
    // trace:TASK-3452 | ai:codex
    pub(super) fn files_without_display_refresh(&self) -> Result<BTreeMap<String, Vec<u8>>> {
        let mut files = BTreeMap::new();
        for branch in self.profile.branches() {
            if let Some(tip) = self.branch_tip(branch)? {
                for (path, bytes) in self.branch_history(&tip, branch)? {
                    if files.insert(path, bytes).is_some() {
                        bail!("Conflicting intake paths across enrolled histories");
                    }
                }
                self.checkpoint(&tip, branch)?;
            }
        }
        Ok(files)
    }

    // Reuse admission evidence; refreshing display data adds no remote probes.
    // trace:TASK-3452 | ai:codex
    pub(super) fn refresh_ci_skipped(&self, files: &BTreeMap<String, Vec<u8>>) {
        if let Some(snapshot) = self.ci_snapshot.borrow().as_ref() {
            if let Err(error) = crate::ci_relay::record_skipped(self, files, &snapshot.requests) {
                eprintln!("warning: could not refresh CI skipped-result display: {error}");
            }
        }
    }

    /// Append one immutable file and publish it before the accepted branch
    /// moves. The new commit is built on the freshly synchronized tip and only
    /// becomes local history after the remote accepted it, so no site ever holds
    /// an unpublished local commit that a later remote write could diverge from.
    /// A refused push (another writer won the race) re-synchronizes and builds a
    /// fresh commit on the new tip: accepted commits are never rewritten.
    // trace:TASK-3096 | ai:claude
    pub(super) fn append(&self, path: &str, bytes: &[u8]) -> Result<usize> {
        for _ in 0..4 {
            self.sync()?;
            let tip = self.tip()?;
            let files = self.files()?;
            if let Some(old) = files.get(path) {
                if old != bytes {
                    bail!("Conflicting bytes for immutable intake filename");
                }
                return self.push();
            }
            let commit = self.build(tip.as_deref(), path, bytes)?;
            if self.push_commit(&commit, tip.as_deref())? {
                self.git(
                    &[
                        "update-ref",
                        self.profile.branch(),
                        &commit,
                        tip.as_deref().unwrap_or(""),
                    ],
                    &[],
                )?;
                self.checkpoint(&commit, self.profile.branch())?;
                // Materialize only validated files in the private checkout. No
                // product checkout/index/ref is ever involved. Safely repeatable.
                self.git(&["read-tree", "--reset", "-u", &commit], &[])?;
                return Ok(1);
            }
        }
        bail!("Intake publication lost the race to other writers repeatedly; the accepted local branch is unchanged. Retry the same command")
    }

    /// Build and validate a commit adding `path` on `tip`, without referencing it.
    fn build(&self, tip: Option<&str>, path: &str, bytes: &[u8]) -> Result<String> {
        // Plumbing uses this repository's index only; reset from the accepted
        // tree each time so an interrupted update cannot smuggle extra files.
        match tip {
            Some(tip) => self.git(&["read-tree", tip], &[])?,
            None => self.git(&["read-tree", "--empty"], &[])?,
        };
        let blob = text(git(
            &self.worktree,
            &["hash-object", "-w", "--stdin"],
            bytes,
        )?)?;
        self.git(
            &[
                "update-index",
                "--add",
                "--cacheinfo",
                &format!("100644,{blob},{path}"),
            ],
            &[],
        )?;
        let tree = text(self.git(&["write-tree"], &[])?)?;
        let mut args = vec!["commit-tree", tree.as_str()];
        if let Some(tip) = tip {
            args.extend(["-p", tip]);
        }
        let commit = text(git(
            &self.worktree,
            &args,
            b"Record reviewed intake data\n",
        )?)?;
        self.history(&commit)?;
        Ok(commit)
    }

    /// Retry only a confirmed remote-tip race; preserve other push diagnostics.
    // trace:TASK-3096 | ai:codex
    fn push_commit(&self, commit: &str, base: Option<&str>) -> Result<bool> {
        let refspec = format!("{commit}:{}", self.profile.branch());
        let mut cmd = git_command(&self.worktree);
        // remote-creds-ok(TASK-2001): separately enrolled URL; ambient product credentials/config are intentionally excluded.
        cmd.args([
            "-c",
            "push.default=nothing",
            "push",
            "--no-verify",
            "--no-follow-tags",
            "--",
            &self.profile.remote,
            &refspec,
        ]);
        let (status, _, stderr) = transport_process::bounded_with_stderr(
            cmd,
            &[],
            CAP,
            Instant::now() + Duration::from_secs(30),
        )?;
        if status.success() {
            return Ok(true);
        }
        let diagnostic = String::from_utf8_lossy(&stderr);
        let remote = self
            .remote_tip()
            .with_context(|| format!("Intake push refused: {diagnostic}"))?;
        if remote.as_deref() != base {
            return Ok(false);
        }
        bail!("Intake push refused: {diagnostic}");
    }

    fn remote_tip(&self) -> Result<Option<String>> {
        self.remote_branch_tip(self.profile.branch())
    }

    fn remote_branch_tip(&self, branch: &str) -> Result<Option<String>> {
        // remote-creds-ok(TASK-2001): independently pinned intake URL, never product remote credential routing.
        let advertised = text(git(
            &self.worktree,
            &["ls-remote", "--", &self.profile.remote, branch],
            &[],
        )?)?;
        Ok(advertised.lines().find_map(|line| {
            let mut fields = line.split_whitespace();
            let tip = fields.next()?;
            (fields.next() == Some(branch)).then(|| tip.to_owned())
        }))
    }

    /// Publish the accepted tip; a no-op when the remote already has it.
    // trace:BUG-2883 | ai:codex
    fn push(&self) -> Result<usize> {
        let Some(tip) = self.tip()? else {
            return Ok(0);
        };
        let files = self.history(&tip)?;
        let base = self.remote_tip()?;
        if base.as_deref() == Some(tip.as_str()) {
            return Ok(0);
        }
        let sent = if let Some(base) = &base {
            self.git(
                &[
                    "diff-tree",
                    "-r",
                    "-z",
                    "--name-only",
                    "--no-renames",
                    "--diff-filter=A",
                    base,
                    &tip,
                    "--",
                ],
                &[],
            )?
            .iter()
            .filter(|&&byte| byte == 0)
            .count()
        } else {
            files.len()
        };
        if !self.push_commit(&tip, base.as_deref())? {
            bail!("Intake push refused; the accepted local branch is unchanged. Retry; the tool never forces, merges or rebases");
        }
        Ok(sent)
    }

    fn ancestor(&self, older: &str, newer: &str) -> Result<bool> {
        Ok(git_result(
            &self.worktree,
            &["merge-base", "--is-ancestor", older, newer],
            &[],
            128,
        )?
        .0)
    }

    /// Fetch into quarantine, validate all incoming history, then accept only a
    /// fast-forward. Returns `false` when the remote has no intake branch yet.
    // trace:TASK-3096 | ai:claude
    pub(super) fn sync(&self) -> Result<bool> {
        let mut found = false;
        for branch in self.profile.branches() {
            found |= self.sync_branch(branch)?;
        }
        // Display only. trace:BUG-2883 | ai:codex
        let now = Utc::now().to_rfc3339();
        let _ = self.checkout.write("aida-last-pull", now.as_bytes());
        Ok(found)
    }

    fn sync_branch(&self, branch: &str) -> Result<bool> {
        // Clear rejected quarantine evidence before fetching, never the accepted ref.
        self.git(&["update-ref", "-d", INCOMING], &[])?;
        if self.remote_branch_tip(branch)?.is_none() {
            return Ok(false);
        }
        let refspec = format!("{branch}:{INCOMING}");
        // remote-creds-ok(TASK-2001): independently pinned intake URL, never product remote credential routing.
        git(
            &self.worktree,
            &[
                "fetch",
                "--no-tags",
                "--no-write-fetch-head",
                "--no-recurse-submodules",
                "--",
                &self.profile.remote,
                &refspec,
            ],
            &[],
        )?;
        let incoming = text(git(
            &self.worktree,
            &["rev-parse", "--verify", INCOMING],
            &[],
        )?)?;
        self.branch_history(&incoming, branch)?;
        let old = self.branch_tip(branch)?;
        if let Some(old) = &old {
            if *old == incoming {
                self.checkpoint(&incoming, branch)?;
                return Ok(true);
            }
            // old is already accepted. Only incoming needs validation; proof
            // advances after its fast-forward acceptance below.
            if self.ancestor(&incoming, old)? {
                // Local is ahead (its push failed after acceptance): keep it;
                // publication retries it as a fast-forward.
                return Ok(true);
            }
            if !self.ancestor(old, &incoming)? {
                bail!("Intake diverged; accepted local branch unchanged. Remote history was rewritten outside AIDA (a force push); review both histories with an advisor. Never force-push");
            }
        }
        self.git(
            &[
                "update-ref",
                branch,
                &incoming,
                old.as_deref().unwrap_or(""),
            ],
            &[],
        )?;
        self.checkpoint(&incoming, branch)?;
        self.git(&["read-tree", "--reset", "-u", &incoming], &[])?;
        Ok(true)
    }
}

fn canonical_store_path() -> Result<PathBuf> {
    let root = crate::find_project_root()?;
    aida_core::store_locate::detect_distributed_store_from(&root)
        .context("Processing create/comment requires an attached git-canonical home store")?
        .canonicalize()
        .context("Cannot resolve canonical store path")
}

// trace:STORY-b6b1278890774ef993d2ebc327862470-926 | ai:codex
use aida_core::store_locate::GIT_DIRECTORY_SELECTORS;

fn inbox_common_dir(repo: &Path) -> Result<PathBuf> {
    let common = String::from_utf8(git(
        repo,
        &["rev-parse", "--path-format=absolute", "--git-common-dir"],
        &[],
    )?)?;
    Ok(Path::new(common.strip_suffix('\n').context("Missing Git directory")?).canonicalize()?)
}

fn check_inbox_urls(enrolled: &str, store: &Path) -> Result<()> {
    use aida_core::git_ops::split_http_url_userinfo;

    let project = crate::find_project_root()?;
    let checkout_common = inbox_common_dir(&project)?;
    let store_common = inbox_common_dir(store)?;
    anyhow::ensure!(
        checkout_common == store_common,
        "Inbox refused: the canonical store must belong to the inbox repository"
    );
    let check = || -> Result<()> {
        let mirrors = crate::store_sync::read_store_sync_config_strict(&project)?.mirror_remotes;
        let deadline = Instant::now() + Duration::from_secs(15);
        for (repo, common) in [(project.as_path(), checkout_common), (store, store_common)] {
            let query = |args: &[&str]| -> Result<String> {
                // Keep local, global, system and environment-based config for both commands.
                let mut cmd = aida_core::git_ops::host_fetch_git_command(repo);
                for key in GIT_DIRECTORY_SELECTORS {
                    cmd.env_remove(key);
                }
                cmd.args(args);
                let (ok, output, stderr) =
                    transport_process::bounded_with_stderr(cmd, &[], CAP, deadline)?;
                anyhow::ensure!(ok.success() && stderr.is_empty());
                Ok(String::from_utf8(output)?)
            };
            anyhow::ensure!(
                query(&["rev-parse", "--show-toplevel"])? == format!("{}\n", repo.display())
            );
            // A newline in a route setting can impersonate multiple Git URL records.
            let config = query(&["config", "--includes", "--null", "--list"])?;
            anyhow::ensure!(config.split_terminator('\0').all(|entry| {
                let (key, value) = entry.split_once('\n').unwrap_or((entry, ""));
                // The store push can add a rewrite to strip stored HTTP credentials.
                let remote = key.starts_with("remote.");
                let remote_url = remote && (key.ends_with(".url") || key.ends_with(".pushurl"));
                if remote_url && split_http_url_userinfo(value).1.is_some() {
                    return false;
                }
                !(remote || key.starts_with("url.")) || !value.contains('\n')
            }));
            let names = query(&["remote"])?;
            let mut legacy = Vec::new();
            for dir in ["remotes", "branches"] {
                match fs::read_dir(common.join(dir)) {
                    Ok(entries) => {
                        for entry in entries {
                            let name = entry?.file_name().into_string().ok();
                            legacy.push(name.context("Invalid Git remote name")?);
                        }
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                    Err(e) => return Err(e.into()),
                }
            }
            let hubs = crate::store_local::load(repo)?
                .push_hubs
                .unwrap_or_default();
            let configured = mirrors.iter().chain(&hubs).chain(&legacy);
            let names = names.split_terminator('\n');
            for name in names.chain(configured.map(String::as_str)) {
                let urls = query(&["remote", "get-url", "--push", "--all", "--", name])?;
                anyhow::ensure!(
                    !urls.is_empty() && urls.split_terminator('\n').all(|url| url == enrolled)
                );
            }
        }
        Ok(())
    };
    check().map_err(|_| anyhow::anyhow!(
        "Inbox refused: every project/store remote, mirror and push hub must resolve to the enrolled push URL; check local and global Git settings"
    ))
}

fn canonical_store() -> Result<(PathBuf, aida_core::RequirementsStore)> {
    let path = canonical_store_path()?;
    let backend = aida_core::GitBackend::new(&path)?;
    let store = aida_core::DatabaseBackend::load(&backend)?;
    Ok((path, store))
}

// Every refusal that keeps the journal names the command that finishes it.
// trace:BUG-2881 | ai:claude
macro_rules! reconcile_hint {
    () => {
        " Run `aida intent process <checksum> --action <same action> --reconcile` once no earlier `aida intent process` or `aida add` for this message is still running; it never writes twice."
    };
}

// The writer's own refusal when it never took the store write lock; a
// "still waiting" progress line does not count. trace:BUG-2881 | ai:claude
fn store_busy(stderr: &[u8]) -> bool {
    String::from_utf8_lossy(stderr).lines().any(|line| {
        (line.contains("Timed out after") && line.contains("waiting for the store write lock"))
            || line.contains("Gave up waiting for the store write lock")
    })
}

// trace:BUG-dba5aefa4a8f4b11ae8f4609ac7dd19a-014 | ai:codex
fn evidence(journal: &Journal) -> Result<Option<String>> {
    let path = canonical_store_path()?;
    if path != journal.store {
        bail!("Processing journal belongs to a different store");
    }
    use aida_core::object_store::{list_objects_strict, read_object_from_path};
    let scan = || {
        list_objects_strict(&path.join("objects"))?
            .into_iter()
            .map(|(_, path)| {
                anyhow::ensure!(
                    path.symlink_metadata()?.is_file(),
                    "Invalid canonical object"
                );
                read_object_from_path(&path)
            })
            .collect::<Result<Vec<_>>>()
            .map(|requirements| matching_evidence(journal, &requirements))
    };
    // Only a complete scan under the store lock can establish absence.
    let matches = match scan() {
        Ok(matches) if !matches.is_empty() => matches,
        _ => aida_core::db::with_store_write_lock_bounded(&path, scan).context(concat!(
            "Cannot verify the prior write; journal retained for manual reconciliation.",
            reconcile_hint!()
        ))?,
    };
    match matches.as_slice() {
        [] => Ok(None),
        [id] => Ok(Some(id.clone())),
        _ => bail!("Ambiguous intake operation evidence; manual reconciliation required"),
    }
}

fn matching_evidence(journal: &Journal, requirements: &[aida_core::Requirement]) -> Vec<String> {
    let marker = format!("intake-op:{}", journal.operation);
    let mut matches = Vec::new();
    for req in requirements {
        let count = match journal.action {
            Action::Create => usize::from(req.tags.contains(&marker)),
            Action::Comment if journal.target.as_deref() == Some(req.id.to_string().as_str()) => {
                req.comments
                    .iter()
                    .filter(|comment| comment.content.ends_with(&format!("\n\n[{marker}]")))
                    .count()
            }
            _ => 0,
        };
        matches.extend((0..count).map(|_| req.id.to_string()));
    }
    matches
}

// trace:BUG-dba5aefa4a8f4b11ae8f4609ac7dd19a-014 | ai:codex
fn process(
    intake: &Intake,
    checksum: &str,
    action: Action,
    target: &Option<String>,
    reconcile: bool,
    json: bool,
) -> Result<()> {
    if intake.profile.role == Some(IntakeRole::Producer) {
        bail!("Only an enrolled processor may process observations");
    }
    if (action == Action::Comment) != target.is_some() {
        bail!("Only --action comment requires --target");
    }
    let journal_name = format!("operation-{checksum}.json");
    let unmarked = matches!(action, Action::Create | Action::Comment) && !intake.profile.inbox;
    const REQUIRES_INBOX: &str = "Create/comment requires a marked inbox; enroll a fresh private clone with --role processor --inbox";
    if action != Action::Pending || reconcile {
        // A receipt is published as part of processing, so see every receipt
        // another site already published before deciding anything.
        // trace:TASK-3096 | ai:claude
        intake.sync()?;
    }
    let files = intake.files()?;
    let receipt_path = format!("receipts/{checksum}.json");
    anyhow::ensure!(
        !unmarked
            || files.contains_key(&receipt_path)
            || intake.private.read(&journal_name)?.is_some(),
        "{REQUIRES_INBOX}"
    );
    // Verdicts have no processing action in this slice: retained pending data only.
    // trace:STORY-2493 | ai:codex
    let finding = files
        .get(&format!("findings/{checksum}.json"))
        .map(|bytes| crate::review_envelope::parse(bytes, &intake.profile.deny_patterns))
        .transpose()?;
    let (title, body_text, finding_tags) = if let Some(value) = finding {
        let crate::review_envelope::Payload::Finding(f) = value.payload else {
            bail!("Expected finding payload");
        };
        if !matches!(action, Action::Create | Action::Pending) || target.is_some() {
            bail!("Imported findings support only create or pending");
        }
        let tags = format!(
            "from-review:INTENT,severity:{},blocking:{},intake-digest:{}",
            f.severity.tag(),
            f.blocking,
            checksum
        );
        (
            f.title,
            format!(
                "{}\n\nHome location: {}:{}\nBlocking: {}",
                f.body, f.file, f.line, f.blocking
            ),
            Some(tags),
        )
    } else {
        let value = envelope::parse(
            files
                .get(&format!("observations/{checksum}.json"))
                .context("Unknown observation or finding (verdicts remain pending data)")?,
            &intake.profile.deny_patterns,
        )?;
        (value.title, value.body, None)
    };
    if let Some(bytes) = files.get(&receipt_path) {
        let receipt: Receipt = serde_json::from_slice(bytes)?;
        // A receipt may have won a concurrent publication, or cleanup may
        // have crashed after our own push. Never hide a confirmed local write.
        // trace:TASK-3096 | ai:codex
        if let Some(bytes) = intake.private.read(&journal_name)? {
            let journal: Journal = serde_json::from_slice(&bytes)?;
            if !matches!(journal.version, 1 | 2)
                || journal.checksum != checksum
                || !matches!(journal.action, Action::Create | Action::Comment)
                || (journal.action == Action::Comment) != journal.target.is_some()
                || uuid::Uuid::parse_str(&journal.operation).is_err()
            {
                bail!("Invalid processing journal; inspect manually");
            }
            legacy_reconcile_notice(&journal, reconcile);
            match evidence(&journal)? {
                None if reconcile => {}
                None => bail!(concat!(
                    "Receipt exists but local operation evidence is missing; journal retained for manual reconciliation.",
                    reconcile_hint!()
                )),
                Some(destination) => {
                    if receipt.operation != journal.operation
                        || receipt.action != journal.action
                        || receipt.destination.as_deref() != Some(destination.as_str())
                    {
                        let (_, store) = canonical_store()?;
                        let spec = store
                            .get_requirement_unambiguous(&destination)?
                            .context("Local operation destination not found")?
                            .friendly_id();
                        bail!("Orphaned duplicate spec write {spec} ({destination}): published receipt belongs to another operation; journal retained for operator reconciliation");
                    }
                }
            }
            intake.private.remove(&journal_name)?;
        }
        if reconcile && action == Action::Pending {
            print_receipt(&receipt, json)?;
            return Ok(());
        }
        if receipt.action != action {
            bail!("Observation already processed with another action");
        }
        if let Some(target) = target {
            let (_, store) = canonical_store()?;
            let req = store
                .get_requirement_unambiguous(target)?
                .context("Destination not found")?;
            if receipt.destination.as_deref() != Some(req.id.to_string().as_str()) {
                bail!("Observation already processed for another destination");
            }
        }
        print_receipt(&receipt, json)?;
        return Ok(());
    }
    if reconcile && !unmarked {
        if let Some(bytes) = intake.private.read(&journal_name)? {
            let journal: Journal = serde_json::from_slice(&bytes)?;
            if !matches!(journal.version, 1 | 2)
                || journal.checksum != checksum
                || !matches!(journal.action, Action::Create | Action::Comment)
                || (journal.action == Action::Comment) != journal.target.is_some()
                || uuid::Uuid::parse_str(&journal.operation).is_err()
            {
                bail!("Invalid processing journal; inspect manually");
            }
            legacy_reconcile_notice(&journal, true);
            if evidence(&journal)?.is_none() {
                intake.private.remove(&journal_name)?;
            } else if matches!(action, Action::Pending | Action::Dismiss) {
                bail!("Confirmed prior spec write; repeat its original action and target to recover the receipt");
            }
        }
    }
    if action == Action::Pending {
        if intake.private.read(&journal_name)?.is_some() {
            bail!("Unresolved processing operation; reconcile before leaving pending");
        }
        if json {
            println!(
                "{}",
                serde_json::json!({"checksum": checksum, "state": "pending"})
            );
        } else {
            println!("{checksum} pending");
        }
        return Ok(());
    }
    let mut destination = None;
    let mut operation = uuid::Uuid::new_v4().to_string();
    if matches!(action, Action::Create | Action::Comment) {
        let store_path = canonical_store_path()?;
        if intake.profile.inbox {
            check_inbox_urls(&intake.profile.remote, &store_path)?;
        }
        let backend = aida_core::GitBackend::new(&store_path)?;
        let store = aida_core::DatabaseBackend::load(&backend)?;
        let target = target
            .as_ref()
            .map(|id| {
                store
                    .get_requirement_unambiguous(id)?
                    .map(|r| r.id.to_string())
                    .context("Destination not found")
            })
            .transpose()?;
        let existing = intake.private.read(&journal_name)?;
        let journal = if let Some(bytes) = &existing {
            let journal: Journal = serde_json::from_slice(bytes)?;
            if !matches!(journal.version, 1 | 2)
                || journal.checksum != checksum
                || journal.action != action
                || journal.target != target
                || journal.store != store_path
                || uuid::Uuid::parse_str(&journal.operation).is_err()
            {
                bail!("Unresolved processing operation has different parameters");
            }
            journal
        } else {
            anyhow::ensure!(!unmarked, "{REQUIRES_INBOX}");
            anyhow::ensure!(
                action != Action::Create || !title.contains('\0'),
                "Spec writer cannot accept a NUL in the title; retry is available"
            );
            let journal = Journal {
                version: 2,
                checksum: checksum.into(),
                action,
                target,
                operation: uuid::Uuid::new_v4().to_string(),
                store: store_path,
            };
            intake
                .private
                .write(&journal_name, &serde_json::to_vec(&journal)?)?;
            journal
        };
        operation = journal.operation.clone();
        if existing.is_some() {
            destination = evidence(&journal)?;
        }
        if destination.is_none() {
            anyhow::ensure!(!unmarked, "{REQUIRES_INBOX}");
            // A complete scan under the store lock found no write, and this
            // process holds the message lock an earlier live writer would
            // still hold, so replay under the SAME operation: its marker is
            // unchanged and the search after the child finds any write.
            // trace:BUG-2881 | ai:claude
            anyhow::ensure!(
                intake.message_lock.is_some(),
                "Message lock not held; refusing to write"
            );
            let marker = format!("intake-op:{}", journal.operation);
            let tags = finding_tags
                .as_ref()
                .map(|t| format!("{marker},{t}"))
                .unwrap_or_else(|| marker.clone());
            // Reuse normal CLI authorization and canonical writers, never bypass
            // role, transport, hypothesis or store mutation policy here.
            let mut cmd = Command::new(crate::resolve_aida_exe());
            for key in GIT_DIRECTORY_SELECTORS {
                cmd.env_remove(key);
            }
            aida_core::launch_policy::inherit_intake_lock(
                &mut cmd,
                intake.message_lock.as_ref().unwrap(),
            );
            let (ceiling_key, ceiling_value) = crate::bg_wait_ceiling_env(None);
            cmd.env_remove("AIDA_STORE")
                .env(
                    aida_core::store_locate::INTENT_WRITER_STORE_ENV,
                    &journal.store,
                )
                .env("AIDA_HEADLESS", "1")
                .envs(crate::headless_wait_envs(ceiling_key, &ceiling_value));
            // The writer gives up on a busy store before the 30 s deadline
            // below, so a busy store is reported, never a killed writer.
            // trace:BUG-2881 | ai:claude
            let lock_secs = aida_core::exec_context::Environment::capture()
                .var("AIDA_STORE_LOCK_TIMEOUT_SECS")
                .ok()
                .and_then(|v| v.parse::<u64>().ok())
                .map_or(20, |secs| secs.min(20));
            cmd.env("AIDA_STORE_LOCK_TIMEOUT_SECS", lock_secs.to_string());
            let body;
            if action == Action::Create {
                cmd.arg("add").arg(format!("--title={}", title)).args([
                    "--description-stdin",
                    "--type",
                    "task",
                    "--status",
                    "draft",
                    "--tags",
                    &tags,
                    "--format",
                    "human",
                ]);
                body = body_text.clone();
            } else {
                cmd.args([
                    "comment",
                    "add",
                    journal.target.as_deref().unwrap(),
                    "--stdin",
                    "--format",
                    "human",
                ]);
                body = format!("{}\n\n{}\n\n[{marker}]", title, body_text);
            }
            let result = transport_process::bounded_with_stderr(
                cmd,
                body.as_bytes(),
                CAP,
                Instant::now() + Duration::from_secs(30),
            );
            use std::os::unix::process::ExitStatusExt;
            const UNCERTAIN: &str = concat!(
                "Spec writer may have written; journal retained for manual reconciliation.",
                reconcile_hint!()
            );
            if matches!(&result, Err(err) if err.is::<transport_process::SpawnFailed>()) {
                intake.private.remove(&journal_name)?;
                bail!(
                    "Spec writer did not start; retry is available: {}",
                    transport_process::SpawnFailed
                );
            }
            let stopped = !matches!(&result, Ok((status, ..)) if status.signal().is_none());
            let found = evidence(&journal);
            // The writer itself refused because it never got the store lock,
            // and the scan after it found no write: nothing was written, and
            // the same command replays this operation once. trace:BUG-2881 | ai:claude
            if found.is_err()
                && matches!(&result, Ok((status, _, stderr))
                    if status.code().is_some_and(|code| code != 0) && store_busy(stderr))
            {
                bail!("The store is busy: the spec writer did not get the store lock, so nothing was written. Running the same `aida intent process` command again is safe once the store is free; it writes the spec once.");
            }
            destination = if stopped {
                found.context(UNCERTAIN)
            } else {
                found
            }?;
            if destination.is_none() {
                let (status, _, stderr) = result.context(UNCERTAIN)?;
                anyhow::ensure!(!stopped && !status.success(), "{UNCERTAIN}");
                intake.private.remove(&journal_name)?;
                bail!(
                    "Spec writer made no confirmed write; retry is available: {}",
                    String::from_utf8_lossy(&stderr)
                );
            }
            if let Ok((_, _, stderr)) = result {
                eprint!("{}", String::from_utf8_lossy(&stderr));
            }
        }
        if intake.profile.inbox {
            check_inbox_urls(&intake.profile.remote, &journal.store)?;
        }
    } else if intake.private.read(&journal_name)?.is_some() {
        bail!("Unresolved spec write; cannot dismiss before reconciliation");
    }
    let receipt = Receipt {
        version: 1,
        checksum: checksum.into(),
        action,
        operation,
        destination,
    };
    // The receipt is published before it becomes local history. If that fails
    // after a spec write, the journal stays and the same command recovers the
    // confirmed write from its marker and publishes the receipt without a
    // second write. trace:TASK-3096 | ai:claude
    intake
        .append(&receipt_path, &serde_json::to_vec(&receipt)?)
        .map_err(|error| {
            let recovery = if receipt.destination.is_some() {
                "Spec write confirmed but its receipt is not published yet; rerun the same process command to publish it (no second spec write)"
            } else {
                "Receipt not published; nothing changed, rerun the same process command"
            };
            anyhow::anyhow!("{recovery}: {error:#}")
        })?;
    // Receipt is durable before journal cleanup; retry after either crash is safe.
    intake.private.remove(&journal_name)?;
    print_receipt(&receipt, json)?;
    Ok(())
}

fn legacy_reconcile_notice(journal: &Journal, reconcile: bool) {
    if reconcile && journal.version == 1 {
        eprintln!("Legacy journal: you confirm the earlier writer has stopped.");
    }
}

fn receipt_view(
    receipt: &Receipt,
    store: Option<&aida_core::RequirementsStore>,
) -> Result<serde_json::Value> {
    let mut view = serde_json::to_value(receipt)?;
    if let Some(id) = &receipt.destination {
        // Listing an observation clone needs no store. Keep UUID if unavailable.
        if let Some(store) = store {
            if let Some(req) = store.get_requirement_unambiguous(id)? {
                view["destination"] = serde_json::Value::String(req.friendly_id());
            }
        }
    }
    Ok(view)
}

fn print_receipt(receipt: &Receipt, json: bool) -> Result<()> {
    let store = receipt
        .destination
        .as_ref()
        .and_then(|_| canonical_store().ok().map(|(_, store)| store));
    let view = receipt_view(receipt, store.as_ref())?;
    if json {
        println!("{}", view);
    } else {
        println!(
            "{} {}{}",
            receipt.checksum,
            serde_json::to_value(receipt.action)?.as_str().unwrap(),
            view["destination"]
                .as_str()
                .map(|id| format!(" → {id}"))
                .unwrap_or_default()
        );
    }
    Ok(())
}

// Validate both formats without changing the observation v1 hash contract.
// trace:STORY-2493 | ai:codex
pub(super) fn content_path(bytes: &[u8], patterns: &[String]) -> Result<(&'static str, String)> {
    // Closed parsers refuse malformed kinds and unknown fields. No schema fallback
    // can reinterpret review data as observation prose.
    let kind: serde_json::Value = serde_json::from_slice(bytes)
        .map_err(|_| anyhow::anyhow!("Invalid envelope schema or JSON"))?;
    if kind.get("kind").and_then(serde_json::Value::as_str) == Some("observation") {
        let value = envelope::parse(bytes, patterns)?;
        return Ok(("observations", value.checksum));
    }
    let value = crate::review_envelope::parse(bytes, patterns)?;
    Ok((value.folder(), value.checksum))
}

pub(crate) fn run(command: &IntakeCommand, json_format: bool) -> Result<()> {
    let intake = Intake::open(command)?;
    let json = json_format
        || match command {
            IntakeCommand::Ci { ci_json, .. } => *ci_json,
            IntakeCommand::Enroll { json, .. }
            | IntakeCommand::Publish { json, .. }
            | IntakeCommand::Pull { json }
            | IntakeCommand::List { json, .. }
            | IntakeCommand::Process { json, .. } => *json,
        };
    match command {
        IntakeCommand::Ci { command, .. } => {
            if intake.profile.version == 2 {
                bail!("CI relay requires legacy enrollment");
            }
            crate::ci_relay::run(&intake, command, json)?;
        }
        IntakeCommand::Enroll { .. } => {
            if json {
                println!(
                    "{}",
                    serde_json::json!({"enrolled": true, "branch": intake.profile.output_branch(), "profile": intake.profile, "protection": "unverified", "store_required": intake.profile.inbox})
                );
            } else {
                println!("Enrolled independent intake destination.");
                if intake.profile.version == 2 {
                    println!("Writer protection is unverified; verify remote branch restrictions independently.");
                }
            }
        }
        IntakeCommand::Publish { file, reviewed, .. } => {
            if intake.profile.role == Some(IntakeRole::Processor) {
                bail!("Only an enrolled producer may publish observations; processors use process");
            }
            let sent = if let Some(file) = file {
                let bytes = envelope::read_bounded(file, ENVELOPE_LIMIT)?;
                let (folder, checksum) = content_path(&bytes, &intake.profile.deny_patterns)?;
                if !reviewed && folder != "review-verdicts" {
                    bail!("Publication requires explicit --reviewed confirmation");
                }
                intake.append(&format!("{folder}/{checksum}.json"), &bytes).map_err(|error| {
                    // trace:BUG-2883.ac46b30e | ai:codex
                    let path = file.display().to_string();
                    let path = if path.chars().any(char::is_control) {
                        path.escape_debug().to_string()
                    } else {
                        path
                    };
                    anyhow::anyhow!("{error:#}\nThis message is not saved here. Run the same command again with its --file; that is safe also if the message did arrive.\nFile: {path}")
                })?
            } else {
                intake.sync()?;
                intake.push()?
            };
            if json {
                // trace:BUG-2883.ac7bc4c4 | ai:codex
                let mut out = serde_json::json!({"published": sent > 0, "sent": sent, "branch": intake.profile.output_branch()});
                if sent == 0 && file.is_some() {
                    out["already_published"] = true.into();
                }
                println!("{out}");
            } else if sent > 0 {
                let suffix = if sent == 1 { "" } else { "s" };
                println!("Published {sent} intake record{suffix}.");
            } else if file.is_some() {
                println!("This message was already published; nothing was sent.");
            } else {
                println!("Nothing to publish: the destination already has every accepted record. A message from a failed publish is not kept; publish it again with --file.");
            }
        }
        IntakeCommand::Pull { .. } => {
            let found = intake.sync()?;
            let files = intake.files()?;
            let unknown: Vec<_> = files
                .keys()
                .filter(|path| {
                    path.starts_with("receipts/")
                        && !files.contains_key(&path.replacen("receipts/", "observations/", 1))
                        && !files.contains_key(&path.replacen("receipts/", "findings/", 1))
                })
                .map(|path| {
                    path.trim_start_matches("receipts/")
                        .trim_end_matches(".json")
                })
                .collect();
            if json {
                println!(
                    "{}",
                    serde_json::json!({"pulled": true, "branch": intake.profile.output_branch(), "remote_empty": !found, "receipts_for_unknown_observations": unknown})
                );
            } else if found {
                println!("Pulled validated intake history.");
                if !unknown.is_empty() {
                    println!(
                        "{} receipt(s) for unknown observations (audit only).",
                        unknown.len()
                    );
                }
            } else {
                println!("Pulled: the intake destination has no history yet.");
            }
        }
        IntakeCommand::List { all, .. } => {
            let files = intake.files()?;
            let store = if *all {
                canonical_store().ok().map(|(_, store)| store)
            } else {
                None
            };
            let mut rows = Vec::new();
            for (_path, bytes) in files.iter().filter(|(p, _)| {
                matches!(
                    p.split('/').next(),
                    Some("observations" | "findings" | "review-verdicts")
                )
            }) {
                let (folder, checksum) = content_path(bytes, &intake.profile.deny_patterns)?;
                let title = if folder == "observations" {
                    envelope::parse(bytes, &intake.profile.deny_patterns)?.title
                } else if folder == "findings" {
                    match crate::review_envelope::parse(bytes, &intake.profile.deny_patterns)?
                        .payload
                    {
                        crate::review_envelope::Payload::Finding(f) => f.title,
                        _ => unreachable!(),
                    }
                } else {
                    "Pending verdict (no gate credit)".into()
                };
                let receipt = (folder != "review-verdicts")
                    .then(|| files.get(&format!("receipts/{checksum}.json")))
                    .flatten()
                    .map(|b| serde_json::from_slice::<Receipt>(b))
                    .transpose()?;
                if *all || receipt.is_none() {
                    rows.push(serde_json::json!({"label": format!("INTENT-{}", &checksum[..12]), "checksum": checksum, "kind": folder, "title": title, "state": if receipt.is_some() {"processed"} else {"pending"}, "receipt": receipt.as_ref().map(|r| receipt_view(r, store.as_ref())).transpose()?}));
                }
            }
            let stamp = intake.checkout.read("aida-last-pull").ok().flatten();
            let last_pull = stamp.and_then(|b| DateTime::parse_from_rfc3339(&text(b).ok()?).ok());
            if json {
                let last_pull = last_pull.map(|time| time.to_rfc3339());
                let view = serde_json::json!({"last_pull": last_pull, "messages": rows});
                println!("{view}");
            } else {
                if let Some(time) = last_pull {
                    let age = Utc::now().signed_duration_since(time);
                    let time = time.to_rfc3339();
                    if age < chrono::TimeDelta::zero() {
                        eprintln!("Last pull: {time}.");
                    } else {
                        let (count, unit) = match age.num_hours() {
                            0 => (age.num_minutes(), "minute"),
                            1..=23 => (age.num_hours(), "hour"),
                            _ => (age.num_days(), "day"),
                        };
                        let plural = if count == 1 { "" } else { "s" };
                        eprintln!("Last pull: {time} ({count} {unit}{plural} ago).");
                    }
                } else {
                    eprintln!("No pull in this clone yet; run `aida intent pull` to see waiting messages.");
                }
                for row in rows {
                    println!(
                        "{} {} {} {}{}",
                        row["label"].as_str().unwrap(),
                        row["checksum"].as_str().unwrap(),
                        row["state"].as_str().unwrap(),
                        row["title"].as_str().unwrap(),
                        row["receipt"]["destination"]
                            .as_str()
                            .map(|id| format!(" → {id}"))
                            .unwrap_or_default()
                    );
                }
            }
        }
        IntakeCommand::Process {
            checksum,
            action,
            target,
            reconcile,
            ..
        } => process(&intake, checksum, *action, target, *reconcile, json)?,
    }
    Ok(())
}

// Only the writer's own lock refusal marks a busy store. trace:BUG-2881 | ai:claude
#[cfg(test)]
mod bug_2881_busy_tests {
    #[test]
    fn bug_2881_store_busy_is_the_writers_lock_refusal_only() {
        assert!(super::store_busy(
            b"Error: Timed out after 1s waiting for the store write lock /s/.aida/store-write.lock (pid 7). Another AIDA command is writing the store; retry when it finishes.\n"
        ));
        assert!(super::store_busy(
            b"Error: Gave up waiting for the store write lock /s at the 30s fail-fast deadline\n"
        ));
        assert!(!super::store_busy(
            b"aida: still waiting for the store write lock: disk busy.\nError: push refused\n"
        ));
        assert!(!super::store_busy(
            b"Error: Timed out after 5s waiting for the network\n"
        ));
    }
}

// trace:BUG-2881 | ai:codex
#[cfg(test)]
mod bug_2881_git_lock_tests {
    use super::*;

    #[test]
    fn bug_2877_cached_checksum_must_match_filename() {
        let key = ("observations".into(), "blob".into());
        let mut cache = CheckedMessages::from([(key, ("observations", "sum".into(), None))]);
        let path = ("observations", "different");
        let error = check_message(&mut cache, path, ("blob", b""), "", &[]).unwrap_err();
        assert_eq!(error.to_string(), "Intake digest filename mismatch");
    }

    fn receipt_intake(root: &Path) -> Result<Intake> {
        let worktree = root.join("intake/worktree");
        let git_dir = worktree.join(".git");
        let mut dirs = fs::DirBuilder::new();
        dirs.mode(0o700).recursive(true).create(&git_dir)?;
        git(&worktree, &["init", "--quiet", "--template="], &[])?;
        let private = Private::open(&root.join("intake"))?;
        let writer = "a".repeat(32);
        Ok(Intake {
            _lock: private.lock()?,
            private,
            checkout: Private::open(&git_dir)?,
            worktree,
            ci_snapshot: RefCell::default(),
            verified_ci: RefCell::default(),
            profile: Profile {
                version: 2,
                remote: root.join("remote").display().to_string(),
                deny_patterns: vec![],
                inbox: false,
                role: Some(IntakeRole::Processor),
                producer_branch: Some(format!("refs/heads/aida-feedback-{}", "b".repeat(32))),
                receipt_branches: vec![format!("refs/heads/aida-feedback-receipts-{writer}")],
                writer_id: Some(writer),
            },
            message_lock: None,
            blobs: RefCell::default(),
            commits: RefCell::default(),
            prefetch_failed: Cell::default(),
            prefetch_left: Cell::new(PREFETCH_LIMIT),
            checked: RefCell::default(),
        })
    }

    // trace:BUG-2877 | ai:codex
    #[test]
    fn bug_2877_repeated_files_are_checked_once() -> Result<()> {
        CONTENT_CHECKS.set(0);
        let temp = tempfile::tempdir()?;
        let intake = receipt_intake(temp.path())?;
        let mut tip = None;
        for n in 1..=4 {
            let receipt = Receipt {
                version: 1,
                checksum: format!("{n:064x}"),
                action: Action::Dismiss,
                operation: uuid::Uuid::from_u128(n).to_string(),
                destination: None,
            };
            let path = format!("receipts/{}.json", receipt.checksum);
            tip = Some(intake.build(tip.as_deref(), &path, &serde_json::to_vec(&receipt)?)?);
        }
        let tip = tip.unwrap();
        intake.history(&tip)?;
        intake.history(&tip)?;
        assert_eq!(CONTENT_CHECKS.get(), 4);
        Ok(())
    }

    fn one_receipt(intake: &Intake) -> Result<String> {
        let receipt = Receipt {
            version: 1,
            checksum: "1".repeat(64),
            action: Action::Dismiss,
            operation: uuid::Uuid::from_u128(1).to_string(),
            destination: None,
        };
        let path = format!("receipts/{}.json", receipt.checksum);
        intake.build(None, &path, &serde_json::to_vec(&receipt)?)
    }

    // trace:BUG-2877 | ai:claude
    #[test]
    fn bug_2877_expired_read_ahead_keeps_nothing() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let intake = receipt_intake(temp.path())?;
        let tip = one_receipt(&intake)?;
        let sizes = || (intake.commits.borrow().len(), intake.blobs.borrow().len());
        assert_eq!(sizes(), (1, 1));
        intake.commits.borrow_mut().clear();
        intake.blobs.borrow_mut().clear();
        assert!(intake.prefetch(&tip, &[&tip], Instant::now()).is_err());
        assert_eq!(sizes(), (0, 0));
        Ok(())
    }

    // The deadline moves by exactly what the budget loses, however long a read-ahead takes.
    // trace:BUG-2877 | ai:codex
    #[test]
    fn bug_2877_read_ahead_gives_its_time_back_from_one_budget() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let intake = receipt_intake(temp.path())?;
        let tip = one_receipt(&intake)?;
        let sizes = || (intake.commits.borrow().len(), intake.blobs.borrow().len());
        let start = Instant::now() + Duration::from_secs(30);
        let (mut deadline, mut last) = (start, start);
        // The set-up checks a history too, and spends a little.
        let budget = intake.prefetch_left.get();
        assert!(budget < PREFETCH_LIMIT);
        let none = "0".repeat(40);
        // Reads two objects; finds nothing to read; fails.
        for (tip, ids, failed) in [
            (&tip, vec![tip.as_str()], false),
            (&tip, vec![], false),
            (&none, vec![], true),
        ] {
            if deadline == start {
                (intake.commits.take(), intake.blobs.take());
            }
            intake.read_ahead(tip, &ids, &mut deadline);
            assert!(deadline > last && sizes() == (1, 1));
            assert_eq!(deadline - start, budget - intake.prefetch_left.get());
            assert_eq!(intake.prefetch_failed.get(), failed);
            last = deadline;
        }
        // None starts after a failure, and none without budget.
        (intake.commits.take(), intake.blobs.take());
        intake.read_ahead(&tip, &[&tip], &mut deadline);
        assert!(deadline == last && sizes() == (0, 0));
        // One that has only a rest of the budget ends with it.
        intake.prefetch_failed.set(false);
        intake.prefetch_left.set(Duration::from_nanos(1));
        intake.read_ahead(&tip, &[&tip], &mut deadline);
        assert!(intake.prefetch_failed.replace(false) && sizes() == (0, 0));
        assert_eq!(intake.prefetch_left.get(), Duration::ZERO);
        last = deadline;
        intake.read_ahead(&tip, &[&tip], &mut deadline);
        assert!(deadline == last && sizes() == (0, 0) && !intake.prefetch_failed.get());
        Ok(())
    }

    // trace:BUG-2877 | ai:codex
    #[test]
    fn bug_2877_size_lines_have_one_form() {
        let huge = format!("a1 blob {}", "9".repeat(40));
        for (line, size) in [
            ("a1 missing", None),
            ("a1 blob 0", Some(("blob", 0))),
            ("a1 tag 12", Some(("tag", 12))),
            (&huge, Some(("blob", usize::MAX))),
        ] {
            assert_eq!(size_line("a1", line).unwrap(), size, "{line}");
        }
        for line in [
            "",
            "a1",
            "a1 ",
            "a1 blob",
            "a1 blob ",
            "a1 blob bogus",
            "a1 blob +5",
            "a1 blob 5 ",
            "a1 blob 5\r",
            "a1 blob  5",
            "a1 blub 5",
            "a1 missing 5",
            "a1 ambiguous",
            "b2 blob 5",
        ] {
            assert!(size_line("a1", line).is_err(), "{line:?}");
        }
    }

    // trace:BUG-2877 | ai:codex
    #[test]
    fn bug_2877_cached_verdict_stays_bound_to_its_producer() -> Result<()> {
        CONTENT_CHECKS.set(0);
        let reviewer = "a".repeat(32);
        let input = serde_json::json!({
            "version": 1, "kind": "review-verdict", "checksum": "",
            "payload": {"pr": 7, "head_sha": "b".repeat(40), "decision": "approved",
                        "blocking_findings": [], "reviewer_node": &reviewer}
        });
        let bytes = crate::review_envelope::generate(&serde_json::to_vec(&input)?, &[])?;
        let verdict: crate::review_envelope::Envelope = serde_json::from_slice(&bytes)?;
        let producer = format!("refs/heads/aida-feedback-{reviewer}");
        let other = format!("refs/heads/aida-feedback-{}", "c".repeat(32));
        let mut cache = CheckedMessages::new();
        let path = (verdict.folder(), verdict.checksum.as_str());
        let blob = ("verdict-blob", bytes.as_slice());
        check_message(&mut cache, path, blob, &producer, &[])?;
        let error = check_message(&mut cache, path, blob, &other, &[]).unwrap_err();
        let expected = "Verdict node must match enrolled producer identity";
        assert_eq!(error.to_string(), expected);
        check_message(&mut cache, path, blob, &producer, &[])?;
        assert_eq!(cache.len(), 1);
        assert_eq!(CONTENT_CHECKS.get(), 1);
        Ok(())
    }
    #[test]
    fn bug_2881_git_lock_recovery_requires_a_scoped_shell_quoted_path() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        let intake = root.join("aida-intake");
        let worktree = intake.join("worktree");
        let git_dir = worktree.join(".git");
        fs::create_dir_all(&git_dir).unwrap();
        std::os::unix::fs::symlink(&root, git_dir.join("escape")).unwrap();
        std::os::unix::fs::symlink(&git_dir, git_dir.join("alias")).unwrap();
        let message = |path: &Path| {
            let path = path.display();
            let stderr = format!("fatal: Unable to create '{path}': File exists.\n");
            git_lock_recovery(&worktree, stderr.as_bytes())
        };
        for bad in [
            root.join("aida-intake-other/outside.lock"),
            worktree.join("../inside.lock"),
            intake.join("beside.lock"),
            intake.join("aida-transport.lock"),
            intake.join("operation-message.lock"),
            git_dir.join("index"),
            git_dir.join("escape/outside.lock"),
            git_dir.join("alias/index.lock"),
        ] {
            assert!(message(&bad).is_none(), "unexpected hint for {bad:?}");
        }
        let path = git_dir.join("it's locked.lock");
        let expected = format!("rm -- '{}/it'\\''s locked.lock'", git_dir.display());
        fs::create_dir(git_dir.join("packed-refs.lock")).unwrap();
        std::os::unix::fs::symlink(&path, git_dir.join("packed-refs.new")).unwrap();
        fs::write(&path, b"lock").unwrap();
        assert!(message(&path)
            .unwrap()
            .lines()
            .any(|line| line.trim() == expected));

        let stderr = "fatal: update_ref failed for ref 'refs/heads/main': cannot lock ref 'refs/heads/main': Unable to create '.git/rel.lock': File exists.";
        assert!(git_lock_recovery(&worktree, stderr.as_bytes())
            .unwrap()
            .contains(&format!("rm -- '{}/rel.lock'", git_dir.display())));
    }
}
