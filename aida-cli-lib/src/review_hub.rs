//! Team Review Home Base & conflict-free Git metadata ref sync (`STORY-HOME-886`).
//!
//! Stores team review runs and append-only feedback logs on a dedicated Git ref
//! (`refs/aida/reviews` by default, or configurable orphan branch `refs/heads/aida/reviews`)
//! using pure Git object plumbing (`hash-object`, `mktree`, `commit-tree`, `update-ref`).
//!
//! Every review run and feedback batch uses a unique immutable path:
//! - `reviews/<scope>/runs/<head12>-<run_id>.sarif`
//! - `reviews/<scope>/feedback/<ts>-<author>-<rand>.jsonl`
//!
//! Because teammates never mutate the same path, concurrent pushes union-merge
//! automatically with zero merge conflicts and never touch `main` or feature PR branches.
// trace:STORY-b6b1278890774ef993d2ebc327862470-886 | ai:antigravity

use crate::forge::{resolve_forge_kind, ForgeKind};
use crate::forge_lookup::{forge_lookup_output, with_forge_lookup_timeout};
use crate::forge_observed::{observe_open_github_prs_json, Observed};
use crate::review_line_comments::{self as rlc, LineComment, LineCommentsLoadResult};
use crate::review_prepare::{
    handle_review_prepare_in_root, ReviewPrepareArgs, MAX_SARIF_INPUT_BYTES,
};
use crate::{find_project_root, resolve_glab_binary};
use aida_core::exec_context::Environment;
use aida_core::review_engine::extract_all_findings_from_sarif;
use anyhow::{bail, Context, Result};
use clap::Parser;
use colored::Colorize;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsStr;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Duration;

/// Default conflict-free Git namespace ref for team reviews & feedback.
/// Living under `refs/aida/*` avoids triggering CI workflows and never clutters
/// the repository's branch list; hosts restricting custom refs can pass
/// `--ref refs/heads/aida/reviews` (or `--ref aida/reviews`).
pub(crate) const DEFAULT_REVIEW_SYNC_REF: &str = "refs/aida/reviews";
pub(crate) const DEFAULT_REVIEW_SYNC_REMOTE: &str = "origin";
const FORGE_LIST_TIMEOUT: Duration = Duration::from_secs(15);
const MAX_PUSH_RETRIES: usize = 3;

/// Long help for `aida review sync`.
// trace:STORY-b6b1278890774ef993d2ebc327862470-886 | ai:antigravity
pub(crate) const SYNC_LONG_HELP: &str = "\
Sync team code-review runs and feedback logs over Git without touching `main`
or feature PR branches.

Artifacts are stored as immutable, uniquely named files under a dedicated Git
ref (`refs/aida/reviews` by default; pass `--ref aida/reviews` to use an orphan
branch `refs/heads/aida/reviews`):

  reviews/<scope>/runs/<head12>-<run_id>.sarif
  reviews/<scope>/feedback/<ts>-<author>-<rand>.jsonl

Because every run and feedback batch writes to a unique path, concurrent pushes
union-merge automatically with zero merge conflicts.";

/// CLI arguments for `aida review sync`.
// trace:STORY-b6b1278890774ef993d2ebc327862470-886 | ai:antigravity
#[derive(Parser, Debug, Default, Clone)]
pub struct ReviewSyncArgs {
    /// Fetch and union-merge team reviews and feedback from the remote ref.
    #[clap(long)]
    pub pull: bool,

    /// Publish local review runs and feedback logs to the remote ref with
    /// automatic conflict-free union-merge retries.
    #[clap(long)]
    pub push: bool,

    /// Inspect local synced scopes, runs, and feedback counts without network I/O.
    #[clap(long)]
    pub status: bool,

    /// Git remote to sync with (default: `origin`).
    #[clap(long, value_name = "REMOTE", default_value = DEFAULT_REVIEW_SYNC_REMOTE)]
    pub remote: String,

    /// Target Git ref for review metadata (default: `refs/aida/reviews`).
    /// Shorthand names without `refs/` expand to orphan branch `refs/heads/<name>`.
    #[clap(long = "ref", value_name = "REF", default_value = DEFAULT_REVIEW_SYNC_REF)]
    pub sync_ref: String,

    /// Scope label when publishing local `.aida/reviews/` files (defaults to current branch).
    #[clap(long, value_name = "SCOPE")]
    pub scope: Option<String>,

    /// Emit machine-readable JSON output.
    #[clap(long)]
    pub json: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct SyncedRunSummary {
    pub scope: String,
    pub path: String,
    pub blob_oid: String,
    pub head_sha: String,
    pub confirmed_count: usize,
    pub high_count: usize,
    pub medium_count: usize,
    pub low_count: usize,
    pub fix_ready_count: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct SyncedScopeSummary {
    pub scope: String,
    pub latest_run: Option<SyncedRunSummary>,
    pub run_count: usize,
    pub feedback_file_count: usize,
    pub approvals: usize,
    pub thumbs_up: usize,
    pub thumbs_down: usize,
    pub comments: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct HomeBasePrItem {
    pub scope: String,
    pub number: u64,
    pub kind: String, // "PR" | "MR"
    pub title: String,
    pub author: String,
    pub url: String,
    pub head_branch: String,
    pub base_branch: String,
    pub head_sha: String,
    pub is_draft: bool,
    pub ci_status: String,
    pub updated_at: String,
    /// `"current"` | `"stale"` | `"unreviewed"`
    pub review_status: String,
    pub reviewed_sha: Option<String>,
    pub confirmed_count: usize,
    pub high_count: usize,
    pub approvals: usize,
    pub thumbs_up: usize,
    pub thumbs_down: usize,
    pub comments: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct HomeBaseBranchItem {
    pub scope: String,
    pub branch: String,
    pub base_branch: String,
    pub head_sha: String,
    pub commits_ahead: usize,
    pub is_current: bool,
    pub dirty_tracked_files: usize,
    /// `"current"` | `"stale"` | `"unreviewed"`
    pub review_status: String,
    pub confirmed_count: usize,
    pub high_count: usize,
    pub approvals: usize,
    pub thumbs_up: usize,
    pub thumbs_down: usize,
    pub comments: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct HomeBaseWorktreeItem {
    pub path: String,
    pub branch: String,
    pub head_sha: String,
    pub is_current: bool,
    pub dirty_tracked_files: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct HomeBaseSnapshot {
    pub repo_name: String,
    pub forge: String, // "github" | "gitlab" | "git"
    pub remote: String,
    pub sync_ref: String,
    pub has_remote: bool,
    pub current_branch: String,
    pub prs: Vec<HomeBasePrItem>,
    pub local_branches: Vec<HomeBaseBranchItem>,
    pub local_worktrees: Vec<HomeBaseWorktreeItem>,
    pub forge_note: Option<String>,
    pub synced_scopes: Vec<SyncedScopeSummary>,
    #[serde(default)]
    pub work_items: Vec<crate::review_work_items::WorkItemGroup>,
    #[serde(default)]
    pub provider_statuses: Vec<crate::review_work_items::WorkItemProviderStatus>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct SyncReport {
    pub remote: String,
    pub sync_ref: String,
    pub pulled: bool,
    pub pushed: bool,
    pub local_commit: Option<String>,
    pub published_files: usize,
    pub total_files: usize,
    pub scopes: Vec<SyncedScopeSummary>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub line_comments_warning: Option<String>,
}

pub(crate) const SYNC_PUSH_ABORTED_MSG: &str =
    "active report changed during sync; nothing was published";

type DynBatchFn<'a> =
    &'a mut dyn FnMut(&BTreeMap<String, String>) -> (BTreeMap<String, Vec<u8>>, Option<String>);

#[derive(Default)]
pub(crate) struct SyncPushHooks<'a> {
    pub build_dyn: Option<DynBatchFn<'a>>,
    pub can_push: Option<&'a mut dyn FnMut() -> bool>,
    #[cfg(test)]
    pub before_push: Option<&'a mut dyn FnMut(usize)>,
    #[cfg(test)]
    pub after_push: Option<&'a mut dyn FnMut(usize)>,
}

/// Normalize a user-provided sync ref into a full, safe Git ref name.
/// Shorthand like `aida/reviews` maps to orphan branch `refs/heads/aida/reviews`.
// trace:STORY-b6b1278890774ef993d2ebc327862470-886 | ai:antigravity
pub(crate) fn normalize_sync_ref(raw: &str) -> Result<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(DEFAULT_REVIEW_SYNC_REF.to_string());
    }
    anyhow::ensure!(
        !trimmed.starts_with('-')
            && !trimmed.contains("..")
            && !trimmed.contains("@{")
            && !trimmed.chars().any(|c| c.is_whitespace() || c.is_control()),
        "invalid review sync ref `{trimmed}`"
    );
    if trimmed.starts_with("refs/") {
        Ok(trimmed.to_string())
    } else {
        Ok(format!("refs/heads/{trimmed}"))
    }
}

/// Sanitize a PR/MR or branch scope into a safe single path segment (e.g. `pr-42`, `branch-feat-auth`).
// trace:STORY-b6b1278890774ef993d2ebc327862470-886 | ai:antigravity
pub(crate) fn sanitize_scope_segment(raw: &str) -> String {
    let mut out = String::new();
    for ch in raw.trim().chars() {
        if ch.is_ascii_alphanumeric() || ch == '-' || ch == '_' {
            out.push(ch.to_ascii_lowercase());
        } else if ch == '/' || ch == '.' || ch == ' ' {
            if !out.ends_with('-') {
                out.push('-');
            }
        }
    }
    let trimmed = out.trim_matches('-').to_string();
    if trimmed.is_empty() {
        "local".to_string()
    } else {
        trimmed.chars().take(64).collect()
    }
}

fn write_pipe_bytes<W: Write>(mut writer: W, mut data: &[u8]) -> std::io::Result<()> {
    while !data.is_empty() {
        match writer.write(data) {
            Ok(0) => {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::WriteZero,
                    "short pipe write",
                ))
            }
            Ok(n) => data = &data[n..],
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

fn build_host_git_cmd(root: &Path, args: &[&OsStr]) -> Command {
    let mut cmd = aida_core::git_ops::host_git_command(root);
    cmd.current_dir(root);
    cmd.args(args);
    cmd
}

fn git_run(root: &Path, args: &[&OsStr]) -> Result<Vec<u8>> {
    let sub = args
        .first()
        .map(|s| s.to_string_lossy())
        .unwrap_or_default();
    let out = build_host_git_cmd(root, args)
        .output()
        .with_context(|| format!("run git {sub}"))?;
    anyhow::ensure!(
        out.status.success(),
        "git {sub} failed: {}",
        String::from_utf8_lossy(&out.stderr).trim()
    );
    Ok(out.stdout)
}

fn git_run_with_stdin(root: &Path, args: &[&OsStr], stdin_bytes: &[u8]) -> Result<Vec<u8>> {
    let sub = args
        .first()
        .map(|s| s.to_string_lossy())
        .unwrap_or_default();
    let mut child = build_host_git_cmd(root, args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .with_context(|| format!("spawn git {sub}"))?;
    if let Some(stdin) = child.stdin.take() {
        write_pipe_bytes(stdin, stdin_bytes)
            .with_context(|| format!("write stdin to git {sub}"))?;
    }
    let out = child
        .wait_with_output()
        .with_context(|| format!("wait for git {sub}"))?;
    anyhow::ensure!(
        out.status.success(),
        "git {sub} failed: {}",
        String::from_utf8_lossy(&out.stderr).trim()
    );
    Ok(out.stdout)
}

fn git_resolve_ref_oid(root: &Path, ref_name: &str) -> Option<String> {
    let out = build_host_git_cmd(
        root,
        &[
            OsStr::new("rev-parse"),
            OsStr::new("--verify"),
            OsStr::new("--quiet"),
            OsStr::new(ref_name),
        ],
    )
    .output()
    .ok()?;
    if !out.status.success() {
        return None;
    }
    let s = String::from_utf8_lossy(&out.stdout).trim().to_string();
    (!s.is_empty()).then_some(s)
}

fn git_current_branch(root: &Path) -> String {
    if let Ok(raw) = git_run(
        root,
        &[
            OsStr::new("rev-parse"),
            OsStr::new("--abbrev-ref"),
            OsStr::new("HEAD"),
        ],
    ) {
        let s = String::from_utf8_lossy(&raw).trim().to_string();
        if !s.is_empty() && s != "HEAD" {
            return s;
        }
    }
    "HEAD".to_string()
}

fn git_has_remote(root: &Path, remote: &str) -> bool {
    build_host_git_cmd(
        root,
        &[
            OsStr::new("remote"),
            OsStr::new("get-url"),
            OsStr::new(remote),
        ],
    )
    .output()
    .is_ok_and(|o| o.status.success())
}

pub(crate) fn git_common_dir(root: &Path) -> Result<PathBuf> {
    let raw = git_run(
        root,
        &[OsStr::new("rev-parse"), OsStr::new("--git-common-dir")],
    )?;
    let p = PathBuf::from(String::from_utf8_lossy(&raw).trim());
    Ok(if p.is_absolute() { p } else { root.join(p) })
}

fn short_rand_hex() -> String {
    try_rand_hex().unwrap_or_else(|_| "00000000".to_string())
}

// trace:STORY-b6b1278890774ef993d2ebc327862470-924 | ai:antigravity
fn try_rand_hex() -> Result<String> {
    let mut b = [0u8; 4];
    getrandom::getrandom(&mut b).map_err(|e| anyhow::anyhow!("random generator failed: {e}"))?;
    Ok(format!("{:02x}{:02x}{:02x}{:02x}", b[0], b[1], b[2], b[3]))
}

/// List every blob path -> OID stored in `tree_or_commit`.
// trace:STORY-b6b1278890774ef993d2ebc327862470-886 | ai:antigravity
pub(crate) fn list_ref_blobs(root: &Path, ref_or_oid: &str) -> Result<BTreeMap<String, String>> {
    let mut out = BTreeMap::new();
    let raw = git_run(
        root,
        &[
            OsStr::new("ls-tree"),
            OsStr::new("-r"),
            OsStr::new("-z"),
            OsStr::new(ref_or_oid),
        ],
    )?;
    for entry in raw.split(|&b| b == 0).filter(|s| !s.is_empty()) {
        // Format: "<mode> <type> <oid>\t<path>"
        let Some(tab) = entry.iter().position(|&b| b == b'\t') else {
            continue;
        };
        let meta = std::str::from_utf8(&entry[..tab]).unwrap_or("");
        let path = std::str::from_utf8(&entry[tab + 1..]).unwrap_or("");
        let mut parts = meta.split_whitespace();
        let _mode = parts.next();
        let kind = parts.next();
        let oid = parts.next();
        if kind == Some("blob") && !path.is_empty() {
            if let Some(oid) = oid {
                out.insert(path.to_string(), oid.to_string());
            }
        }
    }
    Ok(out)
}

pub(crate) fn read_ref_blob(root: &Path, oid: &str) -> Result<Vec<u8>> {
    git_run(
        root,
        &[OsStr::new("cat-file"), OsStr::new("blob"), OsStr::new(oid)],
    )
}

fn hash_blob_object(root: &Path, content: &[u8]) -> Result<String> {
    let raw = git_run_with_stdin(
        root,
        &[
            OsStr::new("hash-object"),
            OsStr::new("-w"),
            OsStr::new("--stdin"),
        ],
        content,
    )?;
    let oid = String::from_utf8_lossy(&raw).trim().to_string();
    anyhow::ensure!(!oid.is_empty(), "git hash-object returned empty OID");
    Ok(oid)
}

#[derive(Default)]
struct TreeNode {
    blobs: BTreeMap<String, String>,
    dirs: BTreeMap<String, TreeNode>,
}

impl TreeNode {
    fn insert(&mut self, path: &str, oid: String) {
        let mut parts = path.split('/').filter(|s| !s.is_empty()).peekable();
        let mut cur = self;
        while let Some(part) = parts.next() {
            if parts.peek().is_none() {
                cur.blobs.insert(part.to_string(), oid);
                return;
            }
            cur = cur.dirs.entry(part.to_string()).or_default();
        }
    }

    fn write_mktree(&self, root: &Path) -> Result<String> {
        let mut manifest = String::new();
        for (name, oid) in &self.blobs {
            manifest.push_str(&format!("100644 blob {oid}\t{name}\n"));
        }
        for (name, sub) in &self.dirs {
            let sub_oid = sub.write_mktree(root)?;
            manifest.push_str(&format!("040000 tree {sub_oid}\t{name}\n"));
        }
        let raw = git_run_with_stdin(root, &[OsStr::new("mktree")], manifest.as_bytes())?;
        let oid = String::from_utf8_lossy(&raw).trim().to_string();
        anyhow::ensure!(!oid.is_empty(), "git mktree returned empty OID");
        Ok(oid)
    }
}

fn build_tree_from_blob_map(root: &Path, blobs: &BTreeMap<String, String>) -> Result<String> {
    let mut tree = TreeNode::default();
    for (path, oid) in blobs {
        tree.insert(path, oid.clone());
    }
    tree.write_mktree(root)
}

fn create_commit_object(
    root: &Path,
    tree_oid: &str,
    parents: &[&str],
    message: &str,
) -> Result<String> {
    let mut args: Vec<&OsStr> = vec![OsStr::new("commit-tree"), OsStr::new(tree_oid)];
    for p in parents {
        args.push(OsStr::new("-p"));
        args.push(OsStr::new(p));
    }
    let raw = git_run_with_stdin(root, &args, message.as_bytes())?;
    let oid = String::from_utf8_lossy(&raw).trim().to_string();
    anyhow::ensure!(!oid.is_empty(), "git commit-tree returned empty OID");
    Ok(oid)
}

/// Fetch `remote`'s `ref_name` into an invocation-private ref (never touching `FETCH_HEAD`)
/// and return its commit OID if present on the remote.
// trace:STORY-b6b1278890774ef993d2ebc327862470-886 | ai:antigravity
fn fetch_remote_ref_oid(root: &Path, remote: &str, ref_name: &str) -> Result<Option<String>> {
    if !git_has_remote(root, remote) {
        return Ok(None);
    }
    // Probe with `git ls-remote --exit-code` first: exit 2 means the ref does
    // not exist on the remote yet (clean structured status, no prose parsing).
    let probe = build_host_git_cmd(
        root,
        &[
            OsStr::new("ls-remote"),
            OsStr::new("--exit-code"),
            OsStr::new("--quiet"),
            OsStr::new(remote),
            OsStr::new(ref_name),
        ],
    )
    .output()
    .context("run git ls-remote for review sync ref")?;
    match probe.status.code() {
        Some(2) => return Ok(None),
        Some(0) => {}
        _ => {
            bail!(
                "git ls-remote {remote} {ref_name} failed: {}",
                String::from_utf8_lossy(&probe.stderr).trim()
            );
        }
    }

    let priv_ref = format!(
        "refs/aida/tmp/fetch-{}-{}",
        std::process::id(),
        short_rand_hex()
    );
    let refspec = format!("+{ref_name}:{priv_ref}");
    let out = build_host_git_cmd(
        root,
        &[
            OsStr::new("fetch"),
            OsStr::new("--no-tags"),
            OsStr::new("--quiet"),
            OsStr::new(remote),
            OsStr::new(&refspec),
        ],
    )
    .output()
    .context("run git fetch for review sync ref")?;

    let resolved = if out.status.success() {
        git_resolve_ref_oid(root, &priv_ref)
    } else {
        let _ = build_host_git_cmd(
            root,
            &[
                OsStr::new("update-ref"),
                OsStr::new("-d"),
                OsStr::new(&priv_ref),
            ],
        )
        .output();
        bail!(
            "git fetch {remote} {ref_name} failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        );
    };
    let _ = build_host_git_cmd(
        root,
        &[
            OsStr::new("update-ref"),
            OsStr::new("-d"),
            OsStr::new(&priv_ref),
        ],
    )
    .output();
    Ok(resolved)
}

/// Commit `new_files` (each a unique immutable path under `reviews/<scope>/...`) onto
/// local `ref_name`, unioning with any existing local blobs. Zero working-tree files touched.
// trace:STORY-b6b1278890774ef993d2ebc327862470-886 | ai:antigravity
pub(crate) fn commit_files_to_local_ref(
    root: &Path,
    ref_name: &str,
    new_files: &BTreeMap<String, Vec<u8>>,
    message: &str,
) -> Result<String> {
    let norm_ref = normalize_sync_ref(ref_name)?;
    let parent = git_resolve_ref_oid(root, &norm_ref);
    let mut blobs = match parent.as_deref() {
        Some(oid) => list_ref_blobs(root, oid)?,
        None => BTreeMap::new(),
    };
    let mut changed = false;
    for (path, bytes) in new_files {
        let oid = hash_blob_object(root, bytes)?;
        if blobs.get(path) != Some(&oid) {
            blobs.insert(path.clone(), oid);
            changed = true;
        }
    }
    if !changed {
        if let Some(p) = parent {
            return Ok(p);
        }
    }
    let tree_oid = build_tree_from_blob_map(root, &blobs)?;
    let parent_slice: Vec<&str> = parent.as_deref().into_iter().collect();
    let commit_oid = create_commit_object(root, &tree_oid, &parent_slice, message)?;
    git_run(
        root,
        &[
            OsStr::new("update-ref"),
            OsStr::new(&norm_ref),
            OsStr::new(&commit_oid),
        ],
    )?;
    Ok(commit_oid)
}

/// Conflict-free bidirectional / pull / push sync of `ref_name` with `remote`.
///
/// On push, retries up to 3 times if a teammate pushed concurrently — each retry
/// fetches the new remote tip, builds a union tree of both sides' immutable paths,
/// commits on top of the remote tip, and pushes cleanly with zero merge conflicts.
// trace:STORY-b6b1278890774ef993d2ebc327862470-886 | ai:antigravity
pub(crate) fn sync_review_ref(
    root: &Path,
    remote: &str,
    ref_name: &str,
    pull: bool,
    push: bool,
    extra_files: &BTreeMap<String, Vec<u8>>,
    commit_message: &str,
) -> Result<SyncReport> {
    let h = SyncPushHooks::default();
    let (r, m, f) = (remote, commit_message, extra_files);
    sync_review_ref_with_hooks(root, r, ref_name, pull, push, f, m, h)
}

#[allow(clippy::too_many_arguments)]
// trace:STORY-b6b1278890774ef993d2ebc327862470-924 | ai:antigravity
pub(crate) fn sync_review_ref_with_hooks(
    root: &Path,
    remote: &str,
    ref_name: &str,
    pull: bool,
    push: bool,
    extra_files: &BTreeMap<String, Vec<u8>>,
    commit_message: &str,
    mut hooks: SyncPushHooks<'_>,
) -> Result<SyncReport> {
    let norm_ref = normalize_sync_ref(ref_name)?;
    let has_remote = git_has_remote(root, remote);
    let mut published_files = extra_files.len();
    let mut line_comments_warning = None;

    if !extra_files.is_empty() && !push {
        commit_files_to_local_ref(root, &norm_ref, extra_files, commit_message)?;
    }

    let mut did_pull = false;
    let mut did_push = false;

    if pull && push {
        let ok_pre = hooks.can_push.as_deref_mut().is_none_or(|f| f());
        anyhow::ensure!(ok_pre, "{SYNC_PUSH_ABORTED_MSG}");
    }

    if pull && has_remote {
        if let Some(remote_oid) = fetch_remote_ref_oid(root, remote, &norm_ref)? {
            let local_oid = git_resolve_ref_oid(root, &norm_ref);
            let mut merged = list_ref_blobs(root, &remote_oid)?;
            if let Some(ref loid) = local_oid {
                for (path, oid) in list_ref_blobs(root, loid)? {
                    merged.entry(path).or_insert(oid);
                }
            }
            let merged_tree = build_tree_from_blob_map(root, &merged)?;
            let remote_tree = git_run(
                root,
                &[
                    OsStr::new("rev-parse"),
                    OsStr::new(&format!("{remote_oid}^{{tree}}")),
                ],
            )
            .ok()
            .map(|b| String::from_utf8_lossy(&b).trim().to_string());
            let new_oid = if remote_tree.as_deref() == Some(merged_tree.as_str()) {
                remote_oid.clone()
            } else {
                let mut parents: Vec<&str> = vec![remote_oid.as_str()];
                if let Some(ref loid) = local_oid {
                    if loid != &remote_oid {
                        parents.push(loid.as_str());
                    }
                }
                create_commit_object(
                    root,
                    &merged_tree,
                    &parents,
                    "aida review sync: union-merge team review metadata",
                )?
            };
            git_run(
                root,
                &[
                    OsStr::new("update-ref"),
                    OsStr::new(&norm_ref),
                    OsStr::new(&new_oid),
                ],
            )?;
            did_pull = true;
        }
    }

    if push {
        anyhow::ensure!(
            has_remote,
            "Git remote `{remote}` is not configured in this repository"
        );
        let rev_tree = |oid: &str| {
            git_run(
                root,
                &[
                    OsStr::new("rev-parse"),
                    OsStr::new(&format!("{oid}^{{tree}}")),
                ],
            )
            .ok()
            .map(|b| String::from_utf8_lossy(&b).trim().to_string())
        };
        let is_anc = |anc: &str, desc: &str| {
            anc == desc
                || git_run(
                    root,
                    &[
                        OsStr::new("merge-base"),
                        OsStr::new("--is-ancestor"),
                        OsStr::new(anc),
                        OsStr::new(desc),
                    ],
                )
                .is_ok()
        };
        let mut last_err = None;
        for _attempt in 0..MAX_PUSH_RETRIES {
            if _attempt > 0 || !pull {
                let ok0 = hooks.can_push.as_deref_mut().is_none_or(|f| f());
                anyhow::ensure!(ok0, "{SYNC_PUSH_ABORTED_MSG}");
            }
            let remote_oid = fetch_remote_ref_oid(root, remote, &norm_ref)?;
            let local_oid = git_resolve_ref_oid(root, &norm_ref);
            let mut merged = BTreeMap::new();
            if let Some(ref roid) = remote_oid {
                merged.extend(list_ref_blobs(root, roid)?);
            }
            if let Some(ref loid) = local_oid {
                for (path, oid) in list_ref_blobs(root, loid)? {
                    merged.entry(path).or_insert(oid);
                }
            }
            let (dyn_files, dyn_warn) = hooks
                .build_dyn
                .as_deref_mut()
                .map_or_else(|| (BTreeMap::new(), None), |f| f(&merged));
            line_comments_warning = dyn_warn;
            published_files = extra_files.len() + dyn_files.len();
            for (path, bytes) in extra_files {
                let oid = hash_blob_object(root, bytes)?;
                merged.insert(path.clone(), oid);
            }
            if merged.is_empty() && dyn_files.is_empty() {
                if git_resolve_ref_oid(root, &norm_ref) != local_oid {
                    last_err = Some("local review sync ref moved concurrently during sync".into());
                    continue;
                }
                published_files = 0;
                last_err = None;
                break;
            }
            let merged_tree = build_tree_from_blob_map(root, &merged)?;
            let remote_tree = remote_oid.as_deref().and_then(&rev_tree);
            let local_tree = local_oid.as_deref().and_then(&rev_tree);
            let tip_oid = if remote_oid.is_none() && local_oid.is_none() && merged.is_empty() {
                String::new()
            } else if remote_tree.as_deref() == Some(merged_tree.as_str())
                && local_oid
                    .as_deref()
                    .is_none_or(|l| remote_oid.as_deref().is_some_and(|r| is_anc(l, r)))
            {
                remote_oid.clone().unwrap_or_default()
            } else if remote_oid.is_none() && local_tree.as_deref() == Some(merged_tree.as_str()) {
                local_oid.clone().unwrap_or_default()
            } else {
                let mut parents: Vec<&str> = Vec::new();
                if let Some(ref roid) = remote_oid {
                    parents.push(roid.as_str());
                }
                if let Some(ref loid) = local_oid {
                    if remote_oid.as_deref() != Some(loid.as_str()) {
                        parents.push(loid.as_str());
                    }
                }
                create_commit_object(root, &merged_tree, &parents, commit_message)?
            };
            let upd = |a: &[&str]| git_run(root, &a.iter().map(OsStr::new).collect::<Vec<_>>());
            let expected_local = local_oid.as_deref().unwrap_or("");
            if tip_oid.is_empty() {
                if git_resolve_ref_oid(root, &norm_ref).is_some() {
                    last_err = Some("local review sync ref created concurrently".into());
                    continue;
                }
            } else if let Err(err) = upd(&["update-ref", &norm_ref, &tip_oid, expected_local]) {
                if git_resolve_ref_oid(root, &norm_ref) != local_oid {
                    last_err = Some("local review sync ref moved concurrently during sync".into());
                    continue;
                }
                return Err(err);
            }
            let (refspec, batch_tip) = if dyn_files.is_empty() {
                (format!("{norm_ref}:{norm_ref}"), None)
            } else {
                for (path, bytes) in &dyn_files {
                    merged.insert(path.clone(), hash_blob_object(root, bytes)?);
                }
                let b_tree = build_tree_from_blob_map(root, &merged)?;
                let ps: Vec<&str> = (!tip_oid.is_empty())
                    .then_some(&*tip_oid)
                    .into_iter()
                    .collect();
                let b_oid = create_commit_object(root, &b_tree, &ps, commit_message)?;
                (format!("{b_oid}:{norm_ref}"), Some(b_oid))
            };
            #[cfg(test)]
            if let Some(f) = hooks.before_push.as_deref_mut() {
                f(_attempt);
            }
            let ok1 = hooks.can_push.as_deref_mut().is_none_or(|f| f());
            anyhow::ensure!(ok1, "{SYNC_PUSH_ABORTED_MSG}");
            let push_out = build_host_git_cmd(
                root,
                &[
                    OsStr::new("push"),
                    OsStr::new("--porcelain"),
                    OsStr::new(remote),
                    OsStr::new(&refspec),
                ],
            )
            .output()
            .context("run git push for review sync ref")?;
            if push_out.status.success() {
                #[cfg(test)]
                if let Some(f) = hooks.after_push.as_deref_mut() {
                    f(_attempt);
                }
                if let Some(ref b_oid) = batch_tip {
                    let old = if tip_oid.is_empty() { "" } else { &tip_oid };
                    if upd(&["update-ref", &norm_ref, b_oid, old]).is_err() {
                        let w =
                            "pushed line comments; local ref changed concurrently, pull to merge";
                        line_comments_warning = Some(match line_comments_warning.take() {
                            Some(p) => format!("{p}; {w}"),
                            None => w.into(),
                        });
                    }
                }
                did_push = true;
                last_err = None;
                break;
            }
            // Machine-readable `--porcelain` status: a line starting with `!\t`
            // indicates a rejected ref update (e.g. concurrent teammate push).
            let porcelain = String::from_utf8_lossy(&push_out.stdout);
            let rejected = porcelain.lines().any(|line| line.starts_with("!\t"));
            let stderr = String::from_utf8_lossy(&push_out.stderr).trim().to_string();
            if rejected {
                last_err = Some(if stderr.is_empty() {
                    porcelain.trim().to_string()
                } else {
                    stderr
                });
                continue;
            }
            bail!("git push {remote} {norm_ref} failed: {stderr}");
        }
        if let Some(err) = last_err {
            bail!("git push {remote} {norm_ref} failed after {MAX_PUSH_RETRIES} retries: {err}");
        }
    }

    let local_commit = git_resolve_ref_oid(root, &norm_ref);
    let total_files = match local_commit.as_deref() {
        Some(oid) => list_ref_blobs(root, oid)?.len(),
        None => 0,
    };
    let scopes = load_synced_scopes(root, &norm_ref)?;
    Ok(SyncReport {
        remote: remote.to_string(),
        sync_ref: norm_ref,
        pulled: did_pull,
        pushed: did_push,
        local_commit,
        published_files,
        total_files,
        scopes,
        line_comments_warning,
    })
}

#[derive(Deserialize)]
struct MinimalFeedbackRow {
    #[serde(default)]
    id: String,
    #[serde(default)]
    fingerprint: String,
    #[serde(default)]
    author: String,
    #[serde(default)]
    kind: String,
    #[serde(default)]
    retracted: bool,
}

fn summarize_feedback_blobs(raw_blobs: &[Vec<u8>]) -> (usize, usize, usize, usize) {
    let mut seen_ids: BTreeSet<String> = BTreeSet::new();
    let mut up_state: BTreeMap<(String, String), bool> = BTreeMap::new();
    let mut down_state: BTreeMap<(String, String), bool> = BTreeMap::new();
    let mut app_state: BTreeMap<(String, String), bool> = BTreeMap::new();
    let mut comments = 0usize;

    for blob in raw_blobs {
        let text = String::from_utf8_lossy(blob);
        for line in text.lines() {
            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
            }
            let Ok(row) = serde_json::from_str::<MinimalFeedbackRow>(trimmed) else {
                continue;
            };
            if !row.id.is_empty() && !seen_ids.insert(row.id) {
                continue;
            }
            let key = (row.fingerprint, row.author);
            match row.kind.as_str() {
                "thumbs_up" => {
                    up_state.insert(key, !row.retracted);
                }
                "thumbs_down" => {
                    down_state.insert(key, !row.retracted);
                }
                "approve" => {
                    app_state.insert(key, !row.retracted);
                }
                "comment" if !row.retracted => {
                    comments += 1;
                }
                _ => {}
            }
        }
    }
    let approvals = app_state.values().filter(|&&v| v).count();
    let thumbs_up = up_state.values().filter(|&&v| v).count();
    let thumbs_down = down_state.values().filter(|&&v| v).count();
    (approvals, thumbs_up, thumbs_down, comments)
}

fn summarize_sarif_blob(
    scope: &str,
    path: &str,
    oid: &str,
    raw: &[u8],
) -> Option<SyncedRunSummary> {
    let doc: serde_json::Value = serde_json::from_slice(raw).ok()?;
    let entries = extract_all_findings_from_sarif(&doc);
    let mut confirmed = 0usize;
    let mut high = 0usize;
    let mut med = 0usize;
    let mut low = 0usize;
    let mut fix_ready = 0usize;
    for e in &entries {
        if e.suppressed_reason.is_some() {
            continue;
        }
        confirmed += 1;
        match e.finding.severity.trim().to_ascii_lowercase().as_str() {
            "critical" | "high" => high += 1,
            "medium" => med += 1,
            _ => low += 1,
        }
        if e.finding
            .suggestion_code
            .as_deref()
            .is_some_and(|s| !s.trim().is_empty())
        {
            fix_ready += 1;
        }
    }
    // Extract head SHA prefix from filename `reviews/<scope>/runs/<ts>-<head12>-<rand>.sarif`
    // or fallback to `runs[0].versionControlProvenance[0].revisionId`.
    let rev_from_sarif = doc
        .get("runs")
        .and_then(|r| r.get(0))
        .and_then(|r0| r0.get("versionControlProvenance"))
        .and_then(|v| v.get(0))
        .and_then(|p| p.get("revisionId"))
        .and_then(|s| s.as_str())
        .map(str::to_string);
    let fname = path.rsplit('/').next().unwrap_or("");
    let stem = fname.strip_suffix(".sarif").unwrap_or(fname);
    let sha_from_name = stem
        .split('-')
        .find(|part| {
            part.len() >= 7 && part.len() <= 40 && part.chars().all(|c| c.is_ascii_hexdigit())
        })
        .unwrap_or("")
        .to_string();
    let head_sha = rev_from_sarif.unwrap_or(sha_from_name);

    Some(SyncedRunSummary {
        scope: scope.to_string(),
        path: path.to_string(),
        blob_oid: oid.to_string(),
        head_sha,
        confirmed_count: confirmed,
        high_count: high,
        medium_count: med,
        low_count: low,
        fix_ready_count: fix_ready,
    })
}

/// Summarize every synced review scope currently stored in `ref_name`.
// trace:STORY-b6b1278890774ef993d2ebc327862470-886 | ai:antigravity
pub(crate) fn load_synced_scopes(root: &Path, ref_name: &str) -> Result<Vec<SyncedScopeSummary>> {
    let norm_ref = normalize_sync_ref(ref_name)?;
    let Some(oid) = git_resolve_ref_oid(root, &norm_ref) else {
        return Ok(Vec::new());
    };
    let blobs = list_ref_blobs(root, &oid)?;

    let mut per_scope_runs: BTreeMap<String, Vec<(String, String)>> = BTreeMap::new();
    let mut per_scope_fb: BTreeMap<String, Vec<String>> = BTreeMap::new();

    for (path, blob_oid) in blobs {
        let parts: Vec<&str> = path.split('/').collect();
        if parts.len() < 4 || parts[0] != "reviews" {
            continue;
        }
        let scope = parts[1].to_string();
        if parts[2] == "runs" && path.ends_with(".sarif") {
            per_scope_runs
                .entry(scope)
                .or_default()
                .push((path, blob_oid));
        } else if parts[2] == "feedback" && path.ends_with(".jsonl") {
            per_scope_fb.entry(scope).or_default().push(blob_oid);
        }
    }

    let all_scopes: BTreeSet<String> = per_scope_runs
        .keys()
        .chain(per_scope_fb.keys())
        .cloned()
        .collect();

    let mut summaries = Vec::new();
    for scope in all_scopes {
        let mut runs = per_scope_runs.remove(&scope).unwrap_or_default();
        runs.sort_by(|a, b| a.0.cmp(&b.0));
        let run_count = runs.len();
        let latest_run = runs.last().and_then(|(path, oid)| {
            let raw = read_ref_blob(root, oid).ok()?;
            summarize_sarif_blob(&scope, path, oid, &raw)
        });

        let fb_oids = per_scope_fb.remove(&scope).unwrap_or_default();
        let feedback_file_count = fb_oids.len();
        let fb_blobs: Vec<Vec<u8>> = fb_oids
            .iter()
            .filter_map(|oid| read_ref_blob(root, oid).ok())
            .collect();
        let (approvals, thumbs_up, thumbs_down, comments) = summarize_feedback_blobs(&fb_blobs);

        summaries.push(SyncedScopeSummary {
            scope,
            latest_run,
            run_count,
            feedback_file_count,
            approvals,
            thumbs_up,
            thumbs_down,
            comments,
        });
    }
    Ok(summaries)
}

/// Load the latest SARIF JSON text and concatenated feedback JSONL for `scope` from `ref_name`.
// trace:STORY-b6b1278890774ef993d2ebc327862470-886 | ai:antigravity
pub(crate) fn load_scope_payload(
    root: &Path,
    ref_name: &str,
    scope: &str,
) -> Result<(String, String, String)> {
    let norm_ref = normalize_sync_ref(ref_name)?;
    let oid = git_resolve_ref_oid(root, &norm_ref)
        .with_context(|| format!("review sync ref `{norm_ref}` has no synced runs yet"))?;
    let blobs = list_ref_blobs(root, &oid)?;
    let run_prefix = format!("reviews/{scope}/runs/");
    let fb_prefix = format!("reviews/{scope}/feedback/");

    let mut runs: Vec<(String, String)> = blobs
        .iter()
        .filter(|(p, _)| p.starts_with(&run_prefix) && p.ends_with(".sarif"))
        .map(|(p, o)| (p.clone(), o.clone()))
        .collect();
    runs.sort_by(|a, b| a.0.cmp(&b.0));
    let (latest_path, latest_oid) = runs
        .pop()
        .with_context(|| format!("no synced SARIF runs found for scope `{scope}`"))?;
    let sarif_bytes = read_ref_blob(root, &latest_oid)?;
    let sarif_text = String::from_utf8(sarif_bytes).context("synced SARIF blob is not UTF-8")?;

    let mut fb_combined = String::new();
    for (p, o) in &blobs {
        if p.starts_with(&fb_prefix) && p.ends_with(".jsonl") {
            if let Ok(bytes) = read_ref_blob(root, o) {
                fb_combined.push_str(&String::from_utf8_lossy(&bytes));
                if !fb_combined.ends_with('\n') {
                    fb_combined.push('\n');
                }
            }
        }
    }
    Ok((latest_path, sarif_text, fb_combined))
}

// trace:STORY-b6b1278890774ef993d2ebc327862470-924 | ai:antigravity
pub(crate) fn load_scope_line_comments(
    root: &Path,
    ref_name: &str,
    scope: &str,
) -> LineCommentsLoadResult {
    let Ok(norm) = normalize_sync_ref(ref_name) else {
        return LineCommentsLoadResult {
            comments: Vec::new(),
            omitted: 0,
            warning: Some("synced line comments unavailable: invalid sync ref".into()),
            incomplete: true,
        };
    };
    let Some(oid) = git_resolve_ref_oid(root, &norm) else {
        return LineCommentsLoadResult::default();
    };
    match list_ref_blobs(root, &oid) {
        Ok(blobs) => read_scope_line_comments_from_blobs(root, scope, &blobs),
        Err(_) => LineCommentsLoadResult {
            comments: Vec::new(),
            omitted: 1,
            warning: Some("synced line comments unavailable: failed to read review ref".into()),
            incomplete: true,
        },
    }
}

pub(crate) const MAX_SYNCED_LINE_COMMENT_BATCHES: usize = 256;
#[cfg(test)]
type ReadHold = (
    PathBuf,
    std::sync::mpsc::Sender<()>,
    std::sync::mpsc::Receiver<()>,
);
#[cfg(test)]
pub(crate) static TEST_SYNCED_LC_READ_HOLD: std::sync::Mutex<Option<ReadHold>> =
    std::sync::Mutex::new(None);
#[cfg(test)]
thread_local! {
    static SYNCED_LC_GIT_CALLS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    static SYNCED_LC_TIMEOUT_MS: std::cell::Cell<u64> = const { std::cell::Cell::new(5000) };
}

// trace:STORY-b6b1278890774ef993d2ebc327862470-924 | ai:antigravity
pub(crate) fn read_scope_line_comments_from_blobs(
    root: &Path,
    scope: &str,
    blobs: &BTreeMap<String, String>,
) -> LineCommentsLoadResult {
    read_scope_line_comments_with_stats(root, scope, blobs).0
}

// trace:STORY-b6b1278890774ef993d2ebc327862470-924 | ai:antigravity
fn read_scope_line_comments_with_stats(
    root: &Path,
    scope: &str,
    blobs: &BTreeMap<String, String>,
) -> (LineCommentsLoadResult, usize, u64) {
    use std::io::{BufRead, BufReader, Read};
    let pfx = format!("reviews/{}/line-comments/", sanitize_scope_segment(scope));
    let is_lc = |p: &str| {
        p.strip_prefix(&pfx)
            .is_some_and(|f| !f.contains('/') && f.ends_with(".jsonl"))
    };
    let oids: Vec<&str> = blobs
        .iter()
        .filter(|(p, _)| is_lc(p))
        .map(|(_, o)| o.as_str())
        .collect();
    if oids.is_empty() {
        return (Default::default(), 0, 0);
    }
    #[cfg(test)]
    if let Some((_, tx, rx)) = TEST_SYNCED_LC_READ_HOLD
        .lock()
        .ok()
        .and_then(|mut g| g.take_if(|(p, _, _)| p == root))
    {
        let _ = (
            tx.send(()),
            rx.recv_timeout(std::time::Duration::from_secs(5)),
        );
    }
    let (batch_count, cap) = (oids.len(), MAX_SYNCED_LINE_COMMENT_BATCHES);
    let (mut cut, mut om) = (batch_count > cap, batch_count.saturating_sub(cap));
    let oids = &oids[..batch_count.min(cap)];
    #[cfg(test)]
    SYNCED_LC_GIT_CALLS.with(|c| c.set(c.get() + 1));
    let mut cmd = build_host_git_cmd(root, &[OsStr::new("cat-file"), OsStr::new("--batch")]);
    cmd.stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    let Ok(mut child) = cmd.spawn() else {
        let warning = Some("failed reading synced line comments".into());
        let r = LineCommentsLoadResult {
            omitted: oids.len() + om,
            warning,
            incomplete: true,
            ..Default::default()
        };
        return (r, batch_count, 0);
    };
    #[cfg(test)]
    let dur = Duration::from_millis(SYNCED_LC_TIMEOUT_MS.with(|c| c.get()));
    #[cfg(not(test))]
    let dur = Duration::from_secs(5);
    let dl = std::time::Instant::now() + dur;
    let inp: String = oids.iter().map(|o| format!("{o}\n")).collect();
    let expected = oids.len();
    let (sin, sout) = (child.stdin.take(), child.stdout.take());
    std::thread::spawn(move || {
        let _ = sin.map(|mut w| write_pipe_bytes(&mut w, inp.as_bytes()));
    });
    enum ReadMsg {
        Batch(Vec<u8>),
        Missing,
        Abort,
    }
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let (mut r_used, mut r_rd) = (0u64, 0usize);
        if let Some(out) = sout {
            let (mut rdr, mut hdr) = (BufReader::new(out), String::new());
            while r_rd < expected {
                hdr.clear();
                if rdr.read_line(&mut hdr).unwrap_or(0) == 0 {
                    let _ = tx.send(ReadMsg::Abort);
                    return;
                }
                let mut p = hdr.split_whitespace();
                let (_, kind, sz_s) = (p.next(), p.next(), p.next());
                let Ok(sz) = sz_s.unwrap_or("").parse::<u64>() else {
                    r_rd += 1;
                    let _ = tx.send(ReadMsg::Missing);
                    continue;
                };
                if kind != Some("blob") || r_used.saturating_add(sz) > rlc::MAX_LINE_COMMENTS_BYTES
                {
                    let _ = tx.send(ReadMsg::Abort);
                    return;
                }
                let (mut buf, mut nl) = (vec![0u8; sz as usize], [0u8; 1]);
                if rdr.read_exact(&mut buf).is_err()
                    || rdr.read_exact(&mut nl).is_err()
                    || nl[0] != b'\n'
                {
                    let _ = tx.send(ReadMsg::Abort);
                    return;
                }
                r_used += sz;
                r_rd += 1;
                let _ = tx.send(ReadMsg::Batch(buf));
            }
        }
    });
    let (mut map, mut bad, mut used, mut rd) = (BTreeMap::new(), BTreeSet::new(), 0u64, 0usize);
    let mut kill_child = false;
    let mut apply = |msg: ReadMsg| -> bool {
        match msg {
            ReadMsg::Batch(buf) => {
                let sz = buf.len() as u64;
                let parsed = rlc::parse_line_comments_bytes(&buf);
                (used, rd, om) = (used + sz, rd + 1, om + parsed.omitted);
                for c in parsed.comments {
                    rlc::fold_synced_comment(&mut map, &mut bad, c, false);
                }
                true
            }
            ReadMsg::Missing => {
                (cut, om, rd) = (true, om + 1, rd + 1);
                true
            }
            ReadMsg::Abort => {
                (cut, kill_child) = (true, true);
                false
            }
        }
    };
    loop {
        let rem = dl.saturating_duration_since(std::time::Instant::now());
        match rx.recv_timeout(rem) {
            Ok(msg) => {
                if !apply(msg) {
                    break;
                }
            }
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                while let Ok(msg) = rx.try_recv() {
                    if !apply(msg) {
                        break;
                    }
                }
                (cut, kill_child) = (true, true);
                break;
            }
        }
    }
    if kill_child {
        let _ = (child.kill(), child.wait());
    } else {
        let ok = loop {
            match child.try_wait() {
                Ok(Some(st)) => break st.success(),
                Ok(None) if std::time::Instant::now() < dl => {
                    std::thread::sleep(Duration::from_millis(5));
                }
                _ => {
                    let _ = (child.kill(), child.wait());
                    break false;
                }
            }
        };
        cut |= !ok;
    }
    if rd < expected {
        cut = true;
        om += expected.saturating_sub(rd);
    }
    let mut comments: Vec<_> = map.into_values().collect();
    comments.sort_by(|a, b| (&a.timestamp, &a.id).cmp(&(&b.timestamp, &b.id)));
    let inc = cut || om > 0;
    let mut w = Vec::new();
    if inc {
        w.push(format!("synced line comments incomplete; {om} omitted"));
    }
    if !bad.is_empty() {
        let ids: Vec<_> = bad.into_iter().collect();
        w.push(format!("conflicting synced batches ({})", ids.join(", ")));
    }
    let warning = (!w.is_empty()).then(|| w.join("; "));
    let res = LineCommentsLoadResult {
        comments,
        omitted: om,
        warning,
        incomplete: inc,
    };
    (res, batch_count, used)
}

// trace:STORY-b6b1278890774ef993d2ebc327862470-924 | ai:antigravity
pub(crate) fn build_unpublished_line_comments_batch(
    root: &Path,
    scope: &str,
    author: &str,
    local: &[LineComment],
    blobs: &BTreeMap<String, String>,
    allow: impl FnMut(&LineComment) -> bool,
) -> (BTreeMap<String, Vec<u8>>, Option<String>) {
    build_unpublished_line_comments_batch_with_rng(
        root,
        scope,
        author,
        local,
        blobs,
        allow,
        try_rand_hex,
    )
}

// trace:STORY-b6b1278890774ef993d2ebc327862470-924 | ai:antigravity
fn build_unpublished_line_comments_batch_with_rng(
    root: &Path,
    scope: &str,
    author: &str,
    local: &[LineComment],
    blobs: &BTreeMap<String, String>,
    mut allow: impl FnMut(&LineComment) -> bool,
    mut rng: impl FnMut() -> Result<String>,
) -> (BTreeMap<String, Vec<u8>>, Option<String>) {
    if local.is_empty() {
        return (BTreeMap::new(), None);
    }
    let (synced, batch_count, synced_bytes) =
        read_scope_line_comments_with_stats(root, scope, blobs);
    if synced.incomplete {
        let m = synced.warning.unwrap_or_else(|| "incomplete".into());
        return (
            BTreeMap::new(),
            Some(format!("line comments not published: {m}")),
        );
    }
    let seen: BTreeSet<&str> = synced.comments.iter().map(|c| c.id.as_str()).collect();
    let keep: Vec<_> = local
        .iter()
        .filter(|c| !seen.contains(c.id.as_str()) && allow(c))
        .cloned()
        .collect();
    let jsonl = rlc::serialize_line_comments_jsonl(&keep);
    if jsonl.trim().is_empty() {
        return (BTreeMap::new(), None);
    }
    if batch_count + 1 > MAX_SYNCED_LINE_COMMENT_BATCHES {
        let w = "line comments not published: scope reached 256 synced batches limit";
        return (BTreeMap::new(), Some(w.into()));
    }
    if synced_bytes.saturating_add(jsonl.len() as u64) > rlc::MAX_LINE_COMMENTS_BYTES {
        let w = "line comments not published: scope would exceed 2 MiB synced line-comments limit";
        return (BTreeMap::new(), Some(w.into()));
    }
    let (sc, au) = (
        sanitize_scope_segment(scope),
        sanitize_scope_segment(author),
    );
    let ts = chrono::Utc::now().format("%Y%m%dT%H%M%SZ");
    for _ in 0..8 {
        let Ok(sfx) = rng() else {
            let w = "line comments not published: random generator unavailable";
            return (BTreeMap::new(), Some(w.into()));
        };
        let k = format!("reviews/{sc}/line-comments/{ts}-{au}-{sfx}.jsonl");
        if !blobs.contains_key(&k) {
            return (BTreeMap::from([(k, jsonl.into_bytes())]), None);
        }
    }
    let w = "line comments not published: could not allocate unique batch path";
    (BTreeMap::new(), Some(w.into()))
}

/// Build immutable path + bytes payload for publishing a SARIF run and optional feedback JSONL.
// trace:STORY-b6b1278890774ef993d2ebc327862470-886 | ai:antigravity
pub(crate) fn build_publish_payload(
    scope: &str,
    head_sha: &str,
    sarif_json: Option<&str>,
    feedback_jsonl: Option<&str>,
    author: &str,
) -> BTreeMap<String, Vec<u8>> {
    let mut files = BTreeMap::new();
    let scope_clean = sanitize_scope_segment(scope);
    let ts = chrono::Utc::now().format("%Y%m%dT%H%M%SZ").to_string();
    let sha_short: String = head_sha
        .trim()
        .chars()
        .filter(|c| c.is_ascii_hexdigit())
        .take(12)
        .collect();
    let sha_part = if sha_short.len() >= 7 {
        sha_short
    } else {
        "head".to_string()
    };
    let rand = short_rand_hex();

    if let Some(sarif) = sarif_json.filter(|s| !s.trim().is_empty()) {
        let path = format!("reviews/{scope_clean}/runs/{ts}-{sha_part}-{rand}.sarif");
        files.insert(path, sarif.as_bytes().to_vec());
    }
    if let Some(fb) = feedback_jsonl.filter(|s| !s.trim().is_empty()) {
        let author_slug = sanitize_scope_segment(author);
        let path = format!("reviews/{scope_clean}/feedback/{ts}-{author_slug}-{rand}.jsonl");
        files.insert(path, fb.as_bytes().to_vec());
    }
    files
}

fn list_open_prs_github(root: &Path) -> Result<Vec<HomeBasePrItem>> {
    let stdout = match observe_open_github_prs_json(root, FORGE_LIST_TIMEOUT) {
        Observed::Known(text) => text,
        Observed::Pending(why) | Observed::Transient(why) => {
            bail!("gh pr list unavailable: {why}");
        }
    };

    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct GhRow {
        number: u64,
        url: String,
        title: String,
        head_ref_name: String,
        base_ref_name: String,
        #[serde(default)]
        head_ref_oid: String,
        #[serde(default)]
        author: Option<serde_json::Value>,
        #[serde(default)]
        updated_at: String,
        #[serde(default)]
        is_draft: bool,
        #[serde(default)]
        status_check_rollup: Option<Vec<serde_json::Value>>,
    }

    let rows: Vec<GhRow> = serde_json::from_str(&stdout).context("parse gh pr list JSON")?;
    Ok(rows
        .into_iter()
        .map(|r| {
            let author = r
                .author
                .as_ref()
                .and_then(|a| a.get("login"))
                .and_then(|v| v.as_str())
                .unwrap_or("unknown")
                .to_string();
            let ci_status = summarize_gh_ci(r.status_check_rollup.as_deref());
            HomeBasePrItem {
                scope: format!("pr-{}", r.number),
                number: r.number,
                kind: "PR".to_string(),
                title: r.title,
                author,
                url: r.url,
                head_branch: r.head_ref_name,
                base_branch: r.base_ref_name,
                head_sha: r.head_ref_oid,
                is_draft: r.is_draft,
                ci_status,
                updated_at: r.updated_at,
                review_status: "unreviewed".to_string(),
                reviewed_sha: None,
                confirmed_count: 0,
                high_count: 0,
                approvals: 0,
                thumbs_up: 0,
                thumbs_down: 0,
                comments: 0,
            }
        })
        .collect())
}

fn summarize_gh_ci(rollup: Option<&[serde_json::Value]>) -> String {
    let Some(items) = rollup else {
        return "None".to_string();
    };
    if items.is_empty() {
        return "None".to_string();
    }
    let mut any_pending = false;
    for item in items {
        let conc = item
            .get("conclusion")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_ascii_uppercase();
        let state = item
            .get("state")
            .or_else(|| item.get("status"))
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_ascii_uppercase();
        if matches!(
            conc.as_str(),
            "FAILURE" | "TIMED_OUT" | "CANCELLED" | "ACTION_REQUIRED"
        ) || matches!(state.as_str(), "FAILURE" | "ERROR")
        {
            return "Failing".to_string();
        }
        if matches!(state.as_str(), "PENDING" | "IN_PROGRESS" | "QUEUED")
            || (conc.is_empty() && state != "SUCCESS")
        {
            any_pending = true;
        }
    }
    if any_pending {
        "Pending".to_string()
    } else {
        "Passing".to_string()
    }
}

fn list_open_mrs_gitlab(root: &Path) -> Result<Vec<HomeBasePrItem>> {
    let glab = resolve_glab_binary().context("`glab` CLI not found on PATH")?;
    let mut cmd = Command::new(glab);
    cmd.current_dir(root).args([
        "api",
        "-X",
        "GET",
        "projects/:id/merge_requests?state=opened&per_page=50",
    ]);
    let out = with_forge_lookup_timeout(FORGE_LIST_TIMEOUT, || forge_lookup_output(cmd))?
        .context("glab api timed out")?;
    anyhow::ensure!(
        out.status.success(),
        "glab api failed: {}",
        String::from_utf8_lossy(&out.stderr).trim()
    );

    #[derive(Deserialize)]
    struct GlRow {
        iid: u64,
        web_url: String,
        title: String,
        source_branch: String,
        target_branch: String,
        #[serde(default)]
        sha: Option<String>,
        #[serde(default)]
        author: Option<serde_json::Value>,
        #[serde(default)]
        updated_at: String,
        #[serde(default)]
        draft: bool,
        #[serde(default)]
        head_pipeline: Option<serde_json::Value>,
    }

    let rows: Vec<GlRow> = serde_json::from_slice(&out.stdout).context("parse glab MR JSON")?;
    Ok(rows
        .into_iter()
        .map(|r| {
            let author = r
                .author
                .as_ref()
                .and_then(|a| a.get("username").or_else(|| a.get("name")))
                .and_then(|v| v.as_str())
                .unwrap_or("unknown")
                .to_string();
            let ci_status = match r
                .head_pipeline
                .as_ref()
                .and_then(|p| p.get("status"))
                .and_then(|s| s.as_str())
            {
                Some("success") => "Passing",
                Some("failed") => "Failing",
                Some("running" | "pending" | "created") => "Pending",
                _ => "None",
            }
            .to_string();
            HomeBasePrItem {
                scope: format!("mr-{}", r.iid),
                number: r.iid,
                kind: "MR".to_string(),
                title: r.title,
                author,
                url: r.web_url,
                head_branch: r.source_branch,
                base_branch: r.target_branch,
                head_sha: r.sha.unwrap_or_default(),
                is_draft: r.draft,
                ci_status,
                updated_at: r.updated_at,
                review_status: "unreviewed".to_string(),
                reviewed_sha: None,
                confirmed_count: 0,
                high_count: 0,
                approvals: 0,
                thumbs_up: 0,
                thumbs_down: 0,
                comments: 0,
            }
        })
        .collect())
}

fn detect_local_base_branch(root: &Path, remote: &str) -> Option<String> {
    for candidate in ["main", "master"] {
        if git_resolve_ref_oid(root, &format!("refs/heads/{candidate}")).is_some()
            || git_resolve_ref_oid(root, &format!("refs/remotes/{remote}/{candidate}")).is_some()
        {
            return Some(candidate.to_string());
        }
    }
    None
}

fn count_dirty_tracked_files(root: &Path) -> usize {
    let Ok(raw) = git_run(
        root,
        &[
            OsStr::new("diff"),
            OsStr::new("--name-only"),
            OsStr::new("HEAD"),
        ],
    ) else {
        return 0;
    };
    String::from_utf8_lossy(&raw)
        .lines()
        .filter(|l| !l.trim().is_empty())
        .count()
}

fn list_local_branches(
    root: &Path,
    remote: &str,
    current_branch: &str,
    scope_map: &BTreeMap<&str, &SyncedScopeSummary>,
) -> Vec<HomeBaseBranchItem> {
    let Some(base_branch) = detect_local_base_branch(root, remote) else {
        return Vec::new();
    };
    let Ok(raw) = git_run(
        root,
        &[
            OsStr::new("for-each-ref"),
            OsStr::new("--sort=-committerdate"),
            OsStr::new("--format=%(refname:short)\t%(objectname)"),
            OsStr::new("refs/heads/"),
        ],
    ) else {
        return Vec::new();
    };
    let dirty_current = count_dirty_tracked_files(root);
    let mut items = Vec::new();
    for line in String::from_utf8_lossy(&raw).lines() {
        let Some((branch, sha)) = line.split_once('\t') else {
            continue;
        };
        let branch = branch.trim();
        let sha = sha.trim();
        if branch.is_empty()
            || branch == base_branch
            || branch == "aida-store"
            || branch == "aida/reviews"
        {
            continue;
        }
        let range = format!("{base_branch}..{branch}");
        let commits_ahead = git_run(
            root,
            &[
                OsStr::new("rev-list"),
                OsStr::new("--count"),
                OsStr::new(&range),
            ],
        )
        .ok()
        .and_then(|b| String::from_utf8_lossy(&b).trim().parse::<usize>().ok())
        .unwrap_or(0);
        let is_current = branch == current_branch;
        if commits_ahead == 0 && !is_current {
            continue;
        }
        let scope = format!("branch-{}", sanitize_scope_segment(branch));
        let mut review_status = "unreviewed".to_string();
        let mut confirmed_count = 0usize;
        let mut high_count = 0usize;
        let mut approvals = 0usize;
        let mut thumbs_up = 0usize;
        let mut thumbs_down = 0usize;
        let mut comments = 0usize;

        if let Some(synced) = scope_map.get(scope.as_str()) {
            approvals = synced.approvals;
            thumbs_up = synced.thumbs_up;
            thumbs_down = synced.thumbs_down;
            comments = synced.comments;
            if let Some(ref run) = synced.latest_run {
                confirmed_count = run.confirmed_count;
                high_count = run.high_count;
                let cur_short: String = sha.chars().take(12).collect();
                let rev_short: String = run.head_sha.chars().take(12).collect();
                if !cur_short.is_empty()
                    && !rev_short.is_empty()
                    && (sha.starts_with(&rev_short) || run.head_sha.starts_with(&cur_short))
                {
                    review_status = "current".to_string();
                } else {
                    review_status = "stale".to_string();
                }
            }
        }

        items.push(HomeBaseBranchItem {
            scope,
            branch: branch.to_string(),
            base_branch: base_branch.clone(),
            head_sha: sha.to_string(),
            commits_ahead,
            is_current,
            dirty_tracked_files: if is_current { dirty_current } else { 0 },
            review_status,
            confirmed_count,
            high_count,
            approvals,
            thumbs_up,
            thumbs_down,
            comments,
        });
    }
    items.sort_by_key(|b| !b.is_current);
    items
}

fn list_repo_worktrees(root: &Path) -> Vec<HomeBaseWorktreeItem> {
    let Ok(raw) = git_run(
        root,
        &[
            OsStr::new("worktree"),
            OsStr::new("list"),
            OsStr::new("--porcelain"),
        ],
    ) else {
        return Vec::new();
    };
    let current_canon = std::fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf());
    let mut items = Vec::new();
    let text = String::from_utf8_lossy(&raw);
    for block in text.split("\n\n") {
        let mut wt_path: Option<String> = None;
        let mut head_sha = String::new();
        let mut branch = String::new();
        let mut is_bare = false;
        for line in block.lines() {
            if let Some(p) = line.strip_prefix("worktree ") {
                wt_path = Some(p.trim().to_string());
            } else if let Some(h) = line.strip_prefix("HEAD ") {
                head_sha = h.trim().to_string();
            } else if let Some(b) = line.strip_prefix("branch ") {
                let raw_b = b.trim();
                branch = raw_b
                    .strip_prefix("refs/heads/")
                    .unwrap_or(raw_b)
                    .to_string();
            } else if line.trim() == "bare" {
                is_bare = true;
            }
        }
        if is_bare {
            continue;
        }
        let Some(p) = wt_path else {
            continue;
        };
        if branch == "aida-store"
            || branch == "aida/reviews"
            || p.contains("aida-review-worktrees")
            || p.ends_with("/.aida-store")
        {
            continue;
        }
        let pb = PathBuf::from(&p);
        let canon = std::fs::canonicalize(&pb).unwrap_or_else(|_| pb.clone());
        let is_current = canon == current_canon;
        let dirty_tracked_files = if pb.is_dir() {
            count_dirty_tracked_files(&pb)
        } else {
            0
        };
        items.push(HomeBaseWorktreeItem {
            path: p,
            branch: if branch.is_empty() {
                "(detached)".to_string()
            } else {
                branch
            },
            head_sha,
            is_current,
            dirty_tracked_files,
        });
    }
    items.sort_by_key(|w| !w.is_current);
    items
}

/// Build the full Review Home Base snapshot (open PRs/MRs + local branches + synced scopes).
// trace:STORY-b6b1278890774ef993d2ebc327862470-886 | ai:antigravity
pub(crate) fn build_home_base_snapshot(
    root: &Path,
    remote: &str,
    sync_ref: &str,
) -> Result<HomeBaseSnapshot> {
    let norm_ref = normalize_sync_ref(sync_ref)?;
    let forge_kind = resolve_forge_kind(root);
    let forge_label = match forge_kind {
        ForgeKind::GitHub => "github",
        ForgeKind::GitLab => "gitlab",
        ForgeKind::None => "git",
    }
    .to_string();

    let (mut prs, forge_note) = match forge_kind {
        ForgeKind::GitHub => match list_open_prs_github(root) {
            Ok(list) => (list, None),
            Err(e) => (
                Vec::new(),
                Some(format!("GitHub PR list unavailable: {e:#}")),
            ),
        },
        ForgeKind::GitLab => match list_open_mrs_gitlab(root) {
            Ok(list) => (list, None),
            Err(e) => (
                Vec::new(),
                Some(format!("GitLab MR list unavailable: {e:#}")),
            ),
        },
        ForgeKind::None => (
            Vec::new(),
            Some(
                "No GitHub/GitLab remote detected — showing synced team scopes and local runs."
                    .to_string(),
            ),
        ),
    };

    let synced_scopes = load_synced_scopes(root, &norm_ref)?;
    let scope_map: BTreeMap<&str, &SyncedScopeSummary> = synced_scopes
        .iter()
        .map(|s| (s.scope.as_str(), s))
        .collect();

    for pr in &mut prs {
        if let Some(synced) = scope_map.get(pr.scope.as_str()) {
            pr.approvals = synced.approvals;
            pr.thumbs_up = synced.thumbs_up;
            pr.thumbs_down = synced.thumbs_down;
            pr.comments = synced.comments;
            if let Some(ref run) = synced.latest_run {
                pr.confirmed_count = run.confirmed_count;
                pr.high_count = run.high_count;
                pr.reviewed_sha = (!run.head_sha.is_empty()).then(|| run.head_sha.clone());
                let cur_short: String = pr.head_sha.chars().take(12).collect();
                let rev_short: String = run.head_sha.chars().take(12).collect();
                if !cur_short.is_empty()
                    && !rev_short.is_empty()
                    && (pr.head_sha.starts_with(&rev_short) || run.head_sha.starts_with(&cur_short))
                {
                    pr.review_status = "current".to_string();
                } else {
                    pr.review_status = "stale".to_string();
                }
            }
        }
    }

    let current_branch = git_current_branch(root);
    let local_branches = list_local_branches(root, remote, &current_branch, &scope_map);
    let local_worktrees = list_repo_worktrees(root);

    let trusted_base_sha = crate::trusted_config::local_trusted_default_branch_sha(root);
    let rules_cfg = trusted_base_sha
        .as_deref()
        .and_then(|sha| crate::launch::review_tuning::committed_review_rules(root, Some(sha)).ok());
    let wi_cfg = crate::review_work_items::EffectiveWorkItemConfig::load(root, rules_cfg.as_ref());
    let provider_statuses =
        crate::review_work_items::build_provider_statuses(root, &forge_label, &wi_cfg);
    let work_items = crate::review_work_items::build_home_base_work_item_groups(
        root,
        &prs,
        &local_branches,
        &wi_cfg,
    );

    let repo_name = root
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("repository")
        .to_string();

    Ok(HomeBaseSnapshot {
        repo_name,
        forge: forge_label,
        remote: remote.to_string(),
        sync_ref: norm_ref,
        has_remote: git_has_remote(root, remote),
        current_branch,
        prs,
        local_branches,
        local_worktrees,
        forge_note,
        synced_scopes,
        work_items,
        provider_statuses,
    })
}

const EPHEMERAL_REVIEW_WT_ROOT_NAME: &str = "aida-review-worktrees";

#[cfg(unix)]
fn dir_owner_dev_ino(path: &Path) -> Option<(u32, u64, u64)> {
    use std::os::unix::fs::MetadataExt;
    let meta = std::fs::symlink_metadata(path).ok()?;
    if meta.file_type().is_symlink() || !meta.file_type().is_dir() {
        return None;
    }
    Some((meta.uid(), meta.dev(), meta.ino()))
}

fn create_dir_if_missing(dir: &Path, private_0700: bool) -> Result<()> {
    let mut builder = std::fs::DirBuilder::new();
    #[cfg(unix)]
    if private_0700 {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    #[cfg(not(unix))]
    let _ = private_0700;
    match builder.create(dir) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => Ok(()),
        Err(e) => Err(e).with_context(|| format!("create directory `{}`", dir.display())),
    }
}

#[cfg(unix)]
fn validate_dir_and_ancestors(dir: &Path) -> Result<()> {
    crate::launch::review_runner::validate_path_ancestors(&dir.join("probe"))?;
    if let Ok(canon) = std::fs::canonicalize(dir) {
        if canon != dir {
            crate::launch::review_runner::validate_path_ancestors(&canon.join("probe"))?;
        }
    }
    Ok(())
}

/// Verify `<home>/.cache/aida/aida-review-worktrees`:
/// - Must exist as a real directory (not a symlink).
/// - On Unix, must be owned by the current user, private (`0700`), and have a
///   trusted ancestor chain (`validate_path_ancestors`) so no other user can
///   replace a directory above it.
/// - Must not resolve inside `<git-common-dir>`.
// trace:BUG-2874 | ai:antigravity
fn verify_ephemeral_worktree_root(
    wt_root: &Path,
    common_dir_canon: &Path,
) -> Result<(PathBuf, Option<(u32, u64, u64)>)> {
    let meta = std::fs::symlink_metadata(wt_root).with_context(|| {
        format!(
            "Home Base review worktree root `{}` is unavailable",
            wt_root.display()
        )
    })?;
    anyhow::ensure!(
        !meta.file_type().is_symlink() && meta.file_type().is_dir(),
        "refusing Home Base review worktree root `{}`: must be a real directory, not a symbolic link",
        wt_root.display()
    );
    #[cfg(unix)]
    let root_id = {
        use std::os::unix::fs::MetadataExt;
        // SAFETY: geteuid(2) has no preconditions and cannot fail.
        let me = unsafe { libc::geteuid() };
        anyhow::ensure!(
            meta.uid() == me,
            "refusing Home Base review worktree root `{}`: not owned by current user",
            wt_root.display()
        );
        anyhow::ensure!(
            meta.mode() & 0o077 == 0,
            "refusing Home Base review worktree root `{}`: permissions {:o} must be private (0700)",
            wt_root.display(),
            meta.mode() & 0o777
        );
        crate::launch::review_runner::validate_path_ancestors(wt_root).with_context(|| {
            format!(
                "refusing Home Base review worktree root `{}`: untrusted ancestor directory",
                wt_root.display()
            )
        })?;
        Some((meta.uid(), meta.dev(), meta.ino()))
    };
    #[cfg(not(unix))]
    let root_id: Option<(u32, u64, u64)> = None;

    let wt_root_canon = std::fs::canonicalize(wt_root).with_context(|| {
        format!(
            "canonicalize Home Base review worktree root `{}`",
            wt_root.display()
        )
    })?;
    #[cfg(unix)]
    if wt_root_canon != wt_root {
        crate::launch::review_runner::validate_path_ancestors(&wt_root_canon).with_context(
            || {
                format!(
                    "refusing Home Base review worktree root `{}`: resolved path `{}` has untrusted ancestor directory",
                    wt_root.display(),
                    wt_root_canon.display()
                )
            },
        )?;
    }
    anyhow::ensure!(
        !wt_root_canon.starts_with(common_dir_canon),
        "refusing Home Base review worktree root `{}`: resolves inside Git directory `{}`",
        wt_root_canon.display(),
        common_dir_canon.display()
    );
    Ok((wt_root_canon, root_id))
}

/// Prepare and validate `<home>/.cache/aida/aida-review-worktrees` with mode `0700`.
/// Never uses `TMPDIR`, `/tmp`, or `XDG_CACHE_HOME`; refuses without fallback if any check fails.
// trace:BUG-2874 | ai:antigravity
fn prepare_ephemeral_worktree_root(
    home: &Path,
    common_dir_canon: &Path,
) -> Result<(PathBuf, PathBuf, Option<(u32, u64, u64)>)> {
    anyhow::ensure!(
        home.is_absolute(),
        "refusing Home Base review worktrees: home directory `{}` is not absolute",
        home.display()
    );
    #[cfg(unix)]
    validate_dir_and_ancestors(home).with_context(|| {
        format!(
            "refusing Home Base review worktrees: home directory `{}` failed ancestor trust check",
            home.display()
        )
    })?;

    let cache_dir = home.join(".cache");
    create_dir_if_missing(&cache_dir, false)?;
    #[cfg(unix)]
    validate_dir_and_ancestors(&cache_dir).with_context(|| {
        format!(
            "refusing Home Base review worktrees: cache directory `{}` failed ancestor trust check",
            cache_dir.display()
        )
    })?;

    let aida_dir = cache_dir.join("aida");
    create_dir_if_missing(&aida_dir, false)?;
    #[cfg(unix)]
    validate_dir_and_ancestors(&aida_dir).with_context(|| {
        format!(
            "refusing Home Base review worktrees: directory `{}` failed ancestor trust check",
            aida_dir.display()
        )
    })?;

    let wt_root = aida_dir.join(EPHEMERAL_REVIEW_WT_ROOT_NAME);
    create_dir_if_missing(&wt_root, true)?;
    let (wt_root_canon, root_id) = verify_ephemeral_worktree_root(&wt_root, common_dir_canon)?;
    Ok((wt_root, wt_root_canon, root_id))
}

/// Owned isolated detached review worktree created under
/// `<home>/.cache/aida/aida-review-worktrees/<random name>/`, strictly outside `<git-common-dir>`.
///
/// Cleanup re-validates the private root, its ancestors, and the random folder's `(dev, ino)`
/// identity right before running `git worktree remove --force`. If any check fails, nothing is
/// deleted and the path is reported.
// trace:BUG-2874 | ai:antigravity
struct IsolatedReviewWorktree {
    root: PathBuf,
    common_dir_canon: PathBuf,
    wt_root: PathBuf,
    wt_root_canon: PathBuf,
    wt_path: PathBuf,
    #[cfg(unix)]
    wt_root_id: (u32, u64, u64),
    #[cfg(unix)]
    wt_dir_id: (u32, u64, u64),
    cleaned: bool,
}

impl IsolatedReviewWorktree {
    fn path(&self) -> &Path {
        &self.wt_path
    }

    fn verify_cleanup_identity(&self) -> Result<()> {
        let (rechecked_canon, rechecked_root_id) =
            verify_ephemeral_worktree_root(&self.wt_root, &self.common_dir_canon).with_context(
                || {
                    format!(
                        "refusing to remove Home Base review worktree `{}`",
                        self.wt_path.display()
                    )
                },
            )?;
        anyhow::ensure!(
            rechecked_canon == self.wt_root_canon,
            "refusing to remove Home Base review worktree `{}`: root `{}` changed target",
            self.wt_path.display(),
            self.wt_root.display()
        );
        #[cfg(unix)]
        {
            // SAFETY: geteuid(2) has no preconditions and cannot fail.
            let me = unsafe { libc::geteuid() };
            if rechecked_root_id != Some(self.wt_root_id) || self.wt_root_id.0 != me {
                bail!(
                    "refusing to remove Home Base review worktree `{}`: root `{}` ownership or identity changed",
                    self.wt_path.display(),
                    self.wt_root.display()
                );
            }
            let Some(cur_wt) = dir_owner_dev_ino(&self.wt_path) else {
                bail!(
                    "refusing to remove Home Base review worktree `{}`: missing or not a real directory",
                    self.wt_path.display()
                );
            };
            if cur_wt != self.wt_dir_id || cur_wt.0 != me {
                bail!(
                    "refusing to remove Home Base review worktree `{}`: folder ownership or identity changed",
                    self.wt_path.display()
                );
            }
        }
        Ok(())
    }

    fn cleanup(&mut self) -> Result<()> {
        if self.cleaned {
            return Ok(());
        }
        self.cleaned = true;
        self.verify_cleanup_identity()?;
        let output = build_host_git_cmd(
            &self.root,
            &[
                OsStr::new("worktree"),
                OsStr::new("remove"),
                OsStr::new("--force"),
                self.wt_path.as_os_str(),
            ],
        )
        .output();
        match output {
            Ok(out) if out.status.success() => Ok(()),
            Ok(out) => {
                // If `git worktree add` failed before Git created `.git` inside the newly
                // created empty directory, remove only that empty directory (non-recursive).
                if !self.wt_path.join(".git").exists()
                    && self.verify_cleanup_identity().is_ok()
                    && std::fs::remove_dir(&self.wt_path).is_ok()
                {
                    return Ok(());
                }
                let stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();
                bail!(
                    "failed to remove isolated review worktree `{}` (preserved on disk): {}",
                    self.wt_path.display(),
                    if stderr.is_empty() {
                        format!("git exited with {}", out.status)
                    } else {
                        stderr
                    }
                )
            }
            Err(err) => {
                bail!(
                    "failed to invoke git worktree remove for `{}` (preserved on disk): {err}",
                    self.wt_path.display()
                )
            }
        }
    }
}

impl Drop for IsolatedReviewWorktree {
    fn drop(&mut self) {
        if !self.cleaned {
            if let Err(err) = self.cleanup() {
                eprintln!("warning: {err:#}");
            }
        }
    }
}

/// Create an isolated detached review worktree under
/// `<home>/.cache/aida/aida-review-worktrees/<random name>/` strictly outside
/// `<git-common-dir>`, so repo-confined `write_output` calls
/// (e.g. `.aida/reviews/<scope>-<sha>.sarif`) never trip `--write refuses Git metadata`.
// trace:BUG-2874 | ai:antigravity
fn create_isolated_review_worktree(
    root: &Path,
    scope_clean: &str,
    token: &str,
    head_oid: &str,
) -> Result<IsolatedReviewWorktree> {
    let home = aida_core::home::home_dir()
        .context("cannot determine home directory for Home Base review worktrees")?;
    create_isolated_review_worktree_for_home(root, &home, scope_clean, token, head_oid)
}

fn create_isolated_review_worktree_for_home(
    root: &Path,
    home: &Path,
    scope_clean: &str,
    token: &str,
    head_oid: &str,
) -> Result<IsolatedReviewWorktree> {
    let common_dir = git_common_dir(root)?;
    let common_dir_canon = std::fs::canonicalize(&common_dir).unwrap_or(common_dir);
    let (wt_root, wt_root_canon, root_id) =
        prepare_ephemeral_worktree_root(home, &common_dir_canon)?;
    #[cfg(unix)]
    let wt_root_id = root_id.context("stat Home Base review worktree root")?;
    #[cfg(not(unix))]
    let _ = root_id;

    let leaf_name = format!(
        "wt-{scope_clean}-{token}-{}{}",
        short_rand_hex(),
        short_rand_hex()
    );
    let wt_dir = wt_root_canon.join(&leaf_name);
    {
        let mut builder = std::fs::DirBuilder::new();
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt;
            builder.mode(0o700);
        }
        builder.create(&wt_dir).with_context(|| {
            format!(
                "create isolated review worktree folder `{}`",
                wt_dir.display()
            )
        })?;
    }
    #[cfg(unix)]
    let wt_dir_id = dir_owner_dev_ino(&wt_dir).with_context(|| {
        format!(
            "stat isolated review worktree folder `{}`",
            wt_dir.display()
        )
    })?;

    let mut owned = IsolatedReviewWorktree {
        root: root.to_path_buf(),
        common_dir_canon,
        wt_root,
        wt_root_canon,
        wt_path: wt_dir.clone(),
        #[cfg(unix)]
        wt_root_id,
        #[cfg(unix)]
        wt_dir_id,
        cleaned: false,
    };
    if let Err(add_err) = git_run(
        root,
        &[
            OsStr::new("worktree"),
            OsStr::new("add"),
            OsStr::new("--detach"),
            OsStr::new("--force"),
            wt_dir.as_os_str(),
            OsStr::new(head_oid),
        ],
    )
    .with_context(|| format!("create isolated review worktree for `{scope_clean}`"))
    {
        if let Err(clean_err) = owned.cleanup() {
            return Err(add_err.context(format!(
                "isolated review worktree cleanup failed (preserved at `{}`): {clean_err:#}",
                wt_dir.display()
            )));
        }
        return Err(add_err);
    }
    Ok(owned)
}

/// Run an AI code review (`prepare --run-review --propose-fixes`) for a PR/MR inside
/// an isolated detached worktree outside `<git-common-dir>`, then
/// commit the SARIF result directly into `sync_ref` (and optionally push).
///
/// Never disturbs the developer's active working tree or creates any throwaway branch.
// trace:STORY-b6b1278890774ef993d2ebc327862470-886 BUG-2874 | ai:antigravity
#[allow(clippy::too_many_arguments)]
pub(crate) fn run_pr_review_in_worktree(
    root: &Path,
    remote: &str,
    sync_ref: &str,
    scope: &str,
    pr_number: Option<u64>,
    base_branch: &str,
    head_branch: &str,
    head_sha: Option<&str>,
    agent: Option<String>,
    effort: Option<String>,
    model: Option<String>,
    propose_fixes: bool,
    adversarial: bool,
    push_after: bool,
) -> Result<(String, String)> {
    let scope_clean = sanitize_scope_segment(scope);
    let norm_ref = normalize_sync_ref(sync_ref)?;
    let token = format!("{}-{}", std::process::id(), short_rand_hex());
    let priv_head_ref = format!("refs/aida/tmp/wt-head-{token}");
    let priv_base_ref = format!("refs/aida/tmp/wt-base-{token}");

    struct RefCleanup {
        root: PathBuf,
        refs: Vec<String>,
        isolated_wt: Option<IsolatedReviewWorktree>,
    }
    impl Drop for RefCleanup {
        fn drop(&mut self) {
            if let Some(mut wt) = self.isolated_wt.take() {
                let _ = wt.cleanup();
            }
            for r in &self.refs {
                let _ = build_host_git_cmd(
                    &self.root,
                    &[OsStr::new("update-ref"), OsStr::new("-d"), OsStr::new(r)],
                )
                .output();
            }
        }
    }

    let mut cleanup = RefCleanup {
        root: root.to_path_buf(),
        refs: vec![priv_head_ref.clone(), priv_base_ref.clone()],
        isolated_wt: None,
    };

    // 1. Resolve or fetch the target head commit without touching FETCH_HEAD.
    let head_oid = if let Some(sha) = head_sha.filter(|s| !s.trim().is_empty()) {
        if let Some(local_oid) = git_resolve_ref_oid(root, sha) {
            local_oid
        } else {
            fetch_pr_or_branch_head(root, remote, pr_number, head_branch, &priv_head_ref)?
        }
    } else if let Some(local_oid) = git_resolve_ref_oid(root, head_branch) {
        local_oid
    } else {
        fetch_pr_or_branch_head(root, remote, pr_number, head_branch, &priv_head_ref)?
    };

    // 2. Resolve or fetch the base commit without touching FETCH_HEAD.
    let base_oid = if let Some(local_base) =
        git_resolve_ref_oid(root, &format!("{remote}/{base_branch}"))
            .or_else(|| git_resolve_ref_oid(root, base_branch))
    {
        if git_has_remote(root, remote) {
            let spec = format!("+refs/heads/{base_branch}:{priv_base_ref}");
            if build_host_git_cmd(
                root,
                &[
                    OsStr::new("fetch"),
                    OsStr::new("--no-tags"),
                    OsStr::new("--quiet"),
                    OsStr::new(remote),
                    OsStr::new(&spec),
                ],
            )
            .output()
            .is_ok_and(|o| o.status.success())
            {
                git_resolve_ref_oid(root, &priv_base_ref).unwrap_or(local_base)
            } else {
                local_base
            }
        } else {
            local_base
        }
    } else {
        let spec = format!("+refs/heads/{base_branch}:{priv_base_ref}");
        git_run(
            root,
            &[
                OsStr::new("fetch"),
                OsStr::new("--no-tags"),
                OsStr::new("--quiet"),
                OsStr::new(remote),
                OsStr::new(&spec),
            ],
        )
        .with_context(|| format!("fetch base branch `{base_branch}` from `{remote}`"))?;
        git_resolve_ref_oid(root, &priv_base_ref)
            .with_context(|| format!("could not resolve fetched base `{base_branch}`"))?
    };

    // 3. Create an isolated detached worktree in a private temp dir outside `<git-common-dir>`.
    let isolated_wt = create_isolated_review_worktree(root, &scope_clean, &token, &head_oid)?;
    let wt_dir = isolated_wt.path().to_path_buf();
    cleanup.isolated_wt = Some(isolated_wt);

    // 4. Run `aida review prepare --from <base_oid> --to <head_oid> --run-review --propose-fixes`.
    let sarif_rel = PathBuf::from(".aida").join("reviews").join(format!(
        "{scope_clean}-{}.sarif",
        &head_oid[..head_oid.len().min(12)]
    ));
    let prep_args = ReviewPrepareArgs {
        from: Some(base_oid),
        to: Some(head_oid.clone()),
        run_review: true,
        propose_fixes,
        adversarial,
        sarif: Some(sarif_rel.clone()),
        no_save_sarif: true,
        agent,
        effort,
        model,
        ..Default::default()
    };
    let storage = aida_core::Storage::new(root.join(".aida-store"));
    handle_review_prepare_in_root(&wt_dir, &prep_args, &storage)?;

    let sarif_abs = wt_dir.join(&sarif_rel);
    let sarif_meta = std::fs::symlink_metadata(&sarif_abs)
        .with_context(|| format!("missing generated SARIF at {}", sarif_abs.display()))?;
    anyhow::ensure!(
        sarif_meta.file_type().is_file() && sarif_meta.len() <= MAX_SARIF_INPUT_BYTES,
        "generated SARIF is invalid or exceeds size limit"
    );
    let sarif_text = std::fs::read_to_string(&sarif_abs)?;

    // 5. Commit SARIF directly into `refs/aida/reviews` (and push if requested).
    let payload = build_publish_payload(&scope_clean, &head_oid, Some(&sarif_text), None, "aida");
    let run_path = payload
        .keys()
        .next()
        .cloned()
        .unwrap_or_else(|| format!("reviews/{scope_clean}/runs/latest.sarif"));
    let msg = format!(
        "aida review: add review run for {scope_clean} ({})",
        &head_oid[..head_oid.len().min(12)]
    );
    if push_after && git_has_remote(root, remote) {
        sync_review_ref(root, remote, &norm_ref, false, true, &payload, &msg)?;
    } else {
        commit_files_to_local_ref(root, &norm_ref, &payload, &msg)?;
    }

    if let Some(mut wt) = cleanup.isolated_wt.take() {
        wt.cleanup()?;
    }

    Ok((run_path, sarif_text))
}

fn fetch_pr_or_branch_head(
    root: &Path,
    remote: &str,
    pr_number: Option<u64>,
    head_branch: &str,
    priv_head_ref: &str,
) -> Result<String> {
    let forge = resolve_forge_kind(root);
    let mut candidates: Vec<String> = Vec::new();
    if let Some(n) = pr_number {
        match forge {
            ForgeKind::GitLab => {
                candidates.push(format!("+refs/merge-requests/{n}/head:{priv_head_ref}"))
            }
            _ => candidates.push(format!("+refs/pull/{n}/head:{priv_head_ref}")),
        }
    }
    if !head_branch.trim().is_empty() {
        candidates.push(format!("+refs/heads/{head_branch}:{priv_head_ref}"));
    }
    for spec in &candidates {
        let out = build_host_git_cmd(
            root,
            &[
                OsStr::new("fetch"),
                OsStr::new("--no-tags"),
                OsStr::new("--quiet"),
                OsStr::new(remote),
                OsStr::new(spec),
            ],
        )
        .output();
        if let Ok(o) = out {
            if o.status.success() {
                if let Some(oid) = git_resolve_ref_oid(root, priv_head_ref) {
                    return Ok(oid);
                }
            }
        }
    }
    bail!("could not fetch head commit for branch `{head_branch}` from `{remote}`")
}

/// Collect local `.aida/reviews/*.sarif` and `*.feedback.jsonl` into an immutable publish payload
/// for `aida review sync --push`.
// trace:STORY-b6b1278890774ef993d2ebc327862470-886 | ai:antigravity
fn collect_local_review_files_for_publish(
    root: &Path,
    scope: &str,
    author: &str,
) -> BTreeMap<String, Vec<u8>> {
    let mut files = BTreeMap::new();
    let dir = root.join(".aida").join("reviews");
    let Ok(rd) = std::fs::read_dir(&dir) else {
        return files;
    };
    let scope_clean = sanitize_scope_segment(scope);
    let author_slug = sanitize_scope_segment(author);
    for entry in rd.flatten() {
        let path = entry.path();
        let Ok(meta) = std::fs::symlink_metadata(&path) else {
            continue;
        };
        if !meta.file_type().is_file() || meta.len() > MAX_SARIF_INPUT_BYTES {
            continue;
        }
        let Some(name) = path.file_name().and_then(|s| s.to_str()) else {
            continue;
        };
        let Ok(bytes) = std::fs::read(&path) else {
            continue;
        };
        if name.ends_with(".sarif") {
            let safe_name = sanitize_scope_segment(name.trim_end_matches(".sarif"));
            files.insert(
                format!("reviews/{scope_clean}/runs/{safe_name}.sarif"),
                bytes,
            );
        } else if name.ends_with(".feedback.jsonl") && !bytes.is_empty() {
            let safe_name = sanitize_scope_segment(name.trim_end_matches(".feedback.jsonl"));
            files.insert(
                format!("reviews/{scope_clean}/feedback/{safe_name}-{author_slug}.jsonl"),
                bytes,
            );
        }
    }
    files
}

/// CLI entry point for `aida review sync`.
// trace:STORY-b6b1278890774ef993d2ebc327862470-886 | ai:antigravity
pub(crate) fn handle_review_sync(args: &ReviewSyncArgs) -> Result<()> {
    let root = find_project_root()?;
    let norm_ref = normalize_sync_ref(&args.sync_ref)?;
    let _env = Environment::capture();

    if args.status {
        let local_commit = git_resolve_ref_oid(&root, &norm_ref);
        let total_files = match local_commit.as_deref() {
            Some(oid) => list_ref_blobs(&root, oid)?.len(),
            None => 0,
        };
        let scopes = load_synced_scopes(&root, &norm_ref)?;
        let report = SyncReport {
            remote: args.remote.clone(),
            sync_ref: norm_ref,
            pulled: false,
            pushed: false,
            local_commit,
            published_files: 0,
            total_files,
            scopes,
            line_comments_warning: None,
        };
        return print_sync_report(&report, args.json);
    }

    let do_pull = args.pull || (!args.pull && !args.push);
    let do_push = args.push || (!args.pull && !args.push);
    let scope = args
        .scope
        .clone()
        .unwrap_or_else(|| git_current_branch(&root));
    let author = crate::review_prepare::git_user_identity(&root);
    let extra = if do_push {
        collect_local_review_files_for_publish(&root, &scope, &author)
    } else {
        BTreeMap::new()
    };
    let report = sync_review_ref(
        &root,
        &args.remote,
        &norm_ref,
        do_pull,
        do_push,
        &extra,
        &format!("aida review sync: publish review metadata for {scope}"),
    )?;
    print_sync_report(&report, args.json)
}

fn print_sync_report(report: &SyncReport, json: bool) -> Result<()> {
    if json {
        println!("{}", serde_json::to_string_pretty(report)?);
        return Ok(());
    }
    println!(
        "{} {} ({})",
        "REVIEW SYNC:".green().bold(),
        report.sync_ref.cyan(),
        report.remote
    );
    if let Some(ref c) = report.local_commit {
        println!(
            "  Tip: {} · {} artifact(s) across {} scope(s)",
            &c[..c.len().min(12)],
            report.total_files,
            report.scopes.len()
        );
    } else {
        println!("  No synced review metadata yet.");
    }
    if report.pulled {
        println!("  ✓ Pulled & union-merged remote team reviews");
    }
    if report.pushed {
        println!(
            "  ✓ Pushed to {} ({} local file(s) staged)",
            report.remote, report.published_files
        );
    }
    for s in &report.scopes {
        let run_info = s
            .latest_run
            .as_ref()
            .map(|r| {
                format!(
                    "{} findings ({} high/crit)",
                    r.confirmed_count, r.high_count
                )
            })
            .unwrap_or_else(|| "no runs".to_string());
        println!(
            "  - {:<20} {} · {} run(s) · ✓ {} 👍  {} 👎  {} 💬  {}",
            s.scope, run_info, s.run_count, s.approvals, s.thumbs_up, s.thumbs_down, s.comments
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use aida_core::review_engine::{
        findings_to_sarif_json_with_suppressed, AnchoredSpan, RawReviewFinding,
    };

    fn run_git_test(dir: &Path, args: &[&str]) {
        let st = Command::new("git")
            .args(["-c", "maintenance.auto=false", "-c", "gc.auto=0"])
            .args(args)
            .current_dir(dir)
            .env("GIT_AUTHOR_NAME", "Tester")
            .env("GIT_AUTHOR_EMAIL", "tester@example.com")
            .env("GIT_COMMITTER_NAME", "Tester")
            .env("GIT_COMMITTER_EMAIL", "tester@example.com")
            .status()
            .unwrap();
        assert!(st.success(), "git {args:?} in {} failed", dir.display());
    }

    // trace:STORY-b6b1278890774ef993d2ebc327862470-886 | ai:antigravity
    #[test]
    fn story_home886_concurrent_teammates_sync_zero_conflicts_without_touching_main() {
        let tmp = tempfile::tempdir().unwrap();
        let bare = tmp.path().join("origin.git");
        let alice = tmp.path().join("alice");
        let bob = tmp.path().join("bob");
        std::fs::create_dir_all(&bare).unwrap();
        run_git_test(&bare, &["init", "--bare", "-q"]);

        run_git_test(
            tmp.path(),
            &["clone", "-q", bare.to_str().unwrap(), "alice"],
        );
        run_git_test(&alice, &["config", "user.name", "Alice"]);
        run_git_test(&alice, &["config", "user.email", "alice@example.com"]);
        std::fs::write(alice.join("app.rs"), "fn main() {}\n").unwrap();
        run_git_test(&alice, &["add", "."]);
        run_git_test(&alice, &["commit", "-q", "-m", "initial"]);
        run_git_test(&alice, &["push", "-q", "origin", "HEAD"]);
        let main_before = git_resolve_ref_oid(&alice, "HEAD").unwrap();

        run_git_test(tmp.path(), &["clone", "-q", bare.to_str().unwrap(), "bob"]);
        run_git_test(&bob, &["config", "user.name", "Bob"]);
        run_git_test(&bob, &["config", "user.email", "bob@example.com"]);

        // Alice publishes a SARIF run + her approval for PR #42 on `refs/aida/reviews`.
        let sarif = findings_to_sarif_json_with_suppressed(
            &[RawReviewFinding {
                path: "app.rs".into(),
                severity: "high".into(),
                category: "bug".into(),
                message: "Sample bug".into(),
                existing_code: Some("fn main() {}".into()),
                suggestion_code: Some("fn main() { println!(\"ok\"); }".into()),
                start_line: Some(1),
                end_line: Some(1),
                resolved_span: Some(AnchoredSpan {
                    start_line: 1,
                    end_line: 1,
                    match_kind: "exact".into(),
                }),
                anchor_status: Some("exact".into()),
            }],
            &[],
        );
        let alice_fb = "{\"id\":\"fb-1\",\"fingerprint\":\"abc123\",\"author\":\"Alice\",\"timestamp\":\"2026-12-04T00:00:00Z\",\"kind\":\"approve\"}\n";
        let alice_files = build_publish_payload(
            "pr-42",
            &main_before,
            Some(&serde_json::to_string_pretty(&sarif).unwrap()),
            Some(alice_fb),
            "Alice",
        );
        let rep_a = sync_review_ref(
            &alice,
            "origin",
            DEFAULT_REVIEW_SYNC_REF,
            false,
            true,
            &alice_files,
            "alice review pr-42",
        )
        .unwrap();
        assert!(rep_a.pushed);
        assert_eq!(rep_a.scopes.len(), 1);
        assert_eq!(rep_a.scopes[0].approvals, 1);

        // Concurrently (WITHOUT pulling first!), Bob pushes his own feedback for PR #42.
        // Conflict-free union merge fetches Alice's tip, combines both immutable files, and pushes!
        let bob_fb = "{\"id\":\"fb-2\",\"fingerprint\":\"abc123\",\"author\":\"Bob\",\"timestamp\":\"2026-12-04T00:01:00Z\",\"kind\":\"comment\",\"body\":\"Looks great\"}\n";
        let bob_files = build_publish_payload("pr-42", &main_before, None, Some(bob_fb), "Bob");
        let rep_b = sync_review_ref(
            &bob,
            "origin",
            DEFAULT_REVIEW_SYNC_REF,
            false,
            true,
            &bob_files,
            "bob comment pr-42",
        )
        .unwrap();
        assert!(rep_b.pushed);
        assert_eq!(rep_b.scopes[0].approvals, 1);
        assert_eq!(rep_b.scopes[0].comments, 1);

        // Alice pulls and sees BOTH her approval AND Bob's comment!
        let rep_a2 = sync_review_ref(
            &alice,
            "origin",
            DEFAULT_REVIEW_SYNC_REF,
            true,
            false,
            &BTreeMap::new(),
            "pull",
        )
        .unwrap();
        assert!(rep_a2.pulled);
        assert_eq!(rep_a2.scopes[0].approvals, 1);
        assert_eq!(rep_a2.scopes[0].comments, 1);

        // Neither `main` nor any code branch was touched!
        assert_eq!(git_resolve_ref_oid(&alice, "HEAD").unwrap(), main_before);
        let branches =
            String::from_utf8(git_run(&alice, &[OsStr::new("branch"), OsStr::new("-a")]).unwrap())
                .unwrap();
        assert!(
            !branches.contains("aida/reviews"),
            "refs/aida/reviews must not pollute refs/heads branches: {branches}"
        );

        // Verify load_scope_payload returns both SARIF and merged feedback JSONL.
        let (run_path, sarif_text, fb_text) =
            load_scope_payload(&alice, DEFAULT_REVIEW_SYNC_REF, "pr-42").unwrap();
        assert!(run_path.starts_with("reviews/pr-42/runs/"));
        assert!(sarif_text.contains("Sample bug"));
        assert!(fb_text.contains("Alice") && fb_text.contains("Looks great"));
    }

    // trace:STORY-b6b1278890774ef993d2ebc327862470-886 | ai:antigravity
    #[test]
    fn story_home886_normalize_sync_ref_supports_namespace_and_orphan_branch() {
        assert_eq!(normalize_sync_ref("").unwrap(), "refs/aida/reviews");
        assert_eq!(
            normalize_sync_ref("refs/aida/reviews").unwrap(),
            "refs/aida/reviews"
        );
        assert_eq!(
            normalize_sync_ref("aida/reviews").unwrap(),
            "refs/heads/aida/reviews"
        );
        assert!(normalize_sync_ref("--bad").is_err());
        assert!(normalize_sync_ref("a..b").is_err());
    }

    // trace:STORY-b6b1278890774ef993d2ebc327862470-886 | ai:antigravity
    #[test]
    fn story_home886_home_base_discovers_local_feature_branches_and_dirty_count() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = tmp.path().join("demo");
        std::fs::create_dir_all(&repo).unwrap();
        run_git_test(&repo, &["init", "-b", "main", "-q"]);
        run_git_test(&repo, &["config", "user.name", "Dev"]);
        run_git_test(&repo, &["config", "user.email", "dev@example.com"]);
        std::fs::write(repo.join("lib.rs"), "pub fn base() {}\n").unwrap();
        run_git_test(&repo, &["add", "."]);
        run_git_test(&repo, &["commit", "-q", "-m", "base"]);

        run_git_test(&repo, &["checkout", "-q", "-b", "feat/demo"]);
        std::fs::write(repo.join("lib.rs"), "pub fn base() { let _ = 1; }\n").unwrap();
        run_git_test(&repo, &["add", "."]);
        run_git_test(&repo, &["commit", "-q", "-m", "feat"]);
        // Modify tracked file without committing so dirty count = 1.
        std::fs::write(repo.join("lib.rs"), "pub fn base() { let _ = 2; }\n").unwrap();

        let snap = build_home_base_snapshot(&repo, "origin", DEFAULT_REVIEW_SYNC_REF).unwrap();
        assert_eq!(snap.current_branch, "feat/demo");
        assert_eq!(snap.local_branches.len(), 1);
        let br = &snap.local_branches[0];
        assert_eq!(br.branch, "feat/demo");
        assert_eq!(br.base_branch, "main");
        assert_eq!(br.commits_ahead, 1);
        assert!(br.is_current);
        assert_eq!(br.dirty_tracked_files, 1);
        assert_eq!(br.review_status, "unreviewed");
    }

    // trace:BUG-2874 | ai:antigravity
    #[test]
    fn bug2874_isolated_review_worktree_allows_confined_sarif_write_and_is_hidden_from_listing() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = tmp.path().join("demo");
        let home = tmp.path().join("home");
        std::fs::create_dir_all(&repo).unwrap();
        std::fs::create_dir_all(&home).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&home, std::fs::Permissions::from_mode(0o700)).unwrap();
        }
        run_git_test(&repo, &["init", "-b", "main", "-q"]);
        run_git_test(&repo, &["config", "user.name", "Dev"]);
        run_git_test(&repo, &["config", "user.email", "dev@example.com"]);
        std::fs::write(repo.join("lib.rs"), "pub fn base() {}\n").unwrap();
        run_git_test(&repo, &["add", "."]);
        run_git_test(&repo, &["commit", "-q", "-m", "base"]);

        // Normal user worktree must stay visible in `list_repo_worktrees`.
        let ordinary_wt = tmp.path().join("feat-dashboard-wt");
        run_git_test(
            &repo,
            &[
                "worktree",
                "add",
                "-b",
                "feat/dashboard",
                ordinary_wt.to_str().unwrap(),
            ],
        );

        let head_oid = git_resolve_ref_oid(&repo, "HEAD").unwrap();
        let mut wt =
            create_isolated_review_worktree_for_home(&repo, &home, "mr-1", "testtok", &head_oid)
                .unwrap();
        let wt_dir = wt.path().to_path_buf();
        let wt_root = home.join(".cache/aida/aida-review-worktrees");
        let wt_root_canon = std::fs::canonicalize(&wt_root).unwrap();
        assert!(
            wt_dir.starts_with(&wt_root_canon),
            "checkout must live under <home>/.cache/aida/aida-review-worktrees: {}",
            wt_dir.display()
        );

        // Private 0700 root directory on Unix.
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::symlink_metadata(&wt_root)
                .unwrap()
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(
                mode, 0o700,
                "aida-review-worktrees root must be 0700, got {mode:o}"
            );
        }

        // Must be outside `.git` so `write_output` accepts `.aida/reviews/<file>.sarif`.
        let sarif_rel = PathBuf::from(".aida/reviews/mr-1-abc123.sarif");
        crate::review_prepare::write_output(&wt_dir, &sarif_rel, r#"{"version":"2.1.0"}"#)
            .expect("write_output inside isolated review worktree must not refuse Git metadata");
        assert!(wt_dir.join(&sarif_rel).is_file());

        // Ephemeral review checkout is hidden from `list_repo_worktrees`, while the normal
        // linked worktree stays visible.
        let wts = list_repo_worktrees(&repo);
        assert!(
            wts.iter()
                .any(|w| w.branch == "feat/dashboard" && w.path.ends_with("feat-dashboard-wt")),
            "normal linked worktree must remain listed: {wts:#?}"
        );
        assert!(
            !wts.iter().any(|w| Path::new(&w.path) == wt_dir),
            "ephemeral review worktree must be hidden from listing: {wts:#?}"
        );

        // Cleanup removes the checkout and unregisters it cleanly from Git.
        wt.cleanup().expect("production cleanup succeeds");
        assert!(!wt_dir.exists(), "worktree dir removed");
        let list_out = build_host_git_cmd(&repo, &[OsStr::new("worktree"), OsStr::new("list")])
            .output()
            .unwrap();
        let list_txt = String::from_utf8_lossy(&list_out.stdout);
        assert!(
            !list_txt.contains(&wt_dir.to_string_lossy().to_string()),
            "Git worktree registration must be removed after cleanup:\n{list_txt}"
        );

        // Refusal: a symbolic link in place of `aida-review-worktrees` is refused.
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let sym_home = tmp.path().join("sym-home");
            std::fs::create_dir_all(sym_home.join(".cache/aida")).unwrap();
            std::fs::set_permissions(&sym_home, std::fs::Permissions::from_mode(0o700)).unwrap();
            let target = tmp.path().join("sym-target");
            std::fs::create_dir_all(&target).unwrap();
            std::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o700)).unwrap();
            std::os::unix::fs::symlink(&target, sym_home.join(".cache/aida/aida-review-worktrees"))
                .unwrap();
            let err = create_isolated_review_worktree_for_home(
                &repo, &sym_home, "mr-sym", "symtok", &head_oid,
            )
            .err()
            .expect("symlink in place of aida-review-worktrees must be refused");
            assert!(
                err.to_string().contains("symbolic link"),
                "unexpected symlink refusal: {err:#}"
            );

            // Refusal: world-writable ancestor above `aida-review-worktrees` is refused.
            let ww_home = tmp.path().join("ww-home");
            std::fs::create_dir_all(&ww_home).unwrap();
            std::fs::set_permissions(&ww_home, std::fs::Permissions::from_mode(0o777)).unwrap();
            let ww_err = create_isolated_review_worktree_for_home(
                &repo, &ww_home, "mr-ww", "wwtok", &head_oid,
            )
            .err()
            .expect("world-writable ancestor must be refused");
            assert!(
                format!("{ww_err:#}").contains("world-writable"),
                "unexpected world-writable refusal: {ww_err:#}"
            );

            // Refusal: home inside `.git` is refused.
            let git_home = repo.join(".git/inner-home");
            std::fs::create_dir_all(&git_home).unwrap();
            std::fs::set_permissions(&git_home, std::fs::Permissions::from_mode(0o700)).unwrap();
            let git_err = create_isolated_review_worktree_for_home(
                &repo, &git_home, "mr-git", "gittok", &head_oid,
            )
            .err()
            .expect("worktree root inside Git directory must be refused");
            assert!(
                git_err.to_string().contains("inside Git directory"),
                "unexpected inside-git refusal: {git_err:#}"
            );

            // Refusal on cleanup: if the random folder was replaced before removal, nothing is
            // deleted and the error shows the path.
            let mut replaced_wt =
                create_isolated_review_worktree_for_home(&repo, &home, "mr-id", "idtok", &head_oid)
                    .unwrap();
            let replaced_dir = replaced_wt.path().to_path_buf();
            let moved_aside = tmp.path().join("moved-aside-wt");
            std::fs::rename(&replaced_dir, &moved_aside).unwrap();
            std::fs::create_dir(&replaced_dir).unwrap();
            std::fs::write(replaced_dir.join("precious.txt"), "do not delete\n").unwrap();
            let id_err = replaced_wt
                .cleanup()
                .expect_err("cleanup must refuse forced deletion when folder inode changed");
            let id_msg = format!("{id_err:#}");
            assert!(
                id_msg.contains("identity changed")
                    && id_msg.contains(&replaced_dir.display().to_string()),
                "unexpected identity refusal: {id_msg}"
            );
            assert!(
                replaced_dir.join("precious.txt").is_file(),
                "replaced directory contents must NOT be deleted on identity mismatch"
            );
            // Restore and clean up fixture.
            let _ = std::fs::remove_dir_all(&replaced_dir);
            std::fs::rename(&moved_aside, &replaced_dir).unwrap();
            run_git_test(
                &repo,
                &[
                    "worktree",
                    "remove",
                    "--force",
                    replaced_dir.to_str().unwrap(),
                ],
            );
        }

        // Locked worktree: cleanup surfaces error and preserves directory & Git registration.
        let mut locked_wt =
            create_isolated_review_worktree_for_home(&repo, &home, "mr-2", "lockedtok", &head_oid)
                .unwrap();
        let locked_dir = locked_wt.path().to_path_buf();
        run_git_test(&repo, &["worktree", "lock", locked_dir.to_str().unwrap()]);
        let err = locked_wt
            .cleanup()
            .expect_err("locked worktree removal must return error");
        assert!(
            err.to_string().contains("preserved on disk"),
            "unexpected cleanup error: {err}"
        );
        assert!(
            locked_dir.is_dir(),
            "locked worktree checkout must be preserved on disk"
        );
        run_git_test(&repo, &["worktree", "unlock", locked_dir.to_str().unwrap()]);
        run_git_test(
            &repo,
            &[
                "worktree",
                "remove",
                "--force",
                locked_dir.to_str().unwrap(),
            ],
        );

        // Failing post-checkout hook: creation fails and unregisters the worktree cleanly.
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let hooks_dir = repo.join(".git/hooks");
            std::fs::create_dir_all(&hooks_dir).unwrap();
            let hook = hooks_dir.join("post-checkout");
            std::fs::write(&hook, "#!/bin/sh\nexit 1\n").unwrap();
            std::fs::set_permissions(&hook, std::fs::Permissions::from_mode(0o755)).unwrap();
            let err = create_isolated_review_worktree_for_home(
                &repo, &home, "mr-hook", "hooktok", &head_oid,
            )
            .err()
            .expect("failing post-checkout hook must fail worktree creation");
            assert!(
                err.to_string().contains("create isolated review worktree"),
                "unexpected hook failure error: {err:#}"
            );
            let list_hook =
                build_host_git_cmd(&repo, &[OsStr::new("worktree"), OsStr::new("list")])
                    .output()
                    .unwrap();
            let list_hook_txt = String::from_utf8_lossy(&list_hook.stdout);
            assert!(
                !list_hook_txt.contains("mr-hook-hooktok"),
                "failed post-checkout hook must not leave a dangling worktree registration:\n{list_hook_txt}"
            );
        }
    }

    // trace:STORY-b6b1278890774ef993d2ebc327862470-924 | ai:antigravity
    #[test]
    fn story_home924_pr2b1_line_comment_sync_engine() {
        use std::sync::atomic::Ordering;
        let tmp = tempfile::tempdir().unwrap();
        let bare = tmp.path().join("r.git");
        let (a, b) = (tmp.path().join("a"), tmp.path().join("b"));
        let bstr = bare.to_str().unwrap();
        run_git_test(tmp.path(), &["init", "--bare", bstr]);
        for (d, n) in [(&a, "a"), (&b, "b")] {
            run_git_test(tmp.path(), &["clone", "-q", bstr, n]);
            run_git_test(d, &["config", "user.name", n]);
            run_git_test(d, &["config", "user.email", "t@e.com"]);
        }
        std::fs::write(a.join("a.rs"), "fn main() {}\n").unwrap();
        run_git_test(&a, &["add", "."]);
        run_git_test(&a, &["commit", "-qm", "i"]);
        run_git_test(&a, &["push", "-q", "origin", "HEAD"]);
        let mk = |id: &str, p: &str, body: &str| {
            let j = format!(
                r#"{{"id":"{id}","path":"{p}","side":"new","line":1,"author":"A","timestamp":"2026-12-08T00:00:00Z","body":"{body}"}}"#
            );
            serde_json::from_str::<LineComment>(&j).unwrap()
        };
        let ser = |cs: &[LineComment]| rlc::serialize_line_comments_jsonl(cs);
        let bl = |cs: &[LineComment]| hash_blob_object(&a, ser(cs).as_bytes()).unwrap();
        let rd = |m: &BTreeMap<String, String>| read_scope_line_comments_from_blobs(&a, "pr-9", m);
        let batch =
            |cs: &[LineComment], m: &BTreeMap<String, String>, ok: fn(&LineComment) -> bool| {
                build_unpublished_line_comments_batch(&a, "pr-9", "A", cs, m, ok)
            };
        let pfx = "reviews/pr-9/line-comments";
        let (rref, eb, ef) = (DEFAULT_REVIEW_SYNC_REF, BTreeMap::new(), BTreeMap::new());
        let oid = |d: &Path| git_resolve_ref_oid(d, rref);
        let blobs = |d: &Path| list_ref_blobs(d, &oid(d).unwrap()).unwrap();
        let keys = |d: &Path, p: &str| -> BTreeSet<String> {
            blobs(d).into_keys().filter(|k| k.starts_with(p)).collect()
        };
        let (c1, c2) = (mk("lc-1", "a.rs", "1"), mk("lc-2", "a.rs", "2"));
        let (c3, cex) = (mk("lc-3", "a.rs", "3"), mk("lc-x", ".env", "s"));
        let oa = bl(&[mk("lc-k", ".env", "rA")]);
        let ob = bl(&[mk("lc-k", "a.rs", "rB")]);
        // 1. Conflicting IDs in both orders + local wins over excluded synced record.
        let (k1, k2) = (format!("{pfx}/1.jsonl"), format!("{pfx}/2.jsonl"));
        let ab = BTreeMap::from([(k1.clone(), oa.clone()), (k2.clone(), ob.clone())]);
        let ba = BTreeMap::from([(k1, ob), (k2, oa.clone())]);
        let (rab, rba) = (rd(&ab), rd(&ba));
        let hk = |r: &LineCommentsLoadResult| r.warning.as_deref().unwrap_or("").contains("lc-k");
        assert!(rab.comments == rba.comments && hk(&rab) && hk(&rba));
        let mut loc = LineCommentsLoadResult::default();
        loc.comments.push(mk("lc-k", "a.rs", "loc"));
        let mrg = rlc::merge_line_comments(&rab, loc);
        assert!(mrg.comments[0].body == "loc" && hk(&mrg));
        // 2. Empty scope = 0 git calls; excluded path never enters batch.
        let g0 = SYNCED_LC_GIT_CALLS.with(|c| c.get());
        assert!(rd(&eb).comments.is_empty() && SYNCED_LC_GIT_CALLS.with(|c| c.get()) == g0);
        let (bf, bw) = batch(&[c1.clone(), cex], &eb, |c| c.path != ".env");
        let txt = String::from_utf8_lossy(bf.values().next().unwrap());
        assert!(bw.is_none() && bf.len() == 1 && txt.contains("lc-1") && !txt.contains("lc-x"));
        // 3. Incomplete (>256 batches, >2 MiB valid JSONL, timeout, Git error) publishes nothing.
        let many: BTreeMap<_, _> = (0..257)
            .map(|i| (format!("{pfx}/{i:03}.jsonl"), oa.clone()))
            .collect();
        let big_o = bl(&[mk("lc-big", "a.rs", &"z".repeat(750_000))]);
        let big: BTreeMap<_, _> = (0..3)
            .map(|i| (format!("{pfx}/b{i}.jsonl"), big_o.clone()))
            .collect();
        let bad = BTreeMap::from([(format!("{pfx}/m.jsonl"), "deadbeef".repeat(5))]);
        for m in [&many, &big, &bad] {
            let r = batch(&[c1.clone()], m, |_| true);
            assert!(r.0.is_empty() && r.1.is_some());
        }
        SYNCED_LC_TIMEOUT_MS.with(|c| c.set(0));
        let to = batch(&[c1.clone()], &ab, |_| true);
        SYNCED_LC_TIMEOUT_MS.with(|c| c.set(5000));
        assert!(to.0.is_empty() && to.1.is_some());
        // 4. Mode 100755 JSONL below line-comments/ survives sync.
        let seed = build_publish_payload("pr-9", "deadbee", Some("{}"), None, "A");
        sync_review_ref(&a, "origin", rref, false, true, &seed, "seed").unwrap();
        let ex_o = bl(&[mk("lc-exec", "a.rs", "exec")]);
        let mkt = |t: &str| {
            let r = git_run_with_stdin(&a, &[OsStr::new("mktree")], t.as_bytes()).unwrap();
            String::from_utf8(r).unwrap().trim().to_string()
        };
        let t1 = mkt(&format!("100755 blob {ex_o}\texec.jsonl\n"));
        let t2 = mkt(&format!("040000 tree {t1}\tline-comments\n"));
        let t3 = mkt(&format!("040000 tree {t2}\tpr-9\n"));
        let rt = mkt(&format!("040000 tree {t3}\treviews\n"));
        let ce = create_commit_object(&a, &rt, &[&oid(&a).unwrap()], "exec755").unwrap();
        run_git_test(&a, &["update-ref", rref, &ce]);
        sync_review_ref(&a, "origin", rref, true, true, &ef, "keep755").unwrap();
        assert!(blobs(&bare).contains_key(&format!("{pfx}/exec.jsonl")));
        let run_h = |pull: bool, h: SyncPushHooks<'_>| {
            sync_review_ref_with_hooks(&a, "origin", rref, pull, true, &ef, "t", h)
        };
        // 5. Remote moved + concurrent local writer between attempts (per-call hook, Alice-only).
        let (mut atts, c1b, cs12) = (Vec::new(), ser(&[c1.clone()]).into_bytes(), [c1, c2]);
        let mid = "reviews/pr-9/feedback/mid.jsonl";
        let mut bd5 = |m: &BTreeMap<String, String>| batch(&cs12, m, |_| true);
        let mut bp5 = |att| {
            atts.push(att);
            if att == 0 {
                let fb = BTreeMap::from([(format!("{pfx}/bob.jsonl"), c1b.clone())]);
                sync_review_ref(&b, "origin", rref, false, true, &fb, "bob").unwrap();
                let fl = BTreeMap::from([(mid.into(), b"{}\n".to_vec())]);
                commit_files_to_local_ref(&a, rref, &fl, "mid").unwrap();
            }
        };
        let mut h5 = SyncPushHooks::default();
        h5.build_dyn = Some(&mut bd5);
        h5.before_push = Some(&mut bp5);
        assert!(run_h(false, h5).unwrap().pushed && atts == vec![0, 1]);
        let (rb, lb) = (blobs(&bare), blobs(&a));
        assert!(rb.contains_key(mid) && lb.contains_key(mid));
        let okp =
            |p: &str| p.starts_with(pfx) && !p.ends_with("bob.jsonl") && !p.ends_with("exec.jsonl");
        let ao: Vec<_> = rb.iter().filter(|(p, _)| okp(p)).collect();
        let atxt = String::from_utf8(read_ref_blob(&bare, ao[0].1).unwrap()).unwrap();
        assert!(ao.len() == 1 && atxt.contains("lc-2") && !atxt.contains("lc-1"));
        // 6. Local ref moves between push and update-ref: succeeds with warning, keeps other writer.
        let aft = "reviews/pr-9/feedback/after.jsonl";
        let mut bd6 = |m: &BTreeMap<String, String>| batch(&[c3.clone()], m, |_| true);
        let mut ap6 = |_| {
            let f = BTreeMap::from([(aft.into(), b"{}\n".to_vec())]);
            commit_files_to_local_ref(&a, rref, &f, "after").unwrap();
        };
        let mut h6 = SyncPushHooks::default();
        h6.build_dyn = Some(&mut bd6);
        h6.after_push = Some(&mut ap6);
        let rr = run_h(false, h6).unwrap();
        assert!(rr.pushed && rr.line_comments_warning.is_some() && blobs(&a).contains_key(aft));
        // 7. can_push says yes, then no, with pull=true & push=true: nothing published, no local batch.
        let (rem0, rk0) = (oid(&bare), keys(&bare, pfx));
        let (mut calls, cv) = (0usize, [mk("lc-v", "a.rs", "v")]);
        let mut bd7 = |m: &BTreeMap<String, String>| batch(&cv, m, |_| true);
        let mut cp7 = || {
            calls += 1;
            calls == 1
        };
        let mut h7 = SyncPushHooks::default();
        h7.build_dyn = Some(&mut bd7);
        h7.can_push = Some(&mut cp7);
        let err = run_h(true, h7).unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains(SYNC_PUSH_ABORTED_MSG) && oid(&bare) == rem0 && keys(&a, pfx) == rk0);
        // 8. CLI sync (with & without --push) never publishes local line comments.
        let rdir = a.join(".aida/reviews");
        std::fs::create_dir_all(&rdir).unwrap();
        std::fs::write(rdir.join("r.sarif"), "{}").unwrap();
        let s8 = ser(&[mk("lc-cli", "a.rs", "c")]);
        std::fs::write(rdir.join("r.sarif.line-comments.jsonl"), s8).unwrap();
        let cli = collect_local_review_files_for_publish(&a, "pr-cli", "A");
        assert!(!cli.keys().any(|k| k.contains("line-comments")));
        sync_review_ref(&a, "origin", rref, true, false, &cli, "pull").unwrap();
        sync_review_ref(&a, "origin", rref, false, true, &cli, "push").unwrap();
        assert!(keys(&bare, "reviews/pr-cli/line-comments/").is_empty());
        // 9. Remote refuses push: generated SARIF stays saved in local ref, as on main.
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let hk = bare.join("hooks/pre-receive");
            std::fs::write(&hk, "#!/bin/sh\nexit 1\n").unwrap();
            std::fs::set_permissions(&hk, std::fs::Permissions::from_mode(0o755)).unwrap();
            let rf = build_publish_payload("pr-refused", "deadbee", Some("{}"), None, "A");
            assert!(sync_review_ref(&a, "origin", rref, false, true, &rf, "refused").is_err());
            assert!(!keys(&a, "reviews/pr-refused/runs/").is_empty());
        }
    }

    // trace:STORY-b6b1278890774ef993d2ebc327862470-924 | ai:antigravity
    #[test]
    fn story_home924_pr2b1b_empty_ref_pre_pull_guard_cas_and_sync_cmd() {
        let tmp = tempfile::tempdir().unwrap();
        let (bare, a, b) = (
            tmp.path().join("r.git"),
            tmp.path().join("a"),
            tmp.path().join("b"),
        );
        let bstr = bare.to_str().unwrap();
        run_git_test(tmp.path(), &["init", "--bare", bstr]);
        for (d, n) in [(&a, "a"), (&b, "b")] {
            run_git_test(tmp.path(), &["clone", "-q", bstr, n]);
            run_git_test(d, &["config", "user.name", n]);
            run_git_test(d, &["config", "user.email", "t@e.com"]);
        }
        std::fs::write(a.join("a.rs"), "fn main() {}\n").unwrap();
        for g in [
            &["add", "."][..],
            &["commit", "-qm", "i"],
            &["push", "-q", "origin", "HEAD"],
        ] {
            run_git_test(&a, g);
        }
        let rref = DEFAULT_REVIEW_SYNC_REF;
        let ef: BTreeMap<String, Vec<u8>> = BTreeMap::new();
        let oid = |d: &Path| git_resolve_ref_oid(d, rref);
        let par = |d: &Path| {
            let r = git_run(
                d,
                &[OsStr::new("rev-parse"), OsStr::new(&format!("{rref}^"))],
            )
            .unwrap();
            String::from_utf8(r).unwrap().trim().to_string()
        };
        let mk = |id: &str, body: &str| {
            let j = format!(
                r#"{{"id":"{id}","path":"a.rs","side":"new","line":1,"author":"A","timestamp":"2026-12-08T00:00:00Z","body":"{body}"}}"#
            );
            serde_json::from_str::<LineComment>(&j).unwrap()
        };
        let (c1, c2) = (mk("lc-e1", "1"), mk("lc-e2", "2"));
        let empty_tree = build_tree_from_blob_map(&a, &BTreeMap::new()).unwrap();
        // 1a. Empty-tree remote-only review ref preserves identity and history.
        let e_rem = create_commit_object(&a, &empty_tree, &[], "empty-rem").unwrap();
        run_git_test(&a, &["push", "-q", "origin", &format!("{e_rem}:{rref}")]);
        let mut bd1 = |m: &BTreeMap<String, String>| {
            build_unpublished_line_comments_batch(&a, "pr-9", "A", &[c1.clone()], m, |_| true)
        };
        let mut h1 = SyncPushHooks::default();
        h1.build_dyn = Some(&mut bd1);
        let r1 =
            sync_review_ref_with_hooks(&a, "origin", rref, false, true, &ef, "e1", h1).unwrap();
        assert!(
            r1.pushed
                && r1.line_comments_warning.is_none()
                && par(&bare) == e_rem
                && par(&a) == e_rem
        );
        // 1b. Empty-tree local-only review ref preserves identity and history with no spurious warning.
        run_git_test(&bare, &["update-ref", "-d", rref]);
        let e_loc = create_commit_object(&a, &empty_tree, &[], "empty-loc").unwrap();
        run_git_test(&a, &["update-ref", rref, &e_loc]);
        let mut bd2 = |m: &BTreeMap<String, String>| {
            build_unpublished_line_comments_batch(&a, "pr-9", "A", &[c2.clone()], m, |_| true)
        };
        let mut h2 = SyncPushHooks::default();
        h2.build_dyn = Some(&mut bd2);
        let r2 =
            sync_review_ref_with_hooks(&a, "origin", rref, false, true, &ef, "e2", h2).unwrap();
        assert!(
            r2.pushed
                && r2.line_comments_warning.is_none()
                && par(&bare) == e_loc
                && par(&a) == e_loc
        );
        // 2. Immediate can_push=false with pull=true, push=true leaves local ref untouched before pull.
        let loc_before = oid(&a);
        let fb = BTreeMap::from([("reviews/pr-9/feedback/rem.jsonl".into(), b"{}\n".to_vec())]);
        sync_review_ref(&b, "origin", rref, true, true, &fb, "rem").unwrap();
        let rem_now = oid(&bare);
        let mut no = || false;
        let mut h3 = SyncPushHooks::default();
        h3.can_push = Some(&mut no);
        let e3 =
            sync_review_ref_with_hooks(&a, "origin", rref, true, true, &ef, "no", h3).unwrap_err();
        assert!(
            e3.to_string().contains(SYNC_PUSH_ABORTED_MSG)
                && oid(&a) == loc_before
                && oid(&bare) == rem_now
        );
        // 3. Local ref moving during batch build triggers CAS retry and preserves concurrent feedback.
        let mut tries = 0usize;
        let mid = "reviews/pr-9/feedback/during-build.jsonl";
        let mut bd3 = |m: &BTreeMap<String, String>| {
            tries += 1;
            if tries == 1 {
                let fl = BTreeMap::from([(mid.into(), b"{}\n".to_vec())]);
                commit_files_to_local_ref(&a, rref, &fl, "during").unwrap();
            }
            build_unpublished_line_comments_batch(&a, "pr-9", "A", &[mk("lc-cas", "c")], m, |_| {
                true
            })
        };
        let mut h4 = SyncPushHooks::default();
        h4.build_dyn = Some(&mut bd3);
        let r4 =
            sync_review_ref_with_hooks(&a, "origin", rref, false, true, &ef, "cas", h4).unwrap();
        let blobs = |d: &Path| list_ref_blobs(d, &oid(d).unwrap()).unwrap();
        let has_lc = |d: &Path, id: &str| {
            read_scope_line_comments_from_blobs(d, "pr-9", &blobs(d))
                .comments
                .iter()
                .any(|c| c.id == id)
        };
        assert!(
            r4.pushed
                && tries == 2
                && blobs(&bare).contains_key(mid)
                && blobs(&a).contains_key(mid)
                && has_lc(&bare, "lc-cas")
                && has_lc(&a, "lc-cas")
        );
        // 4. Exercise handle_review_sync itself, both default (no flags) and --push.
        let rdir = a.join(".aida/reviews");
        std::fs::create_dir_all(&rdir).unwrap();
        std::fs::write(rdir.join("r.sarif"), "{}").unwrap();
        let lc_s = rlc::serialize_line_comments_jsonl(&[mk("lc-h", "hi")]);
        std::fs::write(rdir.join("r.sarif.line-comments.jsonl"), lc_s).unwrap();
        let _guard = crate::test_env::AmbientGuard::hermetic_and(&a, None, &[]);
        let run_sync = |push: bool, scope: &str| {
            handle_review_sync(&ReviewSyncArgs {
                pull: false,
                push,
                status: false,
                remote: "origin".into(),
                sync_ref: rref.into(),
                scope: Some(scope.into()),
                json: true,
            })
            .unwrap();
        };
        run_sync(false, "pr-cmd");
        run_sync(true, "pr-cmd-push");
        let rblobs = blobs(&bare);
        let has_p = |p: &str| rblobs.keys().any(|k| k.starts_with(p));
        assert!(has_p("reviews/pr-cmd/runs/") && has_p("reviews/pr-cmd-push/runs/"));
        assert!(
            !has_p("reviews/pr-cmd/line-comments/") && !has_p("reviews/pr-cmd-push/line-comments/")
        );
        // 5. Local 1 commit behind remote, nothing new, --push: remote stays put, local matches it.
        std::fs::remove_dir_all(&rdir).unwrap();
        let ah = BTreeMap::from([("reviews/pr-9/feedback/ahead.jsonl".into(), b"{}\n".to_vec())]);
        sync_review_ref(&b, "origin", rref, true, true, &ah, "ahead").unwrap();
        let rem_tip = oid(&bare).unwrap();
        assert_ne!(oid(&a).unwrap(), rem_tip);
        run_sync(true, "pr-cmd-push");
        assert!(oid(&bare).as_deref() == Some(&rem_tip) && oid(&a).as_deref() == Some(&rem_tip));
        // 6. Empty union early exit detects concurrent local ref creation (no batch) and retries.
        let rref_e = "refs/aida/review-empty-race";
        let (mut t_e, ev) = (0usize, "reviews/pr-9/feedback/empty-race.jsonl");
        let mut bd_e = |_: &BTreeMap<String, String>| {
            t_e += 1;
            if t_e == 1 {
                let fl = BTreeMap::from([(ev.into(), b"{}\n".to_vec())]);
                commit_files_to_local_ref(&a, rref_e, &fl, "race").unwrap();
            }
            (BTreeMap::new(), None)
        };
        let mut h_e = SyncPushHooks::default();
        h_e.build_dyn = Some(&mut bd_e);
        let r_e =
            sync_review_ref_with_hooks(&a, "origin", rref_e, false, true, &ef, "er", h_e).unwrap();
        let e_rem = git_resolve_ref_oid(&bare, rref_e).unwrap();
        assert!(r_e.pushed && t_e == 2 && list_ref_blobs(&bare, &e_rem).unwrap().contains_key(ev));
        // 7. SHA-256 repository first publish succeeds (both union and batch-only paths).
        let (b256, a256) = (tmp.path().join("r256.git"), tmp.path().join("a256"));
        let b256s = b256.to_str().unwrap();
        run_git_test(
            tmp.path(),
            &["init", "--object-format=sha256", "--bare", b256s],
        );
        run_git_test(tmp.path(), &["clone", "-q", b256s, "a256"]);
        run_git_test(&a256, &["config", "user.name", "a"]);
        run_git_test(&a256, &["config", "user.email", "a@t"]);
        let c256 = [mk("lc-256", "s")];
        let mut bd_s = |m: &BTreeMap<String, String>| {
            build_unpublished_line_comments_batch(&a256, "pr-9", "A", &c256, m, |_| true)
        };
        let mut h_s = SyncPushHooks::default();
        h_s.build_dyn = Some(&mut bd_s);
        let r2 = "refs/aida/review-256b";
        let r_s1 =
            sync_review_ref_with_hooks(&a256, "origin", rref, false, true, &ef, "s1", h_s).unwrap();
        let r_s2 = sync_review_ref(&a256, "origin", r2, false, true, &ah, "s2").unwrap();
        assert!(r_s1.pushed && r_s1.line_comments_warning.is_none() && r_s2.pushed);
        let b1 = git_resolve_ref_oid(&b256, rref).unwrap();
        assert!(b1.len() == 64 && git_resolve_ref_oid(&a256, rref).as_deref() == Some(b1.as_str()));
        assert_eq!(git_resolve_ref_oid(&b256, r2).unwrap().len(), 64);
        // 8. Non-move update-ref failure returns Git's own error immediately without retry.
        let lock = a.join(".git/refs/aida/reviews.lock");
        std::fs::create_dir_all(lock.parent().unwrap()).unwrap();
        std::fs::write(&lock, "").unwrap();
        let mut t_l = 0usize;
        let mut cp_l = || {
            t_l += 1;
            true
        };
        let mut h_l = SyncPushHooks::default();
        h_l.can_push = Some(&mut cp_l);
        let lf = BTreeMap::from([("reviews/pr-9/feedback/lk.jsonl".into(), b"{}\n".to_vec())]);
        let el = sync_review_ref_with_hooks(&a, "origin", rref, false, true, &lf, "lk", h_l)
            .unwrap_err()
            .to_string();
        assert!(t_l == 1 && !el.contains("moved concurrently") && el.contains("lock"));
    }

    // trace:STORY-b6b1278890774ef993d2ebc327862470-924 | ai:antigravity
    #[test]
    fn story_home924_pr2b1c_capacity_rng_diverged_and_empty_delete() {
        let tmp = tempfile::tempdir().unwrap();
        let (bare, a) = (tmp.path().join("r.git"), tmp.path().join("a"));
        let bstr = bare.to_str().unwrap();
        run_git_test(tmp.path(), &["init", "--bare", bstr]);
        run_git_test(tmp.path(), &["clone", "-q", bstr, "a"]);
        run_git_test(&a, &["config", "user.name", "A"]);
        run_git_test(&a, &["config", "user.email", "t@e.com"]);
        let mk = |id: &str, body: &str| {
            let j = format!(
                r#"{{"id":"{id}","path":"a.rs","side":"new","line":1,"author":"A","timestamp":"2026-12-08T00:00:00Z","body":"{body}"}}"#
            );
            serde_json::from_str::<LineComment>(&j).unwrap()
        };
        let (c1, c2) = (mk("lc-1", "1"), mk("lc-2", "2"));
        let pfx = "reviews/pr-9/line-comments";
        let o1 =
            hash_blob_object(&a, rlc::serialize_line_comments_jsonl(&[c1]).as_bytes()).unwrap();
        // 1. 256-batch and 2-MiB candidate capacity checks warn and refuse publish.
        let m256: BTreeMap<_, _> = (0..256)
            .map(|i| (format!("{pfx}/{i:03}.jsonl"), o1.clone()))
            .collect();
        let (f256, w256) =
            build_unpublished_line_comments_batch(&a, "pr-9", "A", &[c2.clone()], &m256, |_| true);
        assert!(f256.is_empty() && w256.as_deref().unwrap_or("").contains("256"));
        let obig = hash_blob_object(
            &a,
            rlc::serialize_line_comments_jsonl(&[mk("lc-s", &"a".repeat(780_000))]).as_bytes(),
        )
        .unwrap();
        let mbig = BTreeMap::from([
            (format!("{pfx}/s0.jsonl"), obig.clone()),
            (format!("{pfx}/s1.jsonl"), obig),
        ]);
        let big_c = [mk("lc-n", &"b".repeat(600_000))];
        let (fbig, wbig) =
            build_unpublished_line_comments_batch(&a, "pr-9", "A", &big_c, &mbig, |_| true);
        assert!(fbig.is_empty() && wbig.as_deref().unwrap_or("").contains("2 MiB"));
        // 2. Collision retries unique suffix; persistent collision and RNG error refuse.
        let now = chrono::Utc::now();
        let mut mcol = BTreeMap::new();
        for dt in -1..=5 {
            let ts = (now + chrono::Duration::seconds(dt)).format("%Y%m%dT%H%M%SZ");
            mcol.insert(format!("{pfx}/{ts}-a-deadbeef.jsonl"), o1.clone());
        }
        let mut seq = ["deadbeef", "cafebabe"].into_iter();
        let (fok, wok) = build_unpublished_line_comments_batch_with_rng(
            &a,
            "pr-9",
            "A",
            &[c2.clone()],
            &mcol,
            |_| true,
            || Ok(seq.next().unwrap().into()),
        );
        assert!(wok.is_none() && fok.keys().next().unwrap().ends_with("-cafebabe.jsonl"));
        let (fall, wall) = build_unpublished_line_comments_batch_with_rng(
            &a,
            "pr-9",
            "A",
            &[c2.clone()],
            &mcol,
            |_| true,
            || Ok("deadbeef".into()),
        );
        assert!(fall.is_empty() && wall.is_some());
        let (ferr, werr) = build_unpublished_line_comments_batch_with_rng(
            &a,
            "pr-9",
            "A",
            &[c2],
            &BTreeMap::new(),
            |_| true,
            || bail!("no rng"),
        );
        assert!(ferr.is_empty() && werr.is_some());
        // 3. Equal trees with local-only commits keep both histories on push-only sync (no batch).
        let ef: BTreeMap<String, Vec<u8>> = BTreeMap::new();
        let o2 = hash_blob_object(&a, b"{\"changed\":true}\n").unwrap();
        let t1 = build_tree_from_blob_map(
            &a,
            &BTreeMap::from([("reviews/pr-9/feedback/s.jsonl".into(), o1)]),
        )
        .unwrap();
        let t2 = build_tree_from_blob_map(
            &a,
            &BTreeMap::from([("reviews/pr-9/feedback/s.jsonl".into(), o2)]),
        )
        .unwrap();
        let c_rem = create_commit_object(&a, &t1, &[], "rem-base").unwrap();
        let c_mid = create_commit_object(&a, &t2, &[&c_rem], "loc-change").unwrap();
        let c_back = create_commit_object(&a, &t1, &[&c_mid], "loc-revert").unwrap();
        let r_div = "refs/aida/review-div";
        run_git_test(&a, &["push", "-q", "origin", &format!("{c_rem}:{r_div}")]);
        run_git_test(&a, &["update-ref", r_div, &c_back]);
        let rd = sync_review_ref(&a, "origin", r_div, false, true, &ef, "div").unwrap();
        let reaches = |d: &Path, anc: &str| {
            git_run(
                d,
                &[
                    OsStr::new("merge-base"),
                    OsStr::new("--is-ancestor"),
                    OsStr::new(anc),
                    OsStr::new(r_div),
                ],
            )
            .is_ok()
        };
        assert!(rd.pushed && reaches(&a, &c_mid) && reaches(&a, &c_back));
        assert!(reaches(&bare, &c_mid) && reaches(&bare, &c_back));
        // 4. Concurrent local ref delete during empty sync retries and exits cleanly (clears last_err).
        let r_del = "refs/aida/review-del";
        let et = build_tree_from_blob_map(&a, &BTreeMap::new()).unwrap();
        let ce = create_commit_object(&a, &et, &[], "emp").unwrap();
        run_git_test(&a, &["update-ref", r_del, &ce]);
        let mut tries = 0usize;
        let mut bd = |_: &BTreeMap<String, String>| {
            tries += 1;
            if tries == 1 {
                run_git_test(&a, &["update-ref", "-d", r_del]);
            }
            (BTreeMap::new(), None)
        };
        let mut h = SyncPushHooks::default();
        h.build_dyn = Some(&mut bd);
        let rdel =
            sync_review_ref_with_hooks(&a, "origin", r_del, false, true, &ef, "d", h).unwrap();
        assert!(tries == 2 && !rdel.pushed && rdel.published_files == 0);
    }

    // trace:STORY-b6b1278890774ef993d2ebc327862470-924 | ai:antigravity
    #[test]
    #[cfg(unix)]
    fn story_home924_pr2b1c_git_pipe_timeout_framing_and_exit() {
        if crate::test_env::run_path_isolated_test() {
            return;
        }
        use std::os::unix::fs::PermissionsExt;
        let tmp = tempfile::tempdir().unwrap();
        let (a, bin) = (tmp.path().join("a"), tmp.path().join("bin"));
        run_git_test(tmp.path(), &["init", "-q", a.to_str().unwrap()]);
        std::fs::create_dir_all(&bin).unwrap();
        let cap = aida_core::exec_context::Environment::capture();
        let old_path = cap.var("PATH").unwrap_or_default();
        let real_git = std::env::split_paths(old_path)
            .map(|d| d.join("git"))
            .find(|p| p.is_file())
            .unwrap();
        let (wrap, mode_f, pay_f) = (bin.join("git"), tmp.path().join("m"), tmp.path().join("p"));
        let payload = r#"{"id":"lc-p","path":"a.rs","side":"new","line":1,"author":"A","timestamp":"2026-12-08T00:00:00Z","body":"hi"}"#.to_string() + "\n";
        std::fs::write(&pay_f, &payload).unwrap();
        let sh = format!(
            "#!/bin/sh\ncase \" $* \" in *\" cat-file --batch \"*)\n  m=$(cat '{m}'); sz=$(wc -c < '{p}' | tr -d ' ')\n  case \"$m\" in\n    hang) (sleep 2) & sleep 2; exit 0 ;;\n    partial_hang) read -r o; printf '%s blob %s\\n' \"$o\" \"$sz\"; cat '{p}'; printf '\\n'; (sleep 2) & sleep 2; exit 0 ;;\n    no_nl) read -r o; printf '%s blob %s\\n' \"$o\" \"$sz\"; cat '{p}'; exit 0 ;;\n    bad_rc) read -r o; printf '%s blob %s\\n' \"$o\" \"$sz\"; cat '{p}'; printf '\\n'; exit 1 ;;\n  esac ;;\nesac\nexec '{g}' \"$@\"\n",
            m = mode_f.display(),
            p = pay_f.display(),
            g = real_git.display(),
        );
        std::fs::write(&wrap, sh).unwrap();
        std::fs::set_permissions(&wrap, std::fs::Permissions::from_mode(0o755)).unwrap();
        let fb = BTreeMap::from([("reviews/pr-9/line-comments/1.jsonl".into(), "a".repeat(40))]);
        let fb2 = BTreeMap::from([
            ("reviews/pr-9/line-comments/1.jsonl".into(), "a".repeat(40)),
            ("reviews/pr-9/line-comments/2.jsonl".into(), "b".repeat(40)),
        ]);
        let new_path = format!("{}:{old_path}", bin.display());
        let _env = crate::test_env::EnvVarsGuard::set(&[("PATH", new_path.as_str())]);
        SYNCED_LC_TIMEOUT_MS.with(|c| c.set(150));
        std::fs::write(&mode_f, "hang").unwrap();
        let t0 = std::time::Instant::now();
        let rh = read_scope_line_comments_from_blobs(&a, "pr-9", &fb);
        assert!(rh.incomplete && t0.elapsed() < Duration::from_millis(1200));
        SYNCED_LC_TIMEOUT_MS.with(|c| c.set(300));
        std::fs::write(&mode_f, "partial_hang").unwrap();
        let t1 = std::time::Instant::now();
        let rp = read_scope_line_comments_from_blobs(&a, "pr-9", &fb2);
        assert!(
            rp.incomplete
                && rp.omitted == 1
                && rp.comments.len() == 1
                && rp.comments[0].id == "lc-p"
                && t1.elapsed() < Duration::from_millis(1200)
        );
        let mut lc_other: LineComment = serde_json::from_str(payload.trim()).unwrap();
        lc_other.id = "lc-other".into();
        let (fp, wp) =
            build_unpublished_line_comments_batch(&a, "pr-9", "A", &[lc_other], &fb2, |_| true);
        assert!(fp.is_empty() && wp.as_deref().unwrap_or("").contains("incomplete"));
        SYNCED_LC_TIMEOUT_MS.with(|c| c.set(5000));
        for mode in ["no_nl", "bad_rc"] {
            std::fs::write(&mode_f, mode).unwrap();
            assert!(read_scope_line_comments_from_blobs(&a, "pr-9", &fb).incomplete);
        }
    }
}
