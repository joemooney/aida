//! Shadow adversarial review trial: off unless `[review] shadow_adversarial`
//! is on. A shadow run never records a verdict, never touches a merge hold,
//! never posts to the forge and never blocks the review it shadows; its only
//! output is one row in a local results file. Any failure is logged and
//! ignored.
// trace:STORY-3183 | ai:claude
use crate::process_retry::RetryEtxtbsy;
use anyhow::{Context, Result};
use std::io::{Read, Seek};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc;
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

/// At most this many shadow runs at once.
pub(crate) const MAX_SHADOW: usize = 2;
/// Finding text can quote code; keep at most this many characters of it.
const TEXT_CAP: usize = 500;
/// The trial pairs the default review vendor (claude) with itself until a
/// second vendor is available again: a labelled same-vendor run.
const FINDER: &str = crate::vendors::review_runner::DEFAULT_REVIEW_VENDOR.program;
const CHALLENGER: &str = FINDER;
// Allow a finder and challenger the normal 15-minute runner deadline each,
// plus time for preparation and export, while bounding the whole shadow.
const WALL_LIMIT: Duration = Duration::from_secs(35 * 60);
const OUTPUT_LIMIT: u64 = 16 * 1024 * 1024;
const POLL: Duration = Duration::from_millis(100);
#[cfg(test)]
pub(crate) const RESULTS: &str = ".aida/review-shadow/runs.jsonl";

fn parse(body: Option<&str>) -> Result<bool> {
    #[derive(Default, serde::Deserialize)]
    struct Review {
        #[serde(default)]
        shadow_adversarial: bool,
    }
    #[derive(Default, serde::Deserialize)]
    struct Config {
        #[serde(default)]
        review: Review,
    }
    Ok(match body {
        Some(body) => {
            toml::from_str::<Config>(body)
                .context("parsing [review] shadow_adversarial")?
                .review
                .shadow_adversarial
        }
        None => false,
    })
}

/// Shadow runs in flight, counted against the reviewer budget.
pub(crate) struct Budget(AtomicUsize);
static RUNNING: Budget = Budget(AtomicUsize::new(0));

struct Slot(&'static Budget);
impl Drop for Slot {
    fn drop(&mut self) {
        self.0 .0.fetch_sub(1, Ordering::SeqCst);
    }
}

impl Budget {
    /// A slot only from spare capacity: shadows never take a slot a real
    /// review is using, and real admission never waits for a shadow.
    fn acquire(&'static self, real_active: usize, max: usize) -> Option<Slot> {
        let mut n = self.0.load(Ordering::SeqCst);
        loop {
            if n >= MAX_SHADOW || real_active + n >= max {
                return None;
            }
            match self
                .0
                .compare_exchange(n, n + 1, Ordering::SeqCst, Ordering::SeqCst)
            {
                Ok(_) => return Some(Slot(self)),
                Err(now) => n = now,
            }
        }
    }
}

/// Where the shadow launches from: the watcher's own command builder (the
/// S3a runner path, with review env scrubbed) and its `aida` executable.
pub(crate) struct Launch {
    pub root: PathBuf,
    pub command: Command,
    pub pr: u64,
    pub head: String,
}

/// Owns the comparison runs for one watcher. Dropping it first cancels every
/// run, then waits for the cancellation rows to be written.
// trace:STORY-3183 | ai:codex
#[derive(Default)]
pub(crate) struct Runs {
    active: Vec<Run>,
    signals: Option<crate::forwarded_signals::Forwarding>,
}

impl Runs {
    /// Start a shadow when trusted policy enables it and capacity is spare.
    /// Any refusal stays local to the shadow.
    pub(crate) fn launch(&mut self, launch: Launch, real_active: usize, max: u8) {
        match parse(crate::trusted_config::read_trusted_config_toml_local(&launch.root).as_deref())
        {
            Ok(true) => {}
            Ok(false) => return,
            Err(error) => {
                eprintln!("shadow review skipped: {error:#}");
                return;
            }
        }
        if self.signals.is_none() {
            match crate::forwarded_signals::Forwarding::install() {
                Ok(signals) => self.signals = Some(signals),
                Err(error) => {
                    eprintln!("shadow review skipped: cannot supervise terminal signals: {error}");
                    return;
                }
            }
        }
        if let Some(run) = start(&RUNNING, launch, real_active, usize::from(max), WALL_LIMIT) {
            self.active.push(run);
        }
    }

    pub(crate) fn reap(&mut self) {
        if let Some(signal) = self.signals.as_mut().and_then(|signals| signals.take()) {
            self.cancel("cancelled: watcher received a shutdown signal");
            self.signals.take();
            crate::forwarded_signals::reraise(signal);
        }
        self.active.retain(|run| !run.worker.is_finished());
    }

    pub(crate) fn is_active(&self) -> bool {
        !self.active.is_empty()
    }

    pub(crate) fn cancel(&mut self, reason: &'static str) {
        for run in &self.active {
            let _ = run.cancel.send(reason);
        }
        self.join();
    }

    pub(crate) fn join(&mut self) {
        for run in self.active.drain(..) {
            if run.worker.join().is_err() {
                eprintln!("shadow review worker exited unexpectedly");
            }
        }
    }
}

impl Drop for Runs {
    fn drop(&mut self) {
        self.cancel("cancelled: watcher stopped");
    }
}

struct Run {
    cancel: mpsc::Sender<&'static str>,
    worker: JoinHandle<()>,
}

fn start(
    budget: &'static Budget,
    mut launch: Launch,
    real_active: usize,
    max: usize,
    wall_limit: Duration,
) -> Option<Run> {
    let Some(slot) = budget.acquire(real_active, max) else {
        eprintln!(
            "PR #{}: shadow review skipped: no spare reviewer capacity",
            launch.pr
        );
        return None;
    };
    let pr = launch.pr.to_string();
    // Never `--post-comment`: a shadow never writes to the forge.
    launch.command.args([
        "review",
        "prepare",
        "--pr",
        &pr,
        "--run-review",
        "--adversarial",
        "--agent",
        FINDER,
        "--challenger-agent",
        CHALLENGER,
        "--json",
    ]);
    let (cancel, cancellation) = mpsc::channel();
    let worker = std::thread::Builder::new()
        .name(format!("shadow-review-{pr}"))
        .spawn(move || {
            let _slot = slot;
            let row = run(&mut launch, &cancellation, wall_limit);
            if let Err(error) = append(&launch.root, &row) {
                eprintln!(
                    "PR #{}: shadow review row not written: {error:#}",
                    launch.pr
                );
            }
        })
        .map_err(|error| eprintln!("shadow review thread refused: {error}"))
        .ok()?;
    Some(Run { cancel, worker })
}

fn cap(text: &str) -> String {
    text.chars().take(TEXT_CAP).collect()
}

fn run(
    launch: &mut Launch,
    cancellation: &mpsc::Receiver<&'static str>,
    wall_limit: Duration,
) -> serde_json::Value {
    let started = Instant::now();
    let at = chrono::Utc::now().to_rfc3339();
    let output = collect_output(&mut launch.command, cancellation, started + wall_limit);
    let duration_ms = started.elapsed().as_millis() as u64;
    let (code, stdout, error) = match output {
        Ok(out) => {
            let stderr = String::from_utf8_lossy(&out.stderr);
            let last = stderr.lines().rev().find(|l| !l.trim().is_empty());
            let error = (!out.status.success()).then(|| cap(last.unwrap_or("no stderr")));
            (out.status.code(), out.stdout, error)
        }
        Err(e) => (None, Vec::new(), Some(cap(&format!("{e:#}")))),
    };
    let bundle: serde_json::Value = serde_json::from_slice(&stdout).unwrap_or_default();
    let adv = &bundle["adversarial"];
    let challenger = adv["challenger_agent"].as_str().unwrap_or(CHALLENGER);
    let mut findings = Vec::new();
    let mut push = |f: &serde_json::Value, refuted: bool, reason: Option<&str>| {
        let line = f["resolved_span"]["start_line"]
            .as_u64()
            .or_else(|| f["start_line"].as_u64());
        findings.push(serde_json::json!({
            "severity": f["severity"].as_str().map(cap),
            "path": f["path"].as_str().map(cap),
            "line": line,
            "message": f["message"].as_str().map(cap),
            "refuted": refuted,
            "reason": reason.map(cap),
        }));
    };
    let list = |v: &serde_json::Value| v.as_array().cloned().unwrap_or_default();
    for f in list(&bundle["anchored_findings"]) {
        push(&f, false, None);
    }
    for f in list(&adv["unchallenged"]) {
        push(&f, false, Some("unchallenged: challenger unavailable"));
    }
    for r in list(&adv["refuted"]) {
        push(&r["finding"], true, r["reason"].as_str());
    }
    serde_json::json!({
        "at": at,
        "pr": launch.pr,
        "head": launch.head,
        "reviewed_head": bundle["head_ref"].as_str(),
        "finder": FINDER,
        "challenger": challenger,
        "same_vendor": challenger == FINDER,
        "vendor_pair": if challenger == FINDER { "same-vendor" } else { "cross-vendor" },
        "exit_code": code,
        "partial": code == Some(4),
        "duration_ms": duration_ms,
        "error": error,
        "findings": findings,
    })
}

// Use anonymous files so an inherited stdout/stderr handle cannot stall a
// shadow's cancellation or keep a reader thread alive after the run.
fn collect_output(
    command: &mut Command,
    cancellation: &mpsc::Receiver<&'static str>,
    deadline: Instant,
) -> Result<Output> {
    let mut stdout = tempfile::tempfile().context("open shadow stdout")?;
    let mut stderr = tempfile::tempfile().context("open shadow stderr")?;
    let mut child = command
        .stdin(Stdio::null())
        .stdout(stdout.try_clone()?)
        .stderr(stderr.try_clone()?)
        .process_group(0)
        .spawn_retrying_etxtbsy()
        .context("spawn failed")?;
    let pid = child.id();
    let completed = (|| -> Result<()> {
        loop {
            // Keep the child unreaped until after group cleanup so its PID
            // cannot be reassigned before we signal the group.
            // SAFETY: waitid fills the local siginfo and WNOWAIT keeps the child.
            let mut info: libc::siginfo_t = unsafe { std::mem::zeroed() };
            let flags = libc::WEXITED | libc::WNOHANG | libc::WNOWAIT;
            let rc = unsafe { libc::waitid(libc::P_PID, pid as libc::id_t, &mut info, flags) };
            if rc != 0 {
                let error = std::io::Error::last_os_error();
                if error.kind() == std::io::ErrorKind::Interrupted {
                    continue;
                }
                return Err(error).context("wait for shadow review");
            }
            if unsafe { info.si_pid() } != 0 {
                return Ok(());
            }
            anyhow::ensure!(
                stdout.metadata()?.len() <= OUTPUT_LIMIT
                    && stderr.metadata()?.len() <= OUTPUT_LIMIT,
                "shadow review exceeded its output limit"
            );
            let left = deadline.saturating_duration_since(Instant::now());
            anyhow::ensure!(!left.is_zero(), "shadow review exceeded its wall deadline");
            match cancellation.recv_timeout(left.min(POLL)) {
                Ok(reason) => anyhow::bail!("{reason}"),
                Err(mpsc::RecvTimeoutError::Disconnected) => {
                    anyhow::bail!("cancelled: watcher stopped")
                }
                Err(mpsc::RecvTimeoutError::Timeout) => {}
            }
        }
    })();
    if completed.is_err() {
        // The hardened review runner starts its own session. Signal that
        // group and the prepare child's group while the tree is still visible.
        let tree = crate::exit_signal::collect_process_tree(pid);
        crate::forwarded_signals::signal_child_tree(pid, &tree, libc::SIGKILL);
    } else {
        crate::bounded_process::kill_process_group(pid);
    }
    let status = child.wait();
    completed?;
    let read = |file: &mut std::fs::File| -> Result<Vec<u8>> {
        file.rewind()?;
        let mut bytes = Vec::new();
        file.take(OUTPUT_LIMIT + 1).read_to_end(&mut bytes)?;
        anyhow::ensure!(
            bytes.len() as u64 <= OUTPUT_LIMIT,
            "shadow review exceeded its output limit"
        );
        Ok(bytes)
    };
    Ok(Output {
        status: status?,
        stdout: read(&mut stdout)?,
        stderr: read(&mut stderr)?,
    })
}

static APPEND: std::sync::Mutex<()> = std::sync::Mutex::new(());

fn append(root: &Path, row: &serde_json::Value) -> Result<()> {
    use crate::review_watch::Directory;
    use std::io::Write;
    use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
    let runtime = Directory::shared(&root.join(".aida"))?;
    let dir = Directory::open(&runtime.path().join("review-shadow"))?;
    let _guard = APPEND.lock().unwrap_or_else(|p| p.into_inner());
    let mut file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(dir.path().join("runs.jsonl"))?;
    let metadata = file.metadata()?;
    // SAFETY: geteuid reads the process identity.
    let uid = unsafe { libc::geteuid() };
    anyhow::ensure!(
        metadata.is_file()
            && metadata.nlink() == 1
            && metadata.uid() == uid
            && metadata.mode() & 0o777 == 0o600,
        "unsafe shadow results file"
    );
    let mut line = serde_json::to_string(row)?;
    line.push('\n');
    file.write_all(line.as_bytes())?;
    Ok(())
}

#[cfg(test)]
pub(crate) fn enable_fixture(root: &Path) {
    for args in [
        &["init", "-q", "-b", "main"][..],
        &["config", "user.name", "fixture"],
        &["config", "user.email", "fixture@example.invalid"],
    ] {
        assert!(
            crate::test_git::git_command()
                .current_dir(root)
                .args(args)
                .status()
                .unwrap()
                .success(),
            "git {args:?}"
        );
    }
    crate::test_env::write_project_config_fixture(root, "[review]\nshadow_adversarial = true\n");
    for args in [
        &["add", ".aida/config.toml"][..],
        &["commit", "-qm", "enable shadow fixture"],
    ] {
        assert!(
            crate::test_git::git_command()
                .current_dir(root)
                .args(args)
                .status()
                .unwrap()
                .success(),
            "git {args:?}"
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    fn budget() -> &'static Budget {
        Box::leak(Box::new(Budget(AtomicUsize::new(0))))
    }

    fn tree(root: &Path) -> std::collections::BTreeSet<PathBuf> {
        let mut out = std::collections::BTreeSet::new();
        let mut stack = vec![root.to_path_buf()];
        while let Some(dir) = stack.pop() {
            for entry in std::fs::read_dir(&dir).unwrap() {
                let path = entry.unwrap().path();
                if path.is_dir() {
                    stack.push(path.clone());
                }
                out.insert(path.strip_prefix(root).unwrap().to_path_buf());
            }
        }
        out
    }

    /// A stub `aida`: records its arguments, prints a bundle, exits `code`.
    fn stub(dir: &Path, bundle: &str, code: i32) -> PathBuf {
        let path = dir.join("aida-stub");
        let body = format!(
            "#!/bin/sh\necho \"$@\" >>\"{}\"\ncat <<'EOF'\n{bundle}\nEOF\necho 'partial: challenger unavailable' >&2\nexit {code}\n",
            dir.join("args").display()
        );
        std::fs::write(&path, body).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        path
    }

    fn launch(root: &Path, program: &Path, pr: u64) -> Launch {
        let mut command = std::process::Command::new(program);
        command.current_dir(root);
        Launch {
            root: root.to_path_buf(),
            command,
            pr,
            head: "abc123".into(),
        }
    }

    fn rows(root: &Path) -> Vec<serde_json::Value> {
        std::fs::read_to_string(root.join(RESULTS))
            .unwrap()
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect()
    }

    #[test]
    fn story_3183_knob_defaults_off_and_is_bool_only() {
        assert!(!parse(None).unwrap());
        assert!(!parse(Some("[review]\nimplementer_self_review = true")).unwrap());
        assert!(parse(Some("[review]\nshadow_adversarial = true")).unwrap());
        assert!(parse(Some("[review]\nshadow_adversarial = 'yes'")).is_err());
    }

    #[test]
    fn story_3183_knob_off_launches_no_shadow() {
        let project = tempfile::tempdir().unwrap();
        let bin = tempfile::tempdir().unwrap();
        let program = stub(bin.path(), "{}", 0);
        // No trusted config enables it, so nothing is spawned or written.
        let mut runs = Runs::default();
        runs.launch(launch(project.path(), &program, 7), 0, 8);
        assert!(!runs.is_active());
        assert!(!bin.path().join("args").exists());
        assert!(tree(project.path()).is_empty());
    }

    #[test]
    fn story_3183_trusted_knob_launches_shadow_and_writes_only_its_results_row() {
        let project = tempfile::tempdir().unwrap();
        enable_fixture(project.path());
        crate::test_env::write_project_config_fixture(
            project.path(),
            "[review]\nshadow_adversarial = false\n",
        );
        std::fs::create_dir_all(project.path().join(".aida/gate-ledger")).unwrap();
        let before = tree(project.path());
        let bin = tempfile::tempdir().unwrap();
        let long = "x".repeat(900);
        let bundle = serde_json::json!({
            "head_ref": "abc123",
            "inventory": {"files": [{"path": "src/a.rs", "content": "SECRET FILE BODY"}]},
            "anchored_findings": [{"path": "src/a.rs", "severity": "high", "category": "bug",
                "message": long, "existing_code": "SECRET SNIPPET", "resolved_span": {"start_line": 12, "end_line": 13, "match_kind": "exact"}}],
            "adversarial": {"challenger_agent": "claude", "ai_authors": [],
                "refuted": [{"finding": {"path": "src/b.rs", "severity": "low", "category": "style",
                    "message": "nit", "start_line": 3}, "reason": "not reachable"}]}
        });
        let program = stub(bin.path(), &bundle.to_string(), 0);
        let mut runs = Runs::default();
        runs.launch(launch(project.path(), &program, 42), 0, 4);
        runs.join();
        let args = std::fs::read_to_string(bin.path().join("args")).unwrap();
        assert_eq!(
            args.trim(),
            "review prepare --pr 42 --run-review --adversarial --agent claude --challenger-agent claude --json"
        );
        // Nothing outward-facing: no --post-comment, and no verdict command.
        assert!(!args.contains("post-comment") && !args.contains("record"));
        // The only new paths: the results directory and its file. The gate
        // ledger stays empty; no store, hold or receipt file appears.
        let added: Vec<_> = tree(project.path()).difference(&before).cloned().collect();
        assert_eq!(
            added,
            [PathBuf::from(".aida/review-shadow"), PathBuf::from(RESULTS)]
        );
        assert!(std::fs::read_dir(project.path().join(".aida/gate-ledger"))
            .unwrap()
            .next()
            .is_none());
        let mode = std::fs::metadata(project.path().join(RESULTS))
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o600);
        let text = std::fs::read_to_string(project.path().join(RESULTS)).unwrap();
        assert!(!text.contains("SECRET"), "no file contents: {text}");
        let row = &rows(project.path())[0];
        assert_eq!(row["pr"], 42);
        assert_eq!(row["head"], "abc123");
        assert_eq!(row["finder"], "claude");
        assert_eq!(row["challenger"], "claude");
        assert_eq!(row["same_vendor"], true);
        assert_eq!(row["vendor_pair"], "same-vendor");
        assert_eq!(row["exit_code"], 0);
        assert!(row["duration_ms"].is_u64());
        let f = &row["findings"];
        assert_eq!(f[0]["severity"], "high");
        assert_eq!(f[0]["path"], "src/a.rs");
        assert_eq!(f[0]["line"], 12);
        assert_eq!(f[0]["refuted"], false);
        assert_eq!(f[0]["message"].as_str().unwrap().chars().count(), TEXT_CAP);
        assert_eq!(f[1]["line"], 3);
        assert_eq!(f[1]["refuted"], true);
        assert_eq!(f[1]["reason"], "not reachable");
    }

    #[test]
    fn story_3183_failure_and_partial_are_logged_and_ignored() {
        let project = tempfile::tempdir().unwrap();
        let bin = tempfile::tempdir().unwrap();
        let program = stub(bin.path(), "not json", 4);
        let mut runs = Runs::default();
        let budget = budget();
        runs.active.push(
            start(
                budget,
                launch(project.path(), &program, 5),
                0,
                4,
                WALL_LIMIT,
            )
            .unwrap(),
        );
        runs.join();
        let missing = project.path().join("no-such-aida");
        runs.active.push(
            start(
                budget,
                launch(project.path(), &missing, 6),
                0,
                4,
                WALL_LIMIT,
            )
            .unwrap(),
        );
        runs.join();
        let rows = rows(project.path());
        assert_eq!(rows[0]["exit_code"], 4);
        assert_eq!(rows[0]["partial"], true);
        assert_eq!(rows[0]["error"], "partial: challenger unavailable");
        assert_eq!(rows[0]["findings"], serde_json::json!([]));
        assert!(rows[1]["exit_code"].is_null());
        assert!(rows[1]["error"]
            .as_str()
            .unwrap()
            .starts_with("spawn failed"));
    }

    #[test]
    fn story_3183_shadow_wall_deadline_cancels_and_records_failure() {
        let project = tempfile::tempdir().unwrap();
        let mut launch = launch(project.path(), Path::new("/bin/sh"), 9);
        launch.command.args(["-c", "exec sleep 30"]);
        let mut runs = Runs::default();
        runs.active
            .push(start(budget(), launch, 0, 4, Duration::from_millis(50)).unwrap());
        runs.join();
        assert_eq!(
            rows(project.path())[0]["error"],
            "shadow review exceeded its wall deadline"
        );
    }

    #[test]
    fn story_3183_shadow_results_refuse_redirects() {
        let project = tempfile::tempdir().unwrap();
        let results = project.path().join(RESULTS);
        let ledger = project.path().join(".aida/gate-ledger");
        std::fs::create_dir_all(&ledger).unwrap();
        let target = ledger.join("event");
        std::fs::write(&target, "existing ledger content").unwrap();
        std::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o600)).unwrap();
        let dir = results.parent().unwrap();
        let row = serde_json::json!({"pr": 1});
        std::os::unix::fs::symlink(&ledger, dir).unwrap();
        assert!(append(project.path(), &row).is_err());
        assert!(!ledger.join("runs.jsonl").exists());
        std::fs::remove_file(dir).unwrap();
        std::fs::create_dir(dir).unwrap();
        std::os::unix::fs::symlink(&target, &results).unwrap();
        assert!(append(project.path(), &row).is_err());
        std::fs::remove_file(&results).unwrap();
        std::fs::hard_link(&target, &results).unwrap();
        assert!(append(project.path(), &row).is_err());
        assert_eq!(
            std::fs::read_to_string(target).unwrap(),
            "existing ledger content"
        );
    }

    #[test]
    fn story_3183_at_most_two_shadows_and_only_spare_capacity() {
        let budget = budget();
        let a = budget.acquire(0, 8).unwrap();
        let b = budget.acquire(0, 8).unwrap();
        assert!(budget.acquire(0, 8).is_none(), "cap of two");
        drop(a);
        // Real reviews hold 3 of 4 slots and one shadow runs: none spare.
        assert!(budget.acquire(3, 4).is_none());
        assert!(budget.acquire(2, 4).is_some());
        drop(b);
        // Real reviews hold the whole budget: no shadow at all.
        assert!(budget.acquire(4, 4).is_none());
    }
}
