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
    let trimmed = raw
        .strip_suffix(b"\n")
        .unwrap_or(&raw)
        .strip_suffix(b"\r")
        .unwrap_or_else(|| raw.strip_suffix(b"\n").unwrap_or(&raw));
    let p = bytes_to_path_buf(trimmed);
    Ok(if p.is_absolute() { p } else { root.join(p) })
}

fn short_rand_hex() -> String {
    let mut b = [0u8; 4];
    let _ = getrandom::getrandom(&mut b);
    format!("{:02x}{:02x}{:02x}{:02x}", b[0], b[1], b[2], b[3])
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
    let norm_ref = normalize_sync_ref(ref_name)?;
    let has_remote = git_has_remote(root, remote);
    let mut published_files = extra_files.len();

    if !extra_files.is_empty() && !push {
        commit_files_to_local_ref(root, &norm_ref, extra_files, commit_message)?;
    }

    let mut did_pull = false;
    let mut did_push = false;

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
        let mut last_err = None;
        for _attempt in 0..MAX_PUSH_RETRIES {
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
            for (path, bytes) in extra_files {
                let oid = hash_blob_object(root, bytes)?;
                merged.insert(path.clone(), oid);
            }
            if merged.is_empty() {
                published_files = 0;
                break;
            }
            let merged_tree = build_tree_from_blob_map(root, &merged)?;
            let remote_tree = remote_oid.as_deref().and_then(|roid| {
                git_run(
                    root,
                    &[
                        OsStr::new("rev-parse"),
                        OsStr::new(&format!("{roid}^{{tree}}")),
                    ],
                )
                .ok()
                .map(|b| String::from_utf8_lossy(&b).trim().to_string())
            });
            let tip_oid = if remote_tree.as_deref() == Some(merged_tree.as_str()) {
                remote_oid.clone().unwrap()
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
            git_run(
                root,
                &[
                    OsStr::new("update-ref"),
                    OsStr::new(&norm_ref),
                    OsStr::new(&tip_oid),
                ],
            )?;
            let refspec = format!("{norm_ref}:{norm_ref}");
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

fn bytes_to_path_buf(raw: &[u8]) -> PathBuf {
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        PathBuf::from(OsStr::from_bytes(raw))
    }
    #[cfg(not(unix))]
    {
        PathBuf::from(String::from_utf8_lossy(raw).into_owned())
    }
}

fn list_repo_worktrees(root: &Path) -> Vec<HomeBaseWorktreeItem> {
    list_repo_worktrees_with(root, |args| git_run(root, args))
}

fn list_repo_worktrees_with<F>(root: &Path, mut run: F) -> Vec<HomeBaseWorktreeItem>
where
    F: FnMut(&[&OsStr]) -> Result<Vec<u8>>,
{
    let (raw, nul_delimited) = match run(&[
        OsStr::new("worktree"),
        OsStr::new("list"),
        OsStr::new("--porcelain"),
        OsStr::new("-z"),
    ]) {
        Ok(bytes) => (bytes, true),
        Err(_) => {
            // Git < 2.36 does not support `worktree list --porcelain -z`; fall back to
            // newline-delimited `--porcelain` so ordinary linked worktrees stay listed.
            let Ok(bytes) = run(&[
                OsStr::new("worktree"),
                OsStr::new("list"),
                OsStr::new("--porcelain"),
            ]) else {
                return Vec::new();
            };
            (bytes, false)
        }
    };
    let current_canon = std::fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf());
    let common_dir = git_common_dir(root).ok();
    parse_worktree_list_porcelain(&raw, nul_delimited, &current_canon, common_dir.as_deref())
}

fn parse_worktree_list_porcelain(
    raw: &[u8],
    nul_delimited: bool,
    current_canon: &Path,
    common_dir: Option<&Path>,
) -> Vec<HomeBaseWorktreeItem> {
    let mut items = Vec::new();
    let mut wt_path: Option<PathBuf> = None;
    let mut head_sha = String::new();
    let mut branch = String::new();
    let mut is_bare = false;

    let mut flush_stanza = |wt_path: &mut Option<PathBuf>,
                            head_sha: &mut String,
                            branch: &mut String,
                            is_bare: &mut bool| {
        let taken_path = wt_path.take();
        let taken_head = std::mem::take(head_sha);
        let taken_branch = std::mem::take(branch);
        let bare = std::mem::replace(is_bare, false);
        if bare {
            return;
        }
        let Some(pb) = taken_path else {
            return;
        };
        let display_path = pb.to_string_lossy().into_owned();
        if taken_branch == "aida-store"
            || taken_branch == "aida/reviews"
            || display_path.contains("aida-review-worktrees")
            || is_ephemeral_review_worktree(common_dir, &pb, taken_branch.is_empty())
            || display_path.ends_with("/.aida-store")
        {
            return;
        }
        let canon = std::fs::canonicalize(&pb).unwrap_or_else(|_| pb.clone());
        let is_current = canon == current_canon;
        let dirty_tracked_files = if pb.is_dir() {
            count_dirty_tracked_files(&pb)
        } else {
            0
        };
        items.push(HomeBaseWorktreeItem {
            path: display_path,
            branch: if taken_branch.is_empty() {
                "(detached)".to_string()
            } else {
                taken_branch
            },
            head_sha: taken_head,
            is_current,
            dirty_tracked_files,
        });
    };

    let sep = if nul_delimited { 0u8 } else { b'\n' };
    for raw_field in raw.split(|&b| b == sep) {
        let field = if nul_delimited {
            raw_field
        } else {
            raw_field.strip_suffix(b"\r").unwrap_or(raw_field)
        };
        if field.is_empty() {
            flush_stanza(&mut wt_path, &mut head_sha, &mut branch, &mut is_bare);
            continue;
        }
        if let Some(rest) = field.strip_prefix(b"worktree ") {
            if !rest.is_empty() {
                wt_path = Some(bytes_to_path_buf(rest));
            }
        } else if let Some(rest) = field.strip_prefix(b"HEAD ") {
            head_sha = String::from_utf8_lossy(rest).trim().to_string();
        } else if let Some(rest) = field.strip_prefix(b"branch ") {
            let raw_b = String::from_utf8_lossy(rest);
            let trimmed = raw_b.trim();
            branch = trimmed
                .strip_prefix("refs/heads/")
                .unwrap_or(trimmed)
                .to_string();
        } else if field == b"bare" {
            is_bare = true;
        }
    }
    flush_stanza(&mut wt_path, &mut head_sha, &mut branch, &mut is_bare);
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

const EPHEMERAL_REVIEW_WT_PARENT_PREFIX: &str = "aida-review-wt-";
const EPHEMERAL_REVIEW_WT_LEAF_PREFIX: &str = "aida-ephemeral-";
/// Zero-byte directory sentinel placed inside our private `0700` temp parent AND
/// inside `<git-common-dir>/worktrees/<admin-dir>/` so any authorized reader of
/// the shared Git worktree registration (including another Unix UID unable to
/// traverse the private `0700` checkout parent) can reliably distinguish
/// AIDA-owned ephemeral review checkouts from colliding user-owned detached checkouts.
const EPHEMERAL_REVIEW_WT_SENTINEL_DIR: &str = ".aida-ephemeral-review-wt";

fn path_contains_newline(path: &Path) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        path.as_os_str()
            .as_bytes()
            .iter()
            .any(|&b| b == b'\n' || b == b'\r')
    }
    #[cfg(not(unix))]
    {
        let s = path.to_string_lossy();
        s.contains('\n') || s.contains('\r')
    }
}

fn is_safe_temp_base(canon: &Path) -> bool {
    if !canon.is_dir() || path_contains_newline(canon) {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        // SAFETY: geteuid has no preconditions.
        let me = unsafe { libc::geteuid() };
        for anc in canon.ancestors() {
            let Ok(meta) = std::fs::symlink_metadata(anc) else {
                return false;
            };
            if !meta.file_type().is_dir() {
                return false;
            }
            let uid = meta.uid();
            let mode = meta.mode();
            if uid != me && uid != 0 {
                return false;
            }
            let root_sticky = uid == 0 && (mode & 0o1000 != 0);
            if (mode & 0o002 != 0) && !root_sticky {
                return false;
            }
            if (mode & 0o020 != 0) && !root_sticky {
                return false;
            }
        }
    }
    true
}

fn has_git_admin_ephemeral_sentinel(common_dir: &Path, wt_path: &Path) -> bool {
    let wt_admin_root = common_dir.join("worktrees");
    let Ok(entries) = std::fs::read_dir(&wt_admin_root) else {
        return false;
    };
    let expected_gitfile = wt_path.join(".git");
    for entry in entries.flatten() {
        let admin_dir = entry.path();
        if !std::fs::symlink_metadata(admin_dir.join(EPHEMERAL_REVIEW_WT_SENTINEL_DIR))
            .is_ok_and(|m| m.file_type().is_dir())
        {
            continue;
        }
        let Ok(raw_gitdir) = std::fs::read(admin_dir.join("gitdir")) else {
            continue;
        };
        let trimmed = raw_gitdir
            .strip_suffix(b"\n")
            .unwrap_or(&raw_gitdir)
            .strip_suffix(b"\r")
            .unwrap_or_else(|| raw_gitdir.strip_suffix(b"\n").unwrap_or(&raw_gitdir));
        let recorded = bytes_to_path_buf(trimmed);
        if recorded == expected_gitfile {
            return true;
        }
    }
    false
}

fn is_ephemeral_review_worktree(common_dir: Option<&Path>, path: &Path, is_detached: bool) -> bool {
    if !is_detached {
        return false;
    }
    let Some(leaf) = path.file_name().and_then(|n| n.to_str()) else {
        return false;
    };
    let Some(parent) = path.parent() else {
        return false;
    };
    let Some(parent_name) = parent.file_name().and_then(|n| n.to_str()) else {
        return false;
    };
    if !leaf.starts_with(EPHEMERAL_REVIEW_WT_LEAF_PREFIX)
        || !parent_name.starts_with(EPHEMERAL_REVIEW_WT_PARENT_PREFIX)
    {
        return false;
    }
    if std::fs::symlink_metadata(parent.join(EPHEMERAL_REVIEW_WT_SENTINEL_DIR))
        .is_ok_and(|meta| meta.file_type().is_dir())
    {
        return true;
    }
    common_dir.is_some_and(|cd| has_git_admin_ephemeral_sentinel(cd, path))
}

fn select_temp_base_outside_git_common_dir(
    common_dir_canon: &Path,
    preferred_base: Option<&Path>,
) -> Result<PathBuf> {
    let mut candidates: Vec<PathBuf> = Vec::new();
    if let Some(pref) = preferred_base {
        candidates.push(pref.to_path_buf());
    }
    candidates.push(std::env::temp_dir());
    #[cfg(unix)]
    candidates.push(PathBuf::from("/tmp"));

    for cand in candidates {
        if let Ok(canon) = std::fs::canonicalize(&cand) {
            if is_safe_temp_base(&canon) && !canon.starts_with(common_dir_canon) {
                return Ok(canon);
            }
        }
    }
    bail!(
        "no safe temporary directory outside git common directory `{}` is available for isolated review worktree",
        common_dir_canon.display()
    )
}

#[cfg(unix)]
fn dir_owner_dev_ino(path: &Path) -> Option<(u32, u64, u64)> {
    use std::os::unix::fs::MetadataExt;
    let meta = std::fs::symlink_metadata(path).ok()?;
    if !meta.file_type().is_dir() {
        return None;
    }
    Some((meta.uid(), meta.dev(), meta.ino()))
}

/// Owned isolated detached review worktree created inside a private (`0700`) temporary
/// parent strictly outside `<git-common-dir>`.
///
/// Cleanup verifies parent and checkout ownership/identity before running `git worktree remove`
/// so a replaced ancestor can never redirect forced deletion outside the owned checkout;
/// if Git refuses (for example on a locked worktree), the checkout and parent directory are
/// preserved intact and an error is surfaced.
// trace:BUG-2874 | ai:antigravity
struct IsolatedReviewWorktree {
    root: PathBuf,
    wt_parent_canon: PathBuf,
    wt_path: PathBuf,
    #[cfg(unix)]
    wt_parent_id: (u32, u64, u64),
    #[cfg(unix)]
    wt_dir_id: Option<(u32, u64, u64)>,
    wt_parent: Option<tempfile::TempDir>,
}

impl IsolatedReviewWorktree {
    fn path(&self) -> &Path {
        &self.wt_path
    }

    fn parent_path(&self) -> Option<&Path> {
        self.wt_parent.as_ref().map(|d| d.path())
    }

    fn verify_cleanup_identity(&self) -> Result<()> {
        #[cfg(unix)]
        {
            // SAFETY: geteuid has no preconditions.
            let me = unsafe { libc::geteuid() };
            let Some(cur_parent) = dir_owner_dev_ino(&self.wt_parent_canon) else {
                bail!(
                    "refusing forced cleanup: temporary parent `{}` is missing or not a real directory",
                    self.wt_parent_canon.display()
                );
            };
            if cur_parent != self.wt_parent_id || cur_parent.0 != me {
                bail!(
                    "refusing forced cleanup: temporary parent `{}` ownership or identity changed",
                    self.wt_parent_canon.display()
                );
            }
            if let Some(expected_wt) = self.wt_dir_id {
                let Some(cur_wt) = dir_owner_dev_ino(&self.wt_path) else {
                    bail!(
                        "refusing forced cleanup: worktree `{}` is missing or not a real directory",
                        self.wt_path.display()
                    );
                };
                if cur_wt != expected_wt || cur_wt.0 != me {
                    bail!(
                        "refusing forced cleanup: worktree `{}` ownership or identity changed",
                        self.wt_path.display()
                    );
                }
            }
        }
        Ok(())
    }

    fn cleanup(&mut self) -> Result<()> {
        if self.wt_parent.is_none() {
            return Ok(());
        }
        if let Err(id_err) = self.verify_cleanup_identity() {
            if let Some(parent) = self.wt_parent.take() {
                let _ = parent.keep();
            }
            return Err(id_err);
        }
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
            Ok(out) if out.status.success() => {
                // Git unregistered and removed the worktree; now delete the private temp parent
                // and surface any removal error instead of silently discarding it.
                if let Some(parent) = self.wt_parent.take() {
                    let parent_path = parent.path().to_path_buf();
                    if let Err(err) = parent.close() {
                        bail!(
                            "removed isolated review worktree `{}` but failed to delete temporary parent `{}`: {err}",
                            self.wt_path.display(),
                            parent_path.display()
                        );
                    }
                }
                Ok(())
            }
            Ok(out) => {
                // Keep the directory intact on disk so Git's worktree registration does not dangle.
                if let Some(parent) = self.wt_parent.take() {
                    let _ = parent.keep();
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
                if let Some(parent) = self.wt_parent.take() {
                    let _ = parent.keep();
                }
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
        if self.wt_parent.is_some() {
            let _ = self.cleanup();
        }
    }
}

fn mark_git_admin_ephemeral_sentinel(common_dir_canon: &Path, wt_dir: &Path) {
    let Ok(raw) = std::fs::read(wt_dir.join(".git")) else {
        return;
    };
    let Some(rest) = raw.strip_prefix(b"gitdir: ") else {
        return;
    };
    let trimmed = rest
        .strip_suffix(b"\n")
        .unwrap_or(rest)
        .strip_suffix(b"\r")
        .unwrap_or_else(|| rest.strip_suffix(b"\n").unwrap_or(rest));
    let admin_raw = bytes_to_path_buf(trimmed);
    let admin_dir = if admin_raw.is_absolute() {
        admin_raw
    } else {
        wt_dir.join(admin_raw)
    };
    if let Ok(admin_canon) = std::fs::canonicalize(&admin_dir) {
        if admin_canon.starts_with(common_dir_canon.join("worktrees")) {
            let sentinel = admin_canon.join(EPHEMERAL_REVIEW_WT_SENTINEL_DIR);
            let _ = std::fs::create_dir(&sentinel);
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let _ = std::fs::set_permissions(&sentinel, std::fs::Permissions::from_mode(0o755));
            }
        }
    }
}

/// Create an isolated detached review worktree in a private (`0700`) temporary directory
/// strictly outside `<git-common-dir>`, so repo-confined `write_output` calls
/// (e.g. `.aida/reviews/<scope>-<sha>.sarif`) never trip `--write refuses Git metadata`.
// trace:BUG-2874 | ai:antigravity
fn create_isolated_review_worktree(
    root: &Path,
    scope_clean: &str,
    token: &str,
    head_oid: &str,
) -> Result<IsolatedReviewWorktree> {
    create_isolated_review_worktree_in(root, scope_clean, token, head_oid, None)
}

fn create_isolated_review_worktree_in(
    root: &Path,
    scope_clean: &str,
    token: &str,
    head_oid: &str,
    preferred_temp_base: Option<&Path>,
) -> Result<IsolatedReviewWorktree> {
    let common_dir = git_common_dir(root)?;
    let common_dir_canon = std::fs::canonicalize(&common_dir).unwrap_or(common_dir);
    let temp_base =
        select_temp_base_outside_git_common_dir(&common_dir_canon, preferred_temp_base)?;

    let mut builder = tempfile::Builder::new();
    builder.prefix(EPHEMERAL_REVIEW_WT_PARENT_PREFIX);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        builder.permissions(std::fs::Permissions::from_mode(0o700));
    }
    let wt_parent = builder
        .tempdir_in(&temp_base)
        .context("create private temporary parent directory for isolated review worktree")?;

    let wt_parent_canon = std::fs::canonicalize(wt_parent.path())
        .context("canonicalize isolated review worktree temp parent")?;
    anyhow::ensure!(
        !wt_parent_canon.starts_with(&common_dir_canon),
        "isolated review worktree temp parent `{}` resolved inside git common directory `{}`",
        wt_parent_canon.display(),
        common_dir_canon.display()
    );
    #[cfg(unix)]
    let wt_parent_id =
        dir_owner_dev_ino(&wt_parent_canon).context("stat isolated review worktree temp parent")?;

    std::fs::create_dir(wt_parent_canon.join(EPHEMERAL_REVIEW_WT_SENTINEL_DIR))
        .context("create ephemeral review worktree ownership marker")?;

    let leaf_name = format!("{EPHEMERAL_REVIEW_WT_LEAF_PREFIX}{scope_clean}-{token}");
    let wt_dir = wt_parent_canon.join(&leaf_name);
    let mut owned = IsolatedReviewWorktree {
        root: root.to_path_buf(),
        wt_parent_canon: wt_parent_canon.clone(),
        wt_path: wt_dir.clone(),
        #[cfg(unix)]
        wt_parent_id,
        #[cfg(unix)]
        wt_dir_id: None,
        wt_parent: Some(wt_parent),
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
        if wt_dir.exists() {
            #[cfg(unix)]
            {
                owned.wt_dir_id = dir_owner_dev_ino(&wt_dir);
            }
            // A failed post-checkout hook leaves the checkout created and registered in Git;
            // unregister through Git before removing the temp parent (or preserve on refusal).
            if let Err(clean_err) = owned.cleanup() {
                return Err(add_err.context(format!(
                    "isolated review worktree cleanup failed (preserved at `{}`): {clean_err:#}",
                    wt_dir.display()
                )));
            }
        } else if let Some(parent) = owned.wt_parent.take() {
            let _ = parent.close();
        }
        return Err(add_err);
    }
    #[cfg(unix)]
    {
        owned.wt_dir_id = dir_owner_dev_ino(&wt_dir);
    }
    mark_git_admin_ephemeral_sentinel(&common_dir_canon, &wt_dir);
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
        std::fs::create_dir_all(&repo).unwrap();
        run_git_test(&repo, &["init", "-b", "main", "-q"]);
        run_git_test(&repo, &["config", "user.name", "Dev"]);
        run_git_test(&repo, &["config", "user.email", "dev@example.com"]);
        std::fs::write(repo.join("lib.rs"), "pub fn base() {}\n").unwrap();
        run_git_test(&repo, &["add", "."]);
        run_git_test(&repo, &["commit", "-q", "-m", "base"]);

        // Positive control 1: an ordinary branch worktree with a colliding `aida-review-wt-` name
        // must remain visible in `list_repo_worktrees`.
        let ordinary_wt = tmp.path().join("aida-review-wt-dashboard");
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

        // Positive control 2: a manually maintained DETACHED worktree whose parent AND leaf both
        // collide with the ephemeral prefixes must ALSO stay visible in `list_repo_worktrees`.
        let colliding_parent = tmp.path().join("aida-review-wt-team");
        std::fs::create_dir_all(&colliding_parent).unwrap();
        let colliding_detached = colliding_parent.join("aida-ephemeral-investigation");
        run_git_test(
            &repo,
            &[
                "worktree",
                "add",
                "--detach",
                colliding_detached.to_str().unwrap(),
                "HEAD",
            ],
        );

        let head_oid = git_resolve_ref_oid(&repo, "HEAD").unwrap();
        // Even if the configured temp root lies inside `<git-common-dir>`, the helper must
        // select a resolved temp parent strictly outside `.git`.
        let git_inner_tmp = repo.join(".git").join("custom-tmp");
        std::fs::create_dir_all(&git_inner_tmp).unwrap();
        let mut wt = create_isolated_review_worktree_in(
            &repo,
            "mr-1",
            "testtok",
            &head_oid,
            Some(&git_inner_tmp),
        )
        .unwrap();
        let wt_dir = wt.path().to_path_buf();
        let wt_parent_dir = wt.parent_path().unwrap().to_path_buf();

        // Private 0700 parent directory on Unix.
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::symlink_metadata(&wt_parent_dir)
                .unwrap()
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(
                mode, 0o700,
                "isolated review worktree temp parent must be 0700, got {mode:o}"
            );
        }

        // Must be outside `.git` so `write_output` accepts `.aida/reviews/<file>.sarif`.
        let sarif_rel = PathBuf::from(".aida/reviews/mr-1-abc123.sarif");
        crate::review_prepare::write_output(&wt_dir, &sarif_rel, r#"{"version":"2.1.0"}"#)
            .expect("write_output inside isolated review worktree must not refuse Git metadata");
        assert!(wt_dir.join(&sarif_rel).is_file());

        // Temporary review worktree must be omitted, while ordinary attached & colliding detached
        // user worktrees stay listed.
        let wts = list_repo_worktrees(&repo);
        assert!(
            wts.iter()
                .any(|w| w.branch == "feat/dashboard"
                    && w.path.ends_with("aida-review-wt-dashboard")),
            "ordinary worktree with colliding name must remain listed: {wts:#?}"
        );
        assert!(
            wts.iter()
                .any(|w| w.path.ends_with("aida-ephemeral-investigation")),
            "user-owned detached worktree with colliding prefixes must remain listed: {wts:#?}"
        );
        assert!(
            !wts.iter().any(|w| Path::new(&w.path) == wt_dir),
            "temporary review worktree should be hidden: {wts:#?}"
        );

        // Positive control for Git < 2.36 fallback (where `worktree list --porcelain -z`
        // exits non-zero): ordinary linked worktrees AND colliding user detached checkouts
        // remain listed while the ephemeral review checkout stays hidden.
        let fallback_wts = list_repo_worktrees_with(&repo, |args| {
            if args.contains(&OsStr::new("-z")) {
                bail!("error: unknown switch `z`");
            }
            git_run(&repo, args)
        });
        assert!(
            fallback_wts.iter().any(|w| {
                w.branch == "feat/dashboard" && w.path.ends_with("aida-review-wt-dashboard")
            }),
            "Git < 2.36 fallback must keep ordinary linked worktrees listed: {fallback_wts:#?}"
        );
        assert!(
            fallback_wts
                .iter()
                .any(|w| w.path.ends_with("aida-ephemeral-investigation")),
            "Git < 2.36 fallback must keep user-owned detached colliding worktree listed: {fallback_wts:#?}"
        );
        assert!(
            !fallback_wts.iter().any(|w| Path::new(&w.path) == wt_dir),
            "Git < 2.36 fallback must still hide ephemeral review worktree: {fallback_wts:#?}"
        );

        // Verify exclusion from an independent second OS process while this process holds
        // both the ordinary ephemeral checkout AND a non-UTF-8 temp-root ephemeral checkout
        // (proves cross-process sentinel visibility and non-lossy `--porcelain -z` parsing).
        #[cfg(target_os = "linux")]
        {
            use std::os::unix::ffi::OsStrExt;
            use std::os::unix::fs::PermissionsExt;
            let non_utf8_base = tmp.path().join(OsStr::from_bytes(b"nonutf8-\xff-tmp"));
            std::fs::create_dir_all(&non_utf8_base).unwrap();
            std::fs::set_permissions(&non_utf8_base, std::fs::Permissions::from_mode(0o700))
                .unwrap();
            let mut non_utf8_wt = create_isolated_review_worktree_in(
                &repo,
                "mr-nonutf8",
                "tok99",
                &head_oid,
                Some(&non_utf8_base),
            )
            .expect("create isolated review worktree under non-UTF-8 temp base");
            let child_out = std::process::Command::new("/proc/self/exe")
                .args([
                    "--exact",
                    "review_hub::tests::bug2874_second_process_worktree_listing_probe",
                    "--nocapture",
                ])
                .env("AIDA_BUG2874_PROBE_REPO", &repo)
                .env("AIDA_BUG2874_HIDDEN_WT", &wt_dir)
                .env(
                    "AIDA_BUG2874_HIDDEN_SUBSTR",
                    "aida-ephemeral-mr-nonutf8-tok99",
                )
                .output()
                .expect("spawn second process for cross-process worktree listing check");
            assert!(
                child_out.status.success(),
                "second process worktree listing check failed:\nstdout:\n{}\nstderr:\n{}",
                String::from_utf8_lossy(&child_out.stdout),
                String::from_utf8_lossy(&child_out.stderr),
            );
            non_utf8_wt
                .cleanup()
                .expect("clean up non-UTF-8 isolated review worktree");

            // Regression (cross-UID readability): even when the private 0700 temp parent
            // cannot be traversed (mode 0000, simulating another Unix UID with read access
            // to `<git-common-dir>/worktrees/`), `list_repo_worktrees` MUST still hide the
            // ephemeral checkout via the git-admin sentinel while keeping colliding user
            // detached worktrees visible.
            std::fs::set_permissions(&wt_parent_dir, std::fs::Permissions::from_mode(0o000))
                .unwrap();
            let cross_uid_wts = list_repo_worktrees(&repo);
            std::fs::set_permissions(&wt_parent_dir, std::fs::Permissions::from_mode(0o700))
                .unwrap();
            assert!(
                !cross_uid_wts.iter().any(|w| Path::new(&w.path) == wt_dir),
                "untraversable 0700 parent must still hide ephemeral checkout via git-admin sentinel: {cross_uid_wts:#?}"
            );
            assert!(
                cross_uid_wts
                    .iter()
                    .any(|w| w.path.ends_with("aida-ephemeral-investigation")),
                "colliding user-owned detached worktree must remain visible in cross-UID view: {cross_uid_wts:#?}"
            );

            // Regression (untrusted non-sticky 0777 base + newline-bearing base):
            // both must be skipped in favor of a safe temp base so forced cleanup cannot be
            // redirected and Git < 2.36 fallback parsing cannot emit a truncated bogus row.
            let unsafe_base = tmp.path().join("unsafe-0777-base");
            std::fs::create_dir_all(&unsafe_base).unwrap();
            std::fs::set_permissions(&unsafe_base, std::fs::Permissions::from_mode(0o777)).unwrap();
            let mut from_unsafe = create_isolated_review_worktree_in(
                &repo,
                "mr-unsafe",
                "toku",
                &head_oid,
                Some(&unsafe_base),
            )
            .expect("untrusted non-sticky 0777 base must fall back to a safe temp base");
            assert!(
                !from_unsafe.path().starts_with(&unsafe_base),
                "ephemeral checkout must not be placed under non-sticky 0777 base: {}",
                from_unsafe.path().display()
            );
            from_unsafe.cleanup().unwrap();

            let nl_base = tmp.path().join("newline\nbase");
            std::fs::create_dir_all(&nl_base).unwrap();
            std::fs::set_permissions(&nl_base, std::fs::Permissions::from_mode(0o700)).unwrap();
            let mut from_nl = create_isolated_review_worktree_in(
                &repo,
                "mr-nl",
                "toknl",
                &head_oid,
                Some(&nl_base),
            )
            .expect("newline-bearing temp base must fall back to a safe temp base");
            assert!(
                !from_nl.path().starts_with(&nl_base),
                "ephemeral checkout must not be placed under newline-bearing temp base: {}",
                from_nl.path().display()
            );
            let nl_fallback_wts = list_repo_worktrees_with(&repo, |args| {
                if args.contains(&OsStr::new("-z")) {
                    bail!("error: unknown switch `z`");
                }
                git_run(&repo, args)
            });
            assert!(
                !nl_fallback_wts
                    .iter()
                    .any(|w| w.path.contains("mr-nl-toknl") || w.path.contains("newline")),
                "legacy fallback must not emit bogus row for newline-skipped base: {nl_fallback_wts:#?}"
            );
            from_nl.cleanup().unwrap();
        }

        // Production cleanup must remove worktree, temp parent, and Git registration cleanly.
        wt.cleanup().expect("production cleanup succeeds");
        assert!(!wt_dir.exists(), "worktree dir removed");
        assert!(!wt_parent_dir.exists(), "temp parent removed");
        let list_out = build_host_git_cmd(&repo, &[OsStr::new("worktree"), OsStr::new("list")])
            .output()
            .unwrap();
        let list_txt = String::from_utf8_lossy(&list_out.stdout);
        assert!(
            !list_txt.contains(&wt_dir.to_string_lossy().to_string()),
            "Git worktree registration must be removed after cleanup:\n{list_txt}"
        );

        // Regression (replaced checkout identity): if the checkout directory's inode is
        // replaced before cleanup, cleanup MUST refuse forced deletion and preserve it.
        #[cfg(unix)]
        {
            let mut replaced_wt =
                create_isolated_review_worktree(&repo, "mr-id", "idtok", &head_oid).unwrap();
            let replaced_dir = replaced_wt.path().to_path_buf();
            let replaced_parent = replaced_wt.parent_path().unwrap().to_path_buf();
            let moved_aside = replaced_parent.join("moved-aside");
            std::fs::rename(&replaced_dir, &moved_aside).unwrap();
            std::fs::create_dir(&replaced_dir).unwrap();
            std::fs::write(replaced_dir.join("precious.txt"), "do not delete\n").unwrap();
            let id_err = replaced_wt
                .cleanup()
                .expect_err("cleanup must refuse forced deletion when checkout inode changed");
            assert!(
                id_err.to_string().contains("identity changed"),
                "unexpected identity refusal: {id_err:#}"
            );
            assert!(
                replaced_dir.join("precious.txt").is_file(),
                "replaced directory contents must NOT be deleted on identity mismatch"
            );
            // Restore and clean up test fixture cleanly.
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
            let _ = std::fs::remove_dir_all(&replaced_parent);
        }

        // When Git refuses removal (locked worktree), cleanup must surface the error and keep
        // the directory + registration intact rather than leaving a dangling registration.
        let mut locked_wt =
            create_isolated_review_worktree(&repo, "mr-2", "lockedtok", &head_oid).unwrap();
        let locked_dir = locked_wt.path().to_path_buf();
        let locked_parent = locked_wt.parent_path().unwrap().to_path_buf();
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
        let list_after_lock =
            build_host_git_cmd(&repo, &[OsStr::new("worktree"), OsStr::new("list")])
                .output()
                .unwrap();
        let list_after_txt = String::from_utf8_lossy(&list_after_lock.stdout);
        assert!(
            list_after_txt.contains(&locked_dir.to_string_lossy().to_string()),
            "Git worktree registration should stay consistent with preserved directory:\n{list_after_txt}"
        );

        // Clean up locked fixture so test tempdir leaves no leftovers.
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
        let _ = std::fs::remove_dir_all(&locked_parent);

        // Regression: a failing post-checkout hook leaves Git's worktree registered after
        // `git worktree add` exits non-zero; our helper must unregister it cleanly so no
        // dangling worktree registration survives.
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let hooks_dir = repo.join(".git/hooks");
            std::fs::create_dir_all(&hooks_dir).unwrap();
            let hook = hooks_dir.join("post-checkout");
            std::fs::write(&hook, "#!/bin/sh\nexit 1\n").unwrap();
            std::fs::set_permissions(&hook, std::fs::Permissions::from_mode(0o755)).unwrap();
            let err = create_isolated_review_worktree(&repo, "mr-hook", "hooktok", &head_oid)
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

    // trace:BUG-2874 | ai:antigravity
    #[test]
    fn bug2874_second_process_worktree_listing_probe() {
        let env = aida_core::exec_context::Environment::capture();
        let Ok(repo) = env.var("AIDA_BUG2874_PROBE_REPO") else {
            return;
        };
        let hidden = env
            .var("AIDA_BUG2874_HIDDEN_WT")
            .expect("AIDA_BUG2874_HIDDEN_WT must be set alongside AIDA_BUG2874_PROBE_REPO");
        let wts = list_repo_worktrees(Path::new(repo));
        assert!(
            !wts.iter().any(|w| Path::new(&w.path) == Path::new(hidden)),
            "second OS process must hide active ephemeral review worktree `{hidden}`: {wts:#?}"
        );
        if let Ok(hidden_substr) = env.var("AIDA_BUG2874_HIDDEN_SUBSTR") {
            assert!(
                !wts.iter().any(|w| w.path.contains(hidden_substr)),
                "second OS process must hide non-UTF-8 ephemeral review worktree `{hidden_substr}`: {wts:#?}"
            );
        }
        assert!(
            wts.iter()
                .any(|w| w.branch == "feat/dashboard"
                    && w.path.ends_with("aida-review-wt-dashboard")),
            "second OS process must keep ordinary colliding worktree visible: {wts:#?}"
        );
        assert!(
            wts.iter()
                .any(|w| w.path.ends_with("aida-ephemeral-investigation")),
            "second OS process must keep user-owned detached colliding worktree visible: {wts:#?}"
        );
    }
}
