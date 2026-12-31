//! Pinned, strict discovery for the review watcher, and the pinned
//! commit-keyed CI read its readiness report takes.
// trace:TASK-1945 trace:TASK-1993 | ai:codex
use super::*;
use crate::forge::ForgeKind;
use crate::gate::dispatch_types::CiState;
use std::time::Duration;

#[derive(Debug, Clone)]
pub(crate) struct Change {
    // trace:BUG-3162 | ai:codex
    pub title: Option<String>,
    pub id: u64,
    pub head: String,
    // The change's own target branch; overlap is judged against it, as the
    // ordinary stale-base preflight does. trace:TASK-1993 | ai:claude
    pub base: String,
    pub author: String,
    pub gitlab: bool,
    pub overlap: Option<bool>,
    // Commits the head is behind its base, from the same probe as `overlap`.
    // trace:TASK-1945 | ai:claude
    pub behind: Option<u64>,
    // Whether the base fails to merge cleanly into the head, from the same
    // probe; judged only for an overlapping head, `None` when git cannot say.
    // trace:STORY-2821 | ai:claude
    pub conflict: Option<bool>,
    // The change's source branch, when the forge reported it: the watcher
    // asks whether a live lease still holds it. trace:BUG-2426 | ai:claude
    pub head_branch: Option<String>,
}
impl Change {
    pub fn key(&self) -> String {
        format!("{}-{}", if self.gitlab { "MR" } else { "PR" }, self.id)
    }
}
// trace:TASK-3888 | ai:codex
#[derive(Debug)]
pub(crate) struct WatchThrottle(pub String);

// A readiness read can turn a failed forge call into display text. Keep the
// refusal until the pass boundary, even if an intermediate reader absorbs it.
// trace:BUG-3162 | ai:codex
thread_local! {
    static RATE_LIMIT: std::cell::Cell<Option<bool>> = const { std::cell::Cell::new(None) };
}

pub(super) struct RateScope(Option<bool>);
impl RateScope {
    pub(super) fn enter() -> Self {
        Self(RATE_LIMIT.replace(Some(false)))
    }
}
impl Drop for RateScope {
    fn drop(&mut self) {
        RATE_LIMIT.set(self.0);
    }
}

pub(crate) fn rate_refusal(out: &std::process::Output) -> bool {
    if RATE_LIMIT.get().is_some()
        && !out.status.success()
        && [&out.stderr, &out.stdout].iter().any(|text| {
            let text = String::from_utf8_lossy(text).to_ascii_lowercase();
            text.contains("api rate limit")
                || text.contains("secondary rate limit")
                || text.contains("http 429")
        })
    {
        RATE_LIMIT.set(Some(true));
        return true;
    }
    false
}

pub(super) fn check_rate() -> Result<()> {
    if RATE_LIMIT.get() == Some(true) {
        return Err(WatchThrottle("API rate limit reached; retrying in 60 seconds".into()).into());
    }
    Ok(())
}
impl std::fmt::Display for WatchThrottle {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "discovery throttled: {}", self.0)
    }
}
impl std::error::Error for WatchThrottle {}

pub(crate) struct Repository {
    pub identity: String,
    kind: ForgeKind,
    host: String,
    project: String,
    remote: String,
}

// Apply the same repository-routing hygiene to probes and both child levels.
// trace:TASK-1993 | ai:codex
pub(crate) fn clear_routing(command: &mut Command) {
    for name in [
        "GH_REPO",
        "GLAB_REPO",
        "GITLAB_REPO",
        "GIT_DIR",
        "GIT_WORK_TREE",
        "GIT_COMMON_DIR",
        "GIT_INDEX_FILE",
        "GIT_NAMESPACE",
        "GIT_OBJECT_DIRECTORY",
        "GIT_CEILING_DIRECTORIES",
        "GIT_DISCOVERY_ACROSS_FILESYSTEM",
        "GIT_ALTERNATE_OBJECT_DIRECTORIES",
        "GIT_CONFIG_COUNT",
        "GIT_CONFIG_PARAMETERS",
        "AIDA_TEST_GH_BINARY",
        "AIDA_TEST_GLAB_BINARY",
    ] {
        command.env_remove(name);
    }
}

/// A listing page, or the origin revalidation before it, that its own
/// bounded read killed: a typed timeout, unlike a spawn failure or bad exit.
// trace:TASK-3875 | ai:claude
#[derive(Debug)]
pub(crate) struct ListingTimedOut;
impl std::fmt::Display for ListingTimedOut {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("forge listing read timed out")
    }
}
impl std::error::Error for ListingTimedOut {}

fn output(root: &Path, program: &str, args: &[&str]) -> Result<Vec<u8>> {
    let mut command = Command::new(program);
    command.current_dir(root).args(args).stdin(Stdio::null());
    clear_routing(&mut command);
    aida_core::store_locate::clear_git_tracing(
        &mut command,
        &aida_core::exec_context::Environment::capture(),
    );
    // trace:TASK-3854 | ai:codex
    let cap = std::time::Duration::from_secs(30);
    let timeout = crate::forge_lookup::forge_lookup_deadline()
        .map(|deadline| {
            deadline
                .saturating_duration_since(std::time::Instant::now())
                .min(cap)
        })
        .unwrap_or(cap);
    anyhow::ensure!(
        !timeout.is_zero(),
        "review-watch {program} deadline expired"
    );
    // The origin revalidation before each listing page runs here too.
    // trace:TASK-3875 | ai:claude
    let out = match crate::command_output_with_timeout_detail(command, timeout) {
        crate::BoundedCommandOutput::Completed(out) => out,
        crate::BoundedCommandOutput::TimedOut => {
            return Err(anyhow::Error::new(ListingTimedOut)
                .context(format!("review-watch {program} probe exceeded {timeout:?}")))
        }
        crate::BoundedCommandOutput::SpawnFailed => {
            anyhow::bail!("review-watch {program} probe failed to spawn")
        }
    };
    anyhow::ensure!(
        out.status.success(),
        "review-watch {program} probe failed ({})",
        out.status
    );
    anyhow::ensure!(
        out.stdout.len() as u64 <= LIMIT,
        "review-watch probe output exceeds size limit"
    );
    Ok(out.stdout)
}
/// Whether `base` fails to merge cleanly into `head`, by an in-memory merge
/// that touches no branch or worktree. `None` when git cannot say (a git
/// without `merge-tree --write-tree`, a timeout).
// trace:STORY-2821 | ai:claude
fn merge_conflicts(root: &Path, base: &str, head: &str) -> Option<bool> {
    let mut command = Command::new("git");
    command
        .current_dir(root)
        .args(["merge-tree", "--write-tree", "--name-only", base, head])
        .stdin(Stdio::null());
    clear_routing(&mut command);
    let out = crate::command_output_with_timeout(command, std::time::Duration::from_secs(30))?;
    match out.status.code() {
        Some(0) => Some(false),
        Some(1) => Some(true),
        _ => None,
    }
}
pub(super) fn git(root: &Path, args: &[&str]) -> Result<String> {
    String::from_utf8(output(root, "git", args)?).context("non-UTF8 Git probe output")
}
// Resolve the initial root with the same bounded, sanitized Git probes as all
// later operations. Ambient Git routing cannot select another repository.
// trace:TASK-1993 | ai:codex
pub(crate) fn main_root(start: &Path) -> Result<PathBuf> {
    // TASK-2053: recognise a seat clone before any git runs in `start`.
    // trace:TASK-2053 | ai:claude
    match crate::seat_clone::main_for(start) {
        crate::seat_clone::MainFor::Verified(main) => return Ok(main.canonicalize()?),
        crate::seat_clone::MainFor::Unverified(clone) => {
            return Err(crate::seat_clone::unverified_refusal(&clone))
        }
        crate::seat_clone::MainFor::NotAClone => {}
    }
    let top = output(start, "git", &["rev-parse", "--show-toplevel"])?;
    use std::os::unix::ffi::OsStrExt;
    let root = PathBuf::from(std::ffi::OsStr::from_bytes(
        top.strip_suffix(b"\n").context("invalid Git top level")?,
    ));
    match crate::seat_clone::main_for(&root) {
        crate::seat_clone::MainFor::Verified(main) => return Ok(main.canonicalize()?),
        crate::seat_clone::MainFor::Unverified(clone) => {
            return Err(crate::seat_clone::unverified_refusal(&clone))
        }
        crate::seat_clone::MainFor::NotAClone => {}
    }
    let listing = output(&root, "git", &["worktree", "list", "--porcelain", "-z"])?;
    let main = listing
        .split(|&b| b == 0)
        .next()
        .and_then(|row| row.strip_prefix(b"worktree "))
        .filter(|s| !s.is_empty())
        .context("cannot resolve review-watch main worktree")?;
    Ok(Path::new(std::ffi::OsStr::from_bytes(main)).canonicalize()?)
}

impl Repository {
    #[cfg(test)]
    pub(crate) fn origin_parts(&self) -> (&str, &str, &str) {
        (&self.host, &self.project, &self.remote)
    }
    pub fn load(root: &Path) -> Result<Self> {
        let remote = git(root, &["remote", "get-url", "origin"])?;
        let remote = remote.trim().to_string();
        // trace:STORY-3699 | ai:codex
        let kind = match crate::forge::detect_forge_kind(&remote) {
            ForgeKind::None => crate::forge::checked_configured_forge_kind(root)
                .map_err(anyhow::Error::msg)?
                .unwrap_or(ForgeKind::None),
            kind => kind,
        };
        anyhow::ensure!(
            matches!(kind, ForgeKind::GitHub | ForgeKind::GitLab),
            "review-watch needs a recognized GitHub or GitLab origin"
        );
        let host = crate::forge::forge_host_of(&remote).context("cannot pin forge host")?;
        let project = crate::forge::project_path_of(&remote).context("cannot pin forge project")?;
        anyhow::ensure!(
            project.split('/').count() >= 2
                && project.split('/').all(|part| !part.is_empty()
                    && part != "."
                    && part != ".."
                    && part
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))),
            "unsupported forge project path"
        );
        // The SSH port belongs to Git transport. The API uses the host name alone.
        // trace:BUG-2975 | ai:codex
        if let Some((scheme, rest)) = remote.split_once("://") {
            let authority = rest
                .split('/')
                .next()
                .unwrap_or("")
                .rsplit('@')
                .next()
                .unwrap_or("");
            if let Some((host, port)) = authority.rsplit_once(':') {
                let host_for_comparison = host.trim_end_matches('.');
                let ssh_only = host_for_comparison.eq_ignore_ascii_case("ssh.github.com")
                    || host_for_comparison.eq_ignore_ascii_case("altssh.gitlab.com");
                anyhow::ensure!(
                    scheme == "ssh" && !host.contains(':') && port.bytes().all(|b| b.is_ascii_digit())
                        && port.parse::<u16>().is_ok_and(|p| p != 0 && (p == 22 || !ssh_only)),
                    "review-watch refused origin port {port:?}, expected ssh with a port from 1 to 65535 (SSH-only hosts require port 22)"
                );
            }
        }
        Ok(Self {
            identity: format!(
                "{}:{host}/{project}",
                if kind == ForgeKind::GitLab {
                    "gitlab"
                } else {
                    "github"
                }
            ),
            kind,
            host,
            project,
            remote,
        })
    }
    /// `host/project` for a GitHub repository; `None` on GitLab.
    // trace:BUG-2426 | ai:claude
    pub fn github_slug(&self) -> Option<String> {
        (self.kind == ForgeKind::GitHub).then(|| format!("{}/{}", self.host, self.project))
    }
    pub fn pin_command(&self, command: &mut Command) {
        clear_routing(command);
        command
            .env("GH_HOST", &self.host)
            .env("GITLAB_HOST", &self.host);
    }
    fn json(&self, root: &Path, id: Option<u64>, page: u32) -> Result<serde_json::Value> {
        let pinned = Self::load(root)?;
        anyhow::ensure!(
            pinned.identity == self.identity,
            "origin identity changed during review-watch"
        );
        let mut command;
        let program;
        if self.kind == ForgeKind::GitHub {
            // Resolve through PATH at the bounded spawn. The ordinary resolver's
            // sanity `--version` probe is unbounded and unsuitable for a watcher.
            program = "gh";
            command = Command::new(program);
            command
                .env("GH_HOST", &self.host)
                .args(["pr", if id.is_some() { "view" } else { "list" }]);
            if let Some(id) = id {
                command.arg(id.to_string());
            } else {
                command.args(["--state", "open", "--limit", "1000"]);
            }
            command.args([
                "--repo",
                &format!("{}/{}", self.host, self.project),
                "--json",
                "number,headRefOid,headRefName,baseRefName,isDraft,state,author,title",
            ]);
        } else {
            program = "glab";
            command = Command::new(program);
            command
                .env("GITLAB_HOST", &self.host)
                .args(["api", "-X", "GET"]);
            let mut endpoint = format!(
                "projects/{}/merge_requests",
                self.project.replace('/', "%2F")
            );
            if let Some(id) = id {
                endpoint.push_str(&format!("/{id}"));
            }
            command.arg(endpoint);
            if id.is_none() {
                command.args([
                    "-f",
                    "state=opened",
                    "-f",
                    "per_page=100",
                    "-f",
                    &format!("page={page}"),
                ]);
            }
        }
        command.current_dir(root).stdin(Stdio::null());
        self.pin_command(&mut command);
        let timeout =
            crate::forge_lookup::remaining_call_budget(std::time::Duration::from_secs(30))?;
        // trace:TASK-3875 | ai:claude
        let out = match crate::command_output_with_timeout_detail(command, timeout) {
            crate::BoundedCommandOutput::Completed(out) => out,
            crate::BoundedCommandOutput::TimedOut => {
                return Err(anyhow::Error::new(ListingTimedOut)
                    .context(format!("{program} discovery timed out after {timeout:?}")))
            }
            crate::BoundedCommandOutput::SpawnFailed => {
                anyhow::bail!("{program} discovery failed to spawn; ensure {program} is on PATH")
            }
        };
        rate_refusal(&out);
        check_rate()?;
        anyhow::ensure!(
            out.status.success(),
            "forge discovery failed ({})",
            out.status
        );
        anyhow::ensure!(
            out.stdout.len() as u64 <= LIMIT,
            "forge discovery output exceeds size limit"
        );
        serde_json::from_slice(&out.stdout).context("invalid forge discovery JSON")
    }
    // trace:BUG-2735 | ai:codex
    pub fn discover_for_watch(&self, root: &Path) -> Result<Vec<Change>> {
        let backoff = crate::forge::review_watch_backoff(root, self.kind, self);
        check_rate()?;
        if let Some(reason) = backoff {
            return Err(WatchThrottle(reason).into());
        }
        self.discover(root)
    }
    pub fn discover(&self, root: &Path) -> Result<Vec<Change>> {
        let (changes, cut) = self.discover_with(root, |change, _| Ok(change))?;
        anyhow::ensure!(!cut, "forge discovery ran out of time");
        Ok(changes)
    }

    // Keep the title already returned in the GitLab listing for landing reads.
    // A page lost to the scoped read deadline returns the pages already read
    // with `true`: the caller reports a partial inventory, never a closed one.
    // trace:BUG-2730 | ai:codex ai:claude
    pub(crate) fn discover_with<T>(
        &self,
        root: &Path,
        project: impl Fn(Change, &serde_json::Value) -> Result<T>,
    ) -> Result<(Vec<T>, bool)> {
        self.discover_pages(|page| self.json(root, None, page), project)
    }

    // The page reader is a seam so a test can time out page two without a wait.
    // trace:TASK-3875 | ai:claude
    pub(crate) fn discover_pages<T>(
        &self,
        mut read: impl FnMut(u32) -> Result<serde_json::Value>,
        project: impl Fn(Change, &serde_json::Value) -> Result<T>,
    ) -> Result<(Vec<T>, bool)> {
        let mut changes = Vec::new();
        let mut ids = BTreeSet::new();
        for page in 1..=10 {
            let value = match read(page) {
                Ok(value) => value,
                // A typed timeout keeps the pages read even before the outer
                // deadline; a spawn failure, bad exit or changed origin fails.
                // trace:TASK-3875 | ai:claude
                Err(err)
                    if err.chain().any(|e| e.is::<ListingTimedOut>())
                        || crate::forge_lookup::forge_lookup_deadline()
                            .is_some_and(|end| std::time::Instant::now() >= end) =>
                {
                    return Ok((changes, true));
                }
                Err(err) => return Err(err),
            };
            let rows = value
                .as_array()
                .context("forge discovery did not return an array")?;
            let cap = if self.kind == ForgeKind::GitLab {
                100
            } else {
                1000
            };
            for row in rows {
                if let Some(change) = parse_change(row, self.kind == ForgeKind::GitLab)? {
                    anyhow::ensure!(ids.insert(change.id), "duplicate change in forge discovery");
                    changes.push(project(change, row)?);
                }
            }
            if rows.len() < cap {
                return Ok((changes, false));
            }
            anyhow::ensure!(
                self.kind == ForgeKind::GitLab && page < 10,
                "forge discovery reached its bounded page limit; no reviews dispatched"
            );
        }
        anyhow::bail!("incomplete forge discovery")
    }
    pub fn change(&self, root: &Path, id: u64) -> Result<Change> {
        // trace:BUG-3162 | ai:codex
        crate::forge_lookup::look_read(
            |look| &mut look.changes,
            root,
            || format!("{}#{id}", self.identity),
            || {
                let value = self.json(root, Some(id), 1)?;
                let change = parse_change(&value, self.kind == ForgeKind::GitLab)?
                    .context("change is closed or draft; no review started")?;
                anyhow::ensure!(change.id == id, "forge returned the wrong change identity");
                Ok(change)
            },
        )
    }
    /// Probe the change against its base; returns the base tip it judged.
    // trace:BUG-2566 | ai:claude — a conflict receipt records this tip.
    pub fn probe(&self, root: &Path, change: &mut Change) -> Result<String> {
        anyhow::ensure!(
            Self::load(root)?.identity == self.identity,
            "origin identity changed during base probe"
        );
        let (overlap, behind, conflict, base_tip) = self.overlap(root, change)?;
        change.overlap = Some(overlap);
        change.behind = Some(behind);
        change.conflict = conflict;
        Ok(base_tip)
    }
    fn api(
        &self,
        root: &Path,
        endpoint: &str,
        timeout: impl FnOnce() -> std::io::Result<Duration>,
    ) -> Result<std::process::Output> {
        anyhow::ensure!(
            Self::load(root)?.identity == self.identity,
            "origin identity changed during the CI read"
        );
        let gitlab = self.kind == ForgeKind::GitLab;
        let program = if gitlab { "glab" } else { "gh" };
        let mut command = Command::new(program);
        command
            .args(["api", "-X", "GET", endpoint])
            .current_dir(root)
            .stdin(Stdio::null());
        self.pin_command(&mut command);
        let out = crate::command_output_with_timeout(command, timeout()?)
            .with_context(|| format!("{program} CI read timed out or failed to spawn"))?;
        rate_refusal(&out);
        check_rate()?;
        anyhow::ensure!(
            out.stdout.len() as u64 <= LIMIT,
            "CI read output exceeds size limit"
        );
        Ok(out)
    }

    /// The newest pipeline for this commit, independent of individual job states.
    // trace:BUG-3018 | ai:codex
    pub(crate) fn pipeline(&self, root: &Path, sha: &str) -> Result<Option<CiState>> {
        anyhow::ensure!(
            self.kind == ForgeKind::GitLab && valid_sha(sha),
            "invalid GitLab pipeline target"
        );
        let project = format!("projects/{}", self.project.replace('/', "%2F"));
        let budget = || crate::forge_lookup::remaining_call_budget(Duration::from_secs(30));
        let get = |endpoint: &str| self.api(root, endpoint, budget);
        let out = get(&format!("{project}/pipelines?sha={sha}"))?;
        if !out.status.success() {
            let info = get(&project)?;
            anyhow::ensure!(info.status.success(), "GitLab project read failed");
            let info: serde_json::Value = serde_json::from_slice(&info.stdout)?;
            let disabled = match info.get("builds_access_level") {
                Some(level) => level == "disabled",
                None => info["jobs_enabled"] == false,
            };
            anyhow::ensure!(disabled, "GitLab pipelines read failed ({})", out.status);
            return Ok(None);
        }
        let rows: Vec<serde_json::Value> = serde_json::from_slice(&out.stdout)?;
        // Without its commit and number a row cannot be placed: not "no CI".
        let placed = |row: &serde_json::Value| {
            row["id"].is_u64() && row["sha"].as_str().is_some_and(valid_sha)
        };
        anyhow::ensure!(rows.iter().all(placed), "GitLab pipeline without id or sha");
        let matching = rows.iter().filter(|row| {
            let id = row["sha"].as_str().unwrap_or_default();
            id.eq_ignore_ascii_case(sha)
        });
        Ok(crate::forge::newest_glab_pipeline(matching).map(|row| {
            crate::forge::glab_ci_state_from_status(row["status"].as_str().unwrap_or_default())
        }))
    }

    /// Every CI check on `sha`, through the shared commit-keyed reader,
    /// pinned to this repository like discovery. Any failure is an error.
    // trace:TASK-1945 | ai:claude
    pub fn commit_checks(&self, root: &Path, sha: &str) -> Result<crate::forge::CommitChecks> {
        anyhow::ensure!(valid_sha(sha), "invalid commit for a CI read");
        let gitlab = self.kind == ForgeKind::GitLab;
        let program = if gitlab { "glab" } else { "gh" };
        let mut api = |endpoint: &str| -> Result<Vec<u8>> {
            let out = self.api(root, endpoint, || Ok(Duration::from_secs(30)))?;
            anyhow::ensure!(
                out.status.success(),
                "{program} CI read failed ({}): {}",
                out.status,
                bounded_diagnostic(String::from_utf8_lossy(&out.stderr).trim())
            );
            Ok(out.stdout)
        };
        if gitlab {
            crate::forge::gitlab_commit_checks(&self.project, sha, &mut api)
        } else {
            // trace:BUG-3162 | ai:codex
            crate::forge_lookup::look_read(
                |look| &mut look.checks,
                root,
                || sha.to_owned(),
                || crate::forge::github_commit_checks(&self.project, sha, &mut api),
            )
        }
    }
    /// Fetch by remote name, never by URL: a stored `user:token@` origin then
    /// reaches git only through the credential gate's environment, not argv
    /// (BUG-2181). The pinned identity is rechecked first.
    // trace:TASK-1993 | ai:claude
    // trace:STORY-2401 | ai:codex
    fn fetch(&self, root: &Path, refspecs: &[&str]) -> Result<()> {
        retry_fetch(
            || self.fetch_once(root, refspecs),
            crate::forge_confirmation::backoff,
        )
    }
    fn fetch_once(&self, root: &Path, refspecs: &[&str]) -> Result<()> {
        use aida_core::git_ops::RemoteCredentialsExt as _;
        anyhow::ensure!(
            Self::load(root)?.identity == self.identity,
            "origin identity changed during base probe"
        );
        let mut command = Command::new("git");
        command
            .current_dir(root)
            .args([
                "fetch",
                "--no-write-fetch-head",
                "--no-tags",
                "--",
                "origin",
            ])
            .args(refspecs)
            .stdin(Stdio::null());
        clear_routing(&mut command);
        command.remote_credentials(root, "origin");
        let out = crate::command_output_with_timeout(command, std::time::Duration::from_secs(30))
            .ok_or_else(|| {
            FetchUnavailable("review-watch git fetch failed or exceeded 30 seconds".into())
        })?;
        if !out.status.success() {
            return Err(FetchUnavailable(format!(
                "review-watch git fetch failed ({})",
                out.status
            ))
            .into());
        }
        Ok(())
    }
    fn overlap(&self, root: &Path, change: &Change) -> Result<(bool, u64, Option<bool>, String)> {
        let branch = change.base.as_str();
        git(root, &["check-ref-format", &format!("refs/heads/{branch}")])
            .context("change base branch is not a valid branch name")?;
        // The probing process's pid leads the ref name, so a sweep can tell a
        // leaked ref (its prober gone) from one a live watcher is using.
        // trace:TASK-1955 | ai:claude (TASK-1-413)
        // Its creation time follows, so a sweep keeps a fresh ref whatever
        // pid namespace its prober runs in. trace:TASK-1955 | ai:claude (TASK-2121)
        let prefix = format!(
            "{PROBE_REF_PREFIX}{}-t{}-{}",
            std::process::id(),
            chrono::Utc::now().timestamp(),
            uuid::Uuid::new_v4()
        );
        let base = format!("{prefix}/base");
        let head = format!("{prefix}/head");
        let base_spec = format!("+refs/heads/{branch}:{base}");
        let remote_head = if change.gitlab {
            format!("refs/merge-requests/{}/head", change.id)
        } else {
            format!("refs/pull/{}/head", change.id)
        };
        let head_spec = format!("+{remote_head}:{head}");
        let result = (|| {
            self.fetch(root, &[&base_spec, &head_spec])?;
            let resolved = git(root, &["rev-parse", "--verify", &head])?;
            anyhow::ensure!(
                resolved.trim() == change.head,
                "change head moved during discovery; retry the next pass"
            );
            let base_tip = git(root, &["rev-parse", "--verify", &base])?
                .trim()
                .to_string();
            anyhow::ensure!(valid_sha(&base_tip), "invalid base tip evidence");
            let behind = git(root, &["rev-list", "--count", &format!("{head}..{base}")])?
                .trim()
                .parse::<u64>()
                .context("invalid behind count")?;
            if behind == 0 {
                return Ok((false, 0, None, base_tip));
            }
            // Fast freshness reports the same overlap and conflict evidence as
            // any other change: which stale heads are refused is the project's
            // `[review] stale_base` policy alone. trace:STORY-2763 | ai:claude
            let ancestor = git(root, &["merge-base", &base, &head])?;
            let ancestor = ancestor.trim();
            anyhow::ensure!(valid_sha(ancestor), "invalid merge-base evidence");
            let names = |tip: &str| -> Result<BTreeSet<String>> {
                let bytes = output(
                    root,
                    "git",
                    &[
                        "diff",
                        "--no-renames",
                        "--name-only",
                        "-z",
                        ancestor,
                        tip,
                        "--",
                    ],
                )?;
                let text = String::from_utf8(bytes).context("non-UTF8 path evidence")?;
                Ok(text
                    .split('\0')
                    .filter(|s| !s.is_empty())
                    .map(String::from)
                    .collect())
            };
            let overlap = paths_overlap(&names(&base)?, &names(&head)?);
            // trace:STORY-2821 | ai:claude
            // trace:BUG-2725 | ai:codex
            let verify_merge = overlap
                || (!change.gitlab
                    && change.base == "main"
                    && crate::landing_policy::load(root).clean_merge_train());
            let conflict = verify_merge
                .then(|| merge_conflicts(root, &base, &head))
                .flatten();
            Ok((overlap, behind, conflict, base_tip))
        })();
        // These UUID refs belong only to this probe, never another watcher.
        let _ = output(root, "git", &["update-ref", "-d", &base]);
        let _ = output(root, "git", &["update-ref", "-d", &head]);
        result
    }
}

const PROBE_REF_PREFIX: &str = "refs/aida/review-watch/";

/// A probe ref younger than this is never swept. Only the probe's fetch has a
/// timeout (30 seconds); the local git steps after it carry none, so this is
/// a generous margin over a normal probe, not a hard bound on one.
// trace:TASK-1955 | ai:claude (TASK-2121)
const PROBE_REF_AGE_FLOOR_SECS: i64 = 600;

/// What a probe ref's `<probe>` name component records about its prober.
#[derive(Debug, PartialEq, Eq)]
pub(super) struct ProbeName {
    pub pid: Option<u32>,
    /// Creation time (unix seconds), recorded since TASK-2121.
    pub created: Option<i64>,
}

/// Parse `<pid>-t<secs>-<uuid>` (current), `<pid>-<uuid>` (TASK-1-413) or a
/// bare legacy `<uuid>`. Only a component whose remainder is a whole UUID
/// carries a pid, so a legacy UUID whose first group is all digits is not
/// read as one.
// trace:TASK-1955 | ai:claude (TASK-2121)
pub(super) fn parse_probe_name(probe: &str) -> ProbeName {
    let none = ProbeName {
        pid: None,
        created: None,
    };
    let Some((pid, rest)) = probe.split_once('-') else {
        return none;
    };
    let Ok(pid) = pid.parse::<u32>() else {
        return none;
    };
    let (created, uuid) = match rest
        .strip_prefix('t')
        .and_then(|r| r.split_once('-'))
        .and_then(|(secs, uuid)| Some((secs.parse::<i64>().ok()?, uuid)))
    {
        Some((secs, uuid)) => (Some(secs), uuid),
        None => (None, rest),
    };
    if uuid::Uuid::try_parse(uuid).is_err() {
        return none;
    }
    ProbeName {
        pid: Some(pid),
        created,
    }
}

/// Is a probe ref still possibly in use? Anything younger than the age floor
/// is kept: by its recorded creation time, else by its loose ref file's mtime
/// (`None` when packed, so old). Past the floor, only a pre-TASK-2121 ref
/// whose pid is alive is kept; a timestamped ref is judged by age alone, so a
/// prober in another pid namespace is never swept mid-probe.
// trace:TASK-1955 | ai:claude (TASK-2121)
pub(super) fn probe_ref_in_use(
    name: &ProbeName,
    now: i64,
    loose_mtime: Option<i64>,
    pid_alive: impl Fn(u32) -> bool,
) -> bool {
    // A time in the future (a skewed clock, a hand-made ref) is not young:
    // `now - t` is negative forever, so it would never be swept.
    // trace:TASK-1955 | ai:claude (TASK-2176)
    if name
        .created
        .or(loose_mtime)
        .is_some_and(|t| (0..PROBE_REF_AGE_FLOOR_SECS).contains(&(now - t)))
    {
        return true;
    }
    name.created.is_none() && name.pid.is_some_and(pid_alive)
}

/// Unix mtime of a loose ref's file, or `None` (packed or unreadable).
fn loose_ref_mtime(root: &Path, refname: &str) -> Option<i64> {
    let path = git(root, &["rev-parse", "--git-path", refname]).ok()?;
    let mtime = std::fs::metadata(root.join(path.trim()))
        .ok()?
        .modified()
        .ok()?;
    Some(chrono::DateTime::<chrono::Utc>::from(mtime).timestamp())
}

/// Delete probe refs left by a watcher killed between its fetch and its
/// `update-ref -d`: every `refs/aida/review-watch/<probe>/*` that
/// [`probe_ref_in_use`] does not keep. Returns how many were removed.
// trace:TASK-1955 | ai:claude (TASK-1-413) (TASK-2121)
pub(super) fn sweep_probe_refs(root: &Path) -> usize {
    let Ok(listing) = git(
        root,
        &["for-each-ref", "--format=%(refname)", PROBE_REF_PREFIX],
    ) else {
        return 0;
    };
    let now = chrono::Utc::now().timestamp();
    let mut removed = 0;
    for name in listing.lines().map(str::trim).filter(|l| !l.is_empty()) {
        let probe = parse_probe_name(
            name.strip_prefix(PROBE_REF_PREFIX)
                .and_then(|rest| rest.split('/').next())
                .unwrap_or_default(),
        );
        let mtime = probe
            .created
            .is_none()
            .then(|| loose_ref_mtime(root, name))
            .flatten();
        // Fetch-worker artifacts are not work ownership. Legacy PID-only
        // ref names still need the worker's process-death check to be swept.
        // This restored artifact-only compatibility site is inventoried in
        // proc_identity_legacy_baseline.json as well as the ownership ratchet.
        // trace:STORY-2325 | ai:codex
        if probe_ref_in_use(&probe, now, mtime, |pid| {
            crate::process_probe::pid_is_alive(pid)
        }) {
            continue;
        }
        if git(root, &["update-ref", "-d", name]).is_ok() {
            removed += 1;
        }
    }
    removed
}

pub(super) fn parse_change(value: &serde_json::Value, gitlab: bool) -> Result<Option<Change>> {
    let state = value
        .get("state")
        .and_then(|s| s.as_str())
        .context("missing change state")?;
    anyhow::ensure!(
        if gitlab {
            matches!(state, "opened" | "closed" | "merged")
        } else {
            matches!(state, "OPEN" | "CLOSED" | "MERGED")
        },
        "unknown change state"
    );
    if gitlab {
        if let (Some(a), Some(b)) = (
            value.get("draft").and_then(|v| v.as_bool()),
            value.get("work_in_progress").and_then(|v| v.as_bool()),
        ) {
            anyhow::ensure!(a == b, "conflicting GitLab draft evidence");
        }
    }
    let draft = value
        .get(if gitlab { "draft" } else { "isDraft" })
        .or_else(|| gitlab.then(|| value.get("work_in_progress")).flatten())
        .and_then(|v| v.as_bool())
        .context("missing draft evidence")?;
    if draft || state != if gitlab { "opened" } else { "OPEN" } {
        return Ok(None);
    }
    let id = value
        .get(if gitlab { "iid" } else { "number" })
        .and_then(|v| v.as_u64())
        .filter(|n| *n > 0)
        .context("missing change number")?;
    let head = value
        .get(if gitlab { "sha" } else { "headRefOid" })
        .and_then(|v| v.as_str())
        .filter(|h| valid_sha(h))
        .context("missing valid change head")?
        .to_string();
    let base = value
        .get(if gitlab {
            "target_branch"
        } else {
            "baseRefName"
        })
        .and_then(|v| v.as_str())
        .filter(|b| !b.is_empty() && b.len() <= 255 && !b.starts_with('-'))
        .context("missing change base branch")?
        .to_string();
    let author = value
        .get("author")
        .and_then(|v| v.get(if gitlab { "username" } else { "login" }))
        .and_then(|v| v.as_str())
        .filter(|a| !a.is_empty() && a.len() <= 256)
        .context("missing change author")?
        .to_string();
    anyhow::ensure!(
        aida_core::mailbox::recipient_id_rejection(&author).is_none(),
        "change author is not a valid mailbox identity"
    );
    // Optional: an unknown branch only means liveness cannot be judged.
    // trace:BUG-2426 | ai:claude
    let head_branch = value
        .get(if gitlab {
            "source_branch"
        } else {
            "headRefName"
        })
        .and_then(|v| v.as_str())
        .filter(|b| !b.is_empty() && b.len() <= 255)
        .map(String::from);
    Ok(Some(Change {
        title: value["title"].as_str().map(String::from),
        id,
        head,
        base,
        author,
        gitlab,
        overlap: None,
        behind: None,
        conflict: None,
        head_branch,
    }))
}

// A path and its descendant also conflict (file/directory replacement).
// trace:TASK-1993 | ai:codex
pub(super) fn paths_overlap(left: &BTreeSet<String>, right: &BTreeSet<String>) -> bool {
    let descendant = |paths: &BTreeSet<String>, name: &str| {
        let prefix = format!("{name}/");
        paths
            .range(prefix.clone()..)
            .next()
            .is_some_and(|path| path.starts_with(&prefix))
    };
    left.iter()
        .any(|name| right.contains(name) || descendant(right, name))
        || right.iter().any(|name| descendant(left, name))
}

/// A failed fetch is unavailable evidence, never a completed review attempt.
// trace:STORY-2401 | ai:codex
#[derive(Debug)]
pub(super) struct FetchUnavailable(pub(super) String);
impl std::fmt::Display for FetchUnavailable {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}
impl std::error::Error for FetchUnavailable {}

pub(super) fn retry_fetch(
    mut fetch: impl FnMut() -> Result<()>,
    mut pause: impl FnMut(),
) -> Result<()> {
    let mut last = String::new();
    for attempt in 0..3 {
        if attempt > 0 {
            pause();
        }
        match fetch() {
            Ok(()) => return Ok(()),
            Err(error) if error.downcast_ref::<FetchUnavailable>().is_some() => {
                last = format!("{error:#}");
                eprintln!("review-watch fetch unavailable ({}/3): {last}", attempt + 1);
            }
            Err(error) => return Err(error),
        }
    }
    Err(FetchUnavailable(last).into())
}
