//! Operator emergency merge; protection restoration precedes all success reporting.
// trace:STORY-2732 | ai:codex
use crate::forge::{emergency_land::Client, ForgeKind};
use crate::gate::{
    kernel_deps::{DEPUTY_JOB_ENV, DEPUTY_SHELL_JOB_ENV},
    ledger::{self, ChangeForge, ChangeKey},
    review_verdict::{
        checked_legacy_verdict, disposition_verdict, list_verdict_directory,
        open_verdict_directory, parse_recorded_verdict, read_verdict_body, read_verdict_for_sha,
        same_reviewed_sha, verdict_archive_dir, verdict_path,
    },
};
use crate::merge_hold::HOLD_LABEL;
use anyhow::{bail, ensure, Context, Result};
use serde_json::{json, Value};
use std::io::Write;
use std::path::Path;
use std::time::{Duration, Instant};

#[derive(clap::Args, Debug)]
pub struct EmergencyLandArgs {
    /// Open PR or MR to merge into the default branch.
    pub n: u64,
    /// Maximum added plus deleted lines.
    #[arg(long, default_value_t = 200)]
    pub max_lines: u64,
    /// Permit more than the line limit or ten files.
    #[arg(long)]
    pub allow_large: bool,
    /// Print the plan and precondition verdict without writes.
    #[arg(long)]
    pub dry_run: bool,
    /// Skip the bounded post-merge CI watch.
    #[arg(long)]
    pub no_watch: bool,
}

pub(crate) trait Forge {
    fn api(&mut self, method: &str, endpoint: &str) -> Result<Value>;
    fn live(&mut self, scope: &str, n: u64, budget: Duration) -> Result<Value>;
    fn needs_lift(&self, backup: &Value) -> Result<bool>;
    fn lift(&mut self, scope: &str) -> Result<()>;
    fn restore_protection(&mut self, scope: &str) -> Result<()>;
    fn verify_protection(&mut self, scope: &str, backup: &Value) -> Result<()>;
    fn recovery_command(&self, scope: &str, backup: &Value) -> String;
    fn merge_sha(&mut self, scope: &str, n: u64) -> Result<String>;
    fn merge(&mut self, n: u64, title: &str, head: &str) -> Result<()>;
}

// The shared ship floor includes the operator's script-deputy PTY and its
// existing attribution policy; a piped stdout is not an authority decision.
pub(crate) fn operator_allowed(
    operator_present: bool,
    headless: bool,
    lane: bool,
    role: &str,
) -> bool {
    operator_present && !headless && !lane && !matches!(role, "implementer" | "reviewer")
}

fn preconditions(args: &EmergencyLandArgs, human: bool, pr: &Value, base: &str) -> Result<()> {
    ensure!(human, "emergency-land requires an operator terminal or attributed script-deputy job; lanes, headless and implementer/reviewer sessions are refused");
    ensure!(pr["state"] == "OPEN", "PR must be open");
    ensure!(
        pr["baseRefName"] == base,
        "PR must target the default branch"
    );
    ensure!(
        pr["mergeable"] == "MERGEABLE" && pr["mergeStateStatus"] != "DIRTY",
        "PR mergeability must be known and non-conflicting"
    );
    ensure!(pr["isDraft"] == false, "PR must not be a draft");
    let lines = pr["additions"]
        .as_u64()
        .context("missing additions")?
        .checked_add(pr["deletions"].as_u64().context("missing deletions")?)
        .context("diff size overflow")?;
    let files = pr["changedFiles"].as_u64().context("missing file count")?;
    ensure!(
        args.allow_large || (lines <= args.max_lines && files <= 10),
        "PR too large ({lines} lines, {files} files); inspect it and use --allow-large explicitly"
    );
    ensure!(
        pr["headRefOid"].as_str().is_some_and(|s| !s.is_empty()),
        "missing PR head"
    );
    ensure!(
        pr["title"].as_str().is_some_and(|s| !s.is_empty()),
        "missing PR title"
    );
    Ok(())
}

pub(crate) fn without_urls(mut value: Value) -> Value {
    match &mut value {
        Value::Object(map) => {
            map.retain(|key, _| key != "url" && !key.ends_with("_url"));
            for v in map.values_mut() {
                *v = without_urls(v.take());
            }
        }
        Value::Array(list) => {
            for v in list {
                *v = without_urls(v.take());
            }
        }
        _ => (),
    }
    value
}

struct Restore<'a, F: Forge> {
    forge: &'a mut F,
    endpoint: &'a str,
    backup: &'a Value,
    armed: bool,
}
impl<F: Forge> Restore<'_, F> {
    fn restore(&mut self) -> Result<()> {
        if self.armed {
            self.forge.restore_protection(self.endpoint)?;
            self.armed = false;
        }
        Ok(())
    }
    fn command(&self) -> String {
        self.forge.recovery_command(self.endpoint, self.backup)
    }
}
impl<F: Forge> Drop for Restore<'_, F> {
    fn drop(&mut self) {
        if self.armed {
            // Also runs on unwind. Never replace an in-flight panic with another panic.
            let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| self.restore()));
            if !matches!(result, Ok(Ok(()))) {
                eprintln!("ERROR: protection restore failed; run: {}", self.command());
            }
        }
    }
}

// trace:TASK-4274 | ai:codex
fn local_restriction(root: &Path, change: ChangeKey, head: &str) -> Result<Option<String>> {
    let root = ledger::store_root(root).context("cannot resolve hold and verdict ledger")?;
    let read = |key| {
        ledger::checked::read_change_events(&root, key, &mut Default::default())
            .map_err(|error| anyhow::anyhow!("cannot read hold or verdict ledger: {error}"))
    };
    let events = read(change)?;
    // Local hold placement still uses PR keys on both forges.
    let pr = ChangeKey::pr(change.number);
    let hold_events = if change == pr { None } else { Some(read(pr)?) };
    match std::fs::symlink_metadata(ledger::legacy::hold_marker_path(&root, change.number)) {
        Ok(meta) => ensure!(meta.is_file(), "cannot read non-regular merge-hold marker"),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => (),
        Err(error) => return Err(error).context("cannot read merge-hold marker"),
    }
    let holds = ledger::hold::fold(hold_events.as_deref().unwrap_or(&events));
    if holds.open.is_some()
        || crate::gate::merge_hold_core::read_hold(&root, change.number).is_some()
    {
        return Ok(Some("local merge hold".into()));
    }
    let short: String = head.chars().take(12).collect();
    let refusal = || format!("review refusal at {short}");
    let mut seen = std::collections::HashSet::new();
    let verdicts = ledger::project::change_verdict_events(events, &change.as_key());
    for event in verdicts.into_iter().rev() {
        if !event
            .head
            .as_deref()
            .is_some_and(|sha| same_reviewed_sha(sha, head))
        {
            continue;
        }
        let key = event
            .spec_key
            .map(|key| key.0.to_string())
            .or_else(|| event.spec.as_deref().map(str::to_ascii_uppercase));
        if seen.insert(key) && !disposition_verdict(event.verdict_record().unwrap()).approves() {
            return Ok(Some(refusal()));
        }
    }
    let mut refused = false;
    for key in std::iter::once(change).chain((change != pr).then_some(pr)) {
        refused |= verdict_file_refuses(&root, &key.as_key(), head)
            .context("cannot read local verdict files")?;
    }
    Ok(refused.then(refusal))
}

fn verdict_file_refuses(root: &Path, key: &str, head: &str) -> Result<bool> {
    let current = checked_legacy_verdict(root, key)?;
    if !current
        .and_then(|verdict| verdict.reviewed_sha)
        .is_some_and(|sha| same_reviewed_sha(&sha, head))
    {
        let dir = verdict_archive_dir(&verdict_path(root, key)).context("invalid verdict path")?;
        let anchor = match open_verdict_directory(&dir) {
            Ok(anchor) => anchor,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(false),
            Err(error) => return Err(error.into()),
        };
        let mut found = false;
        for name in list_verdict_directory(&anchor, usize::MAX)? {
            let path = Path::new(&name);
            if path.extension().is_some_and(|ext| ext == "json")
                && path
                    .file_stem()
                    .and_then(|stem| stem.to_str())
                    .is_some_and(|sha| same_reviewed_sha(sha, head))
            {
                parse_recorded_verdict(&read_verdict_body(dir.join(path))?).with_context(|| {
                    format!("invalid archived verdict {}", dir.join(path).display())
                })?;
                found = true;
            }
        }
        if !found {
            return Ok(false);
        }
    }
    let verdict = read_verdict_for_sha(root, key, head).context("local verdict disappeared")?;
    Ok(verdict.reviewed_sha.is_some() && !verdict.kind.approves())
}

fn label_restriction(live: &Value) -> Result<Option<String>> {
    let labels = live["labels"]
        .as_array()
        .context("cannot read forge labels")?;
    for label in labels {
        match label.as_str().or_else(|| label["name"].as_str()) {
            Some(HOLD_LABEL) => return Ok(Some("forge merge-hold label".into())),
            Some(name) if !name.is_empty() => (),
            _ => bail!("incomplete forge label read"),
        }
    }
    Ok(None)
}

struct Admission<'a> {
    root: &'a Path,
    change: ChangeKey,
    reason: Option<String>,
    confirmed: bool,
    deputy: bool,
}

const TERMINAL_HELP: &str = "The operator can type aida pr emergency-land in their own terminal";

enum PinError {
    Unreadable(anyhow::Error),
    Changed(anyhow::Error),
}

impl Admission<'_> {
    fn new(root: &Path, change: ChangeKey, deputy: bool) -> Admission<'_> {
        Admission {
            root,
            change,
            reason: None,
            confirmed: false,
            deputy,
        }
    }

    fn read_evidence(
        &mut self,
        forge: &mut impl Forge,
        scope: &str,
        pr: &Value,
    ) -> Result<(), PinError> {
        let deadline = Instant::now() + Duration::from_secs(30);
        let remaining = || deadline.saturating_duration_since(Instant::now());
        let (root, change) = (self.root.to_owned(), self.change);
        let head = pr["headRefOid"].as_str().unwrap().to_owned();
        // A stalled filesystem read must not stall protection restoration.
        let (send, receive) = std::sync::mpsc::channel();
        let local = (|| -> Result<Option<String>> {
            std::thread::Builder::new()
                .spawn(move || send.send(local_restriction(&root, change, &head)))?;
            receive.recv_timeout(remaining())?
        })()
        .unwrap_or_else(|error| Some(format!("hold or verdict read failed: {error:#}")));
        let live = (|| -> Result<Value> {
            let budget = remaining();
            ensure!(!budget.is_zero(), "30-second read budget exhausted");
            forge
                .live(scope, change.number, budget)
                .context("cannot read live target, head and labels")
        })();
        let labels = match &live {
            Ok(value) => label_restriction(value).unwrap_or_else(|error| Some(error.to_string())),
            Err(error) => Some(format!("{error:#}")),
        };
        self.reason = local.or(labels).or(self.reason.take());
        let live = live.map_err(PinError::Unreadable)?;
        let mut missing = None;
        for (field, name) in [("baseRefName", "target"), ("headRefOid", "head")] {
            match live[field].as_str().filter(|value| !value.is_empty()) {
                Some(_) if live[field] != pr[field] => {
                    return Err(PinError::Changed(anyhow::anyhow!("live {name} changed")));
                }
                None => missing = missing.or(Some(name)),
                Some(_) => (),
            }
        }
        if remaining().is_zero() {
            let error = anyhow::anyhow!("30-second read budget exhausted");
            self.reason.get_or_insert_with(|| error.to_string());
            return Err(PinError::Unreadable(error));
        }
        if let Some(name) = missing {
            return Err(PinError::Unreadable(anyhow::anyhow!(
                "live {name} is unreadable"
            )));
        }
        Ok(())
    }

    fn admit(
        &mut self,
        forge: &mut impl Forge,
        scope: &str,
        pr: &Value,
        dry_run: bool,
        mut reason_output: impl Write,
        confirm: impl FnOnce(Option<&str>) -> Result<String>,
    ) -> Result<()> {
        let pin = match self.read_evidence(forge, scope, pr) {
            Err(PinError::Changed(error)) => return Err(error),
            Err(PinError::Unreadable(error)) => Err(error),
            Ok(()) => Ok(()),
        };
        if let Some(reason) = &self.reason {
            if dry_run {
                println!("Restricted: {reason}");
            } else {
                writeln!(reason_output, "Restricted: {reason}")?;
                confirm(Some("emergency-land"))
                    .with_context(|| format!("{reason}. {TERMINAL_HELP}"))?;
                self.confirmed = true;
            }
        } else {
            pin?;
            println!("Unrestricted: no local hold, forge hold label or current-head refusal.");
        }
        Ok(())
    }
}

/// The finally boundary includes ambiguous policy-write failures and panics, not just merge errors.
fn land<F: Forge>(
    forge: &mut F,
    args: &EmergencyLandArgs,
    pr: &Value,
    endpoint: &str,
    backup: &Value,
    audit: &Path,
    operator: &str,
    admission: &mut Admission,
) -> Result<String> {
    if args.dry_run {
        return Ok(String::new());
    }
    let enabled = forge.needs_lift(backup)?;
    let mut guard = Restore {
        forge,
        endpoint,
        backup,
        armed: enabled,
    };
    let merged = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| -> Result<()> {
        if enabled {
            guard.forge.lift(endpoint)?;
        }
        admission
            .read_evidence(guard.forge, endpoint, pr)
            .map_err(|error| match error {
                PinError::Unreadable(error) | PinError::Changed(error) => error,
            })?;
        if let Some(reason) = &admission.reason {
            ensure!(admission.confirmed, "{reason}. {TERMINAL_HELP}");
        }
        guard.forge.merge(
            args.n,
            pr["title"].as_str().unwrap(),
            pr["headRefOid"].as_str().unwrap(),
        )
    }));
    let restore = guard.restore();
    let verified = guard.forge.verify_protection(endpoint, backup);
    let restoration = restore.and(verified);
    let merge_result = match merged {
        Ok(result) => result,
        Err(_) => Err(anyhow::anyhow!("emergency merge panicked")),
    };
    // Preserve actual merge evidence even after an ambiguous merge response.
    let sha = guard.forge.merge_sha(endpoint, args.n).unwrap_or_default();
    let record = json!({"ts": chrono::Utc::now().to_rfc3339(), "operator": operator,
        "restricted": admission.reason.is_some(), "restriction_reason": admission.reason,
        "caller": if admission.deputy { "deputy" } else { "terminal" },
        "pr": args.n, "head_sha": pr["headRefOid"], "merge_sha": sha,
        "skipped_required_checks": pr["required_checks"],
        "merge_result": merge_result.as_ref().err().map(ToString::to_string),
        "restore_result": restoration.as_ref().err().map(ToString::to_string).unwrap_or_else(|| "verified".into())});
    let audit_result = (|| -> Result<()> {
        let mut file = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(audit)?;
        writeln!(file, "{record}")?;
        file.sync_all()?;
        Ok(())
    })();
    if let Err(error) = restoration {
        bail!(
            "ERROR: protection restoration could not be verified: {error:#}; run: {}",
            guard.command()
        );
    }
    audit_result.context("emergency-land audit write failed")?;
    merge_result?;
    ensure!(
        !sha.is_empty(),
        "merge returned success but squash SHA is unavailable; inspect PR {}",
        args.n
    );
    Ok(sha)
}

// trace:TASK-3788 | ai:codex
pub(crate) fn run(args: &EmergencyLandArgs) -> Result<()> {
    let env = aida_core::exec_context::Environment::capture();
    let role = crate::role::effective_role();
    let human = operator_allowed(
        crate::pr_cmd::ship_interactive_tty(),
        env.var("AIDA_HEADLESS").unwrap_or("") == "1",
        env.var("AIDA_CONTAINMENT_POSTURE").unwrap_or("") == "native",
        &role,
    );
    ensure!(human, "emergency-land requires a human terminal or operator-attributed script deputy; never run directly from a lane, headless process or implementer/reviewer session");
    let root = crate::find_project_root()?;
    ensure!(
        aida_core::seat_clone_detect::seat_clone_root(&root).is_none(),
        "emergency-land is never callable from a lane clone; run from the operator checkout"
    );
    let kind = crate::forge::resolve_forge_kind(&root);
    crate::forge::emergency_land::supported(kind)?;
    let mut forge = Client::new(root.clone(), kind)?;
    let (pr, endpoint, backup, base) = if kind == ForgeKind::GitLab {
        let (pr, endpoint, backup, base) = forge.prepare_gitlab(args.n)?;
        preconditions(args, human, &pr, &base)?;
        (pr, endpoint, backup, base)
    } else {
        let (pr, endpoint, backup) = prepare_github(&mut forge, args, human)?;
        let base = pr["baseRefName"].as_str().unwrap().to_owned();
        (pr, endpoint, backup, base)
    };
    let hold_root = crate::pr_service::pr_ship_hold_root(&root);
    let deputy = [DEPUTY_JOB_ENV, DEPUTY_SHELL_JOB_ENV]
        .into_iter()
        .any(|key| env.get(key).is_some());
    let change_forge = match kind {
        ForgeKind::GitLab => ChangeForge::Mr,
        _ => ChangeForge::Pr,
    };
    let change = ChangeKey {
        forge: change_forge,
        number: args.n,
    };
    let mut admission = Admission::new(&hold_root, change, deputy);
    admission.admit(
        &mut forge,
        &endpoint,
        &pr,
        args.dry_run,
        std::io::stderr(),
        crate::gate::seat_authority::terminal_operator,
    )?;
    println!("Preconditions passed for change {}. Plan: save policy backup; {}; ALWAYS restore and verify; append audit and spec comment; {}.", args.n,
        if kind == ForgeKind::GitLab { "PUT pipeline requirement off only if enabled; GitLab merge API with squash and auto-merge disabled" } else { "DELETE enforce_admins only if enabled; gh pr merge --squash --admin" },
        if args.no_watch { "skip watch" } else { "watch merge-commit CI for up to 30 minutes" });
    if args.dry_run {
        println!("Dry run: no API or local writes.");
        return Ok(());
    }
    let operator = forge.api("GET", "user")?[if kind == ForgeKind::GitLab {
        "username"
    } else {
        "login"
    }]
    .as_str()
    .context("missing operator login")?
    .to_owned();
    let dir = root.join(".aida/emergency-land");
    std::fs::create_dir_all(&dir)?;
    let path = dir.join(format!(
        "{}-PR-{}.protection.json",
        chrono::Utc::now().format("%Y%m%dT%H%M%S%.9fZ"),
        args.n
    ));
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&path)?;
    file.write_all(&serde_json::to_vec_pretty(&backup)?)?;
    file.sync_all()?;
    println!("Protection backup: {}", path.display());
    let mut signals = crate::forwarded_signals::Forwarding::install()?;
    let landed = land(
        &mut forge,
        args,
        &pr,
        &endpoint,
        &backup,
        &dir.join("audit.jsonl"),
        &operator,
        &mut admission,
    );
    let outcome = match &landed {
        Ok(sha) => format!("merged at {sha}; protection restored and verified"),
        Err(error) => format!("failed: {error:#}"),
    };
    let mut comment_failed = false;
    for spec in
        crate::pr_ship::extract_authorship_spec_ids_from_subject(pr["title"].as_str().unwrap())
    {
        let status = std::process::Command::new(crate::resolve_aida_exe())
            .current_dir(&root)
            .args([
                "comment",
                "add",
                &spec,
                &format!(
                    "Operator {operator} emergency-land PR {}: {outcome}. Audit: {}",
                    args.n,
                    dir.join("audit.jsonl").display()
                ),
            ])
            .status();
        if !matches!(status, Ok(status) if status.success()) {
            eprintln!("ERROR: emergency-land spec audit comment failed for {spec}");
            comment_failed = true;
        }
    }
    let sha = landed?;
    ensure!(
        !comment_failed,
        "merged and restored, but spec audit comment failed"
    );
    println!(
        "Merged PR {} at {sha}; protection restored and verified.",
        args.n
    );
    if signals.take().is_some() {
        bail!("interrupted; protection restored; inspect merge {sha}");
    }
    if !args.no_watch {
        watch(&forge, &endpoint, &base, &sha, &mut signals)?;
    }
    Ok(())
}

fn prepare_github(
    forge: &mut Client,
    args: &EmergencyLandArgs,
    human: bool,
) -> Result<(Value, String, Value)> {
    let repo = forge.json(&["repo", "view", "--json", "nameWithOwner,defaultBranchRef"])?;
    let name = repo["nameWithOwner"]
        .as_str()
        .context("missing repository")?;
    let base = repo["defaultBranchRef"]["name"]
        .as_str()
        .context("missing default branch")?;
    let mut pr = forge.json(&["pr", "view", &args.n.to_string(), "--json", "state,baseRefName,mergeable,mergeStateStatus,isDraft,additions,deletions,changedFiles,headRefOid,title"])?;
    preconditions(args, human, &pr, base)?;
    let checks = forge.command(&[
        "pr",
        "checks",
        &args.n.to_string(),
        "--required",
        "--json",
        "name,state",
    ]);
    // `gh pr checks` exits 8 for pending and 1 for failed checks. Use the API
    // protection contexts + head check runs instead of dropping that evidence.
    let endpoint = format!("repos/{name}/branches/{}/protection", encode(base));
    let backup = forge.api("GET", &endpoint)?;
    ensure!(
        backup["enforce_admins"]["enabled"].is_boolean(),
        "missing admin enforcement evidence"
    );
    pr["required_checks"] = match checks {
        Ok(text) => serde_json::from_str(&text)?,
        Err(_) => required_checks(forge, name, &pr, &backup)?,
    };
    Ok((pr, endpoint, backup))
}

pub(crate) fn encode(s: &str) -> String {
    s.bytes()
        .map(|b| {
            if b.is_ascii_alphanumeric() || b"-_.~".contains(&b) {
                (b as char).to_string()
            } else {
                format!("%{b:02X}")
            }
        })
        .collect()
}

fn required_checks(
    forge: &mut impl Forge,
    repo: &str,
    pr: &Value,
    backup: &Value,
) -> Result<Value> {
    let head = pr["headRefOid"].as_str().context("missing head")?;
    let runs = forge.api(
        "GET",
        &format!("repos/{repo}/commits/{head}/check-runs?per_page=100"),
    )?;
    let statuses = forge.api(
        "GET",
        &format!("repos/{repo}/commits/{head}/status?per_page=100"),
    )?;
    let mut rows = Vec::new();
    if let Some(contexts) = backup["required_status_checks"]["contexts"].as_array() {
        for context in contexts {
            let name = context.as_str().context("invalid required check context")?;
            let run = runs["check_runs"]
                .as_array()
                .and_then(|rs| rs.iter().find(|r| r["name"] == name));
            let status = statuses["statuses"]
                .as_array()
                .and_then(|rs| rs.iter().find(|r| r["context"] == name));
            rows.push(json!({"name": name, "state": run.map(|r| json!({"status":r["status"],"conclusion":r["conclusion"]})).or_else(|| status.map(|r| r["state"].clone())).unwrap_or(json!("unknown"))}));
        }
    }
    Ok(json!(rows))
}

// trace:TASK-3788 | ai:codex
pub(crate) fn gitlab_revert_command(commit: &Value, sha: &str) -> Result<String> {
    ensure!(commit["id"] == sha, "commit does not match merge SHA");
    let parents = commit["parent_ids"]
        .as_array()
        .context("missing commit parents")?;
    ensure!(
        !parents.is_empty()
            && parents
                .iter()
                .all(|p| p.as_str().is_some_and(|s| !s.is_empty())),
        "invalid commit parents"
    );
    Ok(format!(
        "git revert {}{sha}",
        if parents.len() > 1 { "-m 1 " } else { "" }
    ))
}

fn watch(
    forge: &Client,
    scope: &str,
    base: &str,
    sha: &str,
    signals: &mut crate::forwarded_signals::Forwarding,
) -> Result<()> {
    let deadline = Instant::now() + Duration::from_secs(30 * 60);
    loop {
        if signals.take().is_some() {
            bail!("CI watch interrupted; protection already restored");
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        ensure!(
            !remaining.is_zero(),
            "CI watch timed out after 30 minutes; inspect merge {sha}"
        );
        let runs: Value = if forge.kind == ForgeKind::GitLab {
            // glab ci status is branch-scoped. Query pipelines by exact merge SHA
            // so a newer default-branch pipeline cannot substitute its evidence.
            let rows: Value = serde_json::from_str(&forge.command_with_budget(
                &[
                    "api",
                    "-X",
                    "GET",
                    &format!(
                        "{scope}/pipelines?sha={}&ref={}&per_page=100",
                        encode(sha),
                        encode(base)
                    ),
                ],
                remaining,
            )?)?;
            gitlab_ci_runs(&rows, sha)?
        } else {
            serde_json::from_str(&forge.command_with_budget(
                &[
                    "run",
                    "list",
                    "--commit",
                    sha,
                    "--limit",
                    "100",
                    "--json",
                    "status,conclusion",
                ],
                remaining,
            )?)?
        };
        let runs = runs.as_array().context("invalid CI run list")?;
        let state = classify_ci_runs(runs);
        if state == CiState::Red {
            let revert = forge.revert_command(scope, sha)
                .context("Post-merge CI is red; cannot determine revert topology; inspect the merge commit parents")?;
            bail!("Post-merge CI is red. Revert through a new PR: git fetch origin && git switch -c revert-emergency-{} origin/HEAD && {} && git push -u origin HEAD && {}; then aida pr emergency-land <REVERT-PR>. No automatic revert was made.", &sha[..sha.len().min(12)], revert, if forge.kind == ForgeKind::GitLab { "glab mr create --fill" } else { "gh pr create --fill" });
        }
        if state == CiState::Green {
            println!("Merge-commit CI completed successfully.");
            return Ok(());
        }
        if Instant::now() >= deadline {
            bail!("CI watch timed out after 30 minutes; inspect merge {sha}");
        }
        println!(
            "Watching merge {sha}: {} CI runs, waiting (30-minute bound).",
            runs.len()
        );
        std::thread::sleep(
            Duration::from_secs(10).min(deadline.saturating_duration_since(Instant::now())),
        );
    }
}

// trace:TASK-3788 | ai:codex
fn gitlab_ci_runs(rows: &Value, sha: &str) -> Result<Value> {
    let mut runs = Vec::new();
    for row in rows.as_array().context("invalid GitLab pipeline list")? {
        ensure!(row["sha"] == sha, "pipeline does not match merge commit");
        let status = row["status"].as_str().context("missing pipeline status")?;
        let (state, conclusion) = match status {
            "success" => ("completed", "success"),
            "failed" | "canceled" | "skipped" | "manual" => ("completed", "failure"),
            "created"
            | "waiting_for_resource"
            | "preparing"
            | "pending"
            | "running"
            | "scheduled" => ("in_progress", ""),
            _ => bail!("unknown GitLab pipeline status: {status}"),
        };
        runs.push(json!({"status":state, "conclusion":conclusion}));
    }
    Ok(json!(runs))
}

#[derive(Debug, PartialEq, Eq)]
enum CiState {
    Red,
    Green,
    Pending,
}

// Only an explicit success-like conclusion counts as green. A completed run
// with any other conclusion (startup_failure, stale, unknown, null) is red, so
// the skill never reports success without the revert guidance.
// trace:STORY-2732 | ai:claude
fn classify_ci_runs(runs: &[Value]) -> CiState {
    let completed = |r: &&Value| r["status"] == "completed";
    let ok = |r: &&Value| {
        matches!(
            r["conclusion"].as_str(),
            Some("success" | "skipped" | "neutral")
        )
    };
    if runs.iter().filter(completed).any(|r| !ok(&r)) {
        CiState::Red
    } else if !runs.is_empty() && runs.iter().all(|r| completed(&r)) {
        CiState::Green
    } else {
        CiState::Pending
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    // trace:STORY-2732 | ai:claude
    #[test]
    fn pr_emergency_land_ci_watch_classifies_conclusions() {
        let run = |status: &str, conclusion: Value| serde_json::json!({"status": status, "conclusion": conclusion});
        let done = |c: &str| run("completed", Value::from(c));
        assert_eq!(classify_ci_runs(&[]), CiState::Pending);
        assert_eq!(
            classify_ci_runs(&[done("success"), done("skipped"), done("neutral")]),
            CiState::Green
        );
        assert_eq!(
            classify_ci_runs(&[done("success"), run("in_progress", Value::Null)]),
            CiState::Pending
        );
        for bad in [
            "failure",
            "timed_out",
            "cancelled",
            "action_required",
            "startup_failure",
            "stale",
            "something_new",
        ] {
            assert_eq!(
                classify_ci_runs(&[done("success"), done(bad)]),
                CiState::Red,
                "{bad}"
            );
        }
        assert_eq!(
            classify_ci_runs(&[run("completed", Value::Null)]),
            CiState::Red
        );
        assert_eq!(
            classify_ci_runs(&[run("completed", Value::Null), run("queued", Value::Null)]),
            CiState::Red
        );
    }
    // Exercise the production GitLab adapter through a fake command boundary.
    // trace:TASK-3788 | ai:codex
    #[derive(Default)]
    struct GitLabState {
        calls: Vec<Vec<String>>,
        enabled: bool,
        nullable_skipped: bool,
        armed_pipeline: Option<&'static str>,
        merged: bool,
        fail_merge: bool,
        panic_merge: bool,
        fail_lift: bool,
        fail_restore: bool,
        mismatch: bool,
        fail_verify: bool,
    }
    fn gitlab_fake(state: GitLabState) -> (Client, std::rc::Rc<std::cell::RefCell<GitLabState>>) {
        let state = std::rc::Rc::new(std::cell::RefCell::new(state));
        let shared = state.clone();
        let client = Client::fake(ForgeKind::GitLab, move |args| {
            let mut s = shared.borrow_mut();
            s.calls.push(args.iter().map(|s| s.to_string()).collect());
            let value = match args {
                ["api", "-X", "PUT", "projects/group%2Frepo", "-f", field] => {
                    if *field == "only_allow_merge_if_pipeline_succeeds=false" {
                        s.enabled = false;
                        ensure!(!s.fail_lift, "lost PUT response");
                    } else {
                        assert_eq!(*field, "only_allow_merge_if_pipeline_succeeds=true");
                        ensure!(!s.fail_restore, "restore failed");
                        s.enabled = true;
                    }
                    Value::Null
                }
                ["api", "-X", "GET", "projects/:id"] => {
                    json!({"id":42, "path_with_namespace":"group/repo", "default_branch":"main",
                        "only_allow_merge_if_pipeline_succeeds":s.enabled,
                        "allow_merge_on_skipped_pipeline":if s.nullable_skipped { Value::Null } else { json!(false) },
                        "only_allow_merge_if_all_discussions_are_resolved":true})
                }
                ["api", "-X", "GET", "projects/group%2Frepo/merge_requests/7/changes"] => {
                    json!({"sha":"head", "changes_count":"1", "overflow":false,
                        "changes":[{"diff":"@@ -1 +1 @@\n-old\n+new\n"}]})
                }
                ["api", "-X", "GET", "projects/group%2Frepo"] => {
                    ensure!(!s.fail_verify, "verify unavailable");
                    json!({"only_allow_merge_if_pipeline_succeeds":s.enabled,
                        "allow_merge_on_skipped_pipeline":if s.nullable_skipped { Value::Null } else { json!(false) },
                        "only_allow_merge_if_all_discussions_are_resolved":!s.mismatch})
                }
                ["api", "-X", "GET", "projects/group%2Frepo/merge_requests/7"] => {
                    json!({"state":if s.merged { "merged" } else { "opened" },
                        "merge_commit_sha":if s.merged { json!("merge123") } else { Value::Null },
                        "squash_commit_sha":if s.merged { json!("squash123") } else { Value::Null },
                        "merge_when_pipeline_succeeds":s.armed_pipeline.is_some(),
                        "head_pipeline":{"status":s.armed_pipeline},
                        "target_project_id":42,"target_branch":"main","changes_count":"1","labels":[],
                        "detailed_merge_status":if s.armed_pipeline == Some("running") { "ci_still_running" } else { "ci_must_pass" },
                        "has_conflicts":false,"draft":false,"sha":"head","diff_refs":{"head_sha":"head"},
                        "title":pr()["title"]})
                }
                ["api", "-X", "PUT", "projects/:id/merge_requests/7/merge", "-f", "squash=true", "-f", "auto_merge=false", "-f", "merge_when_pipeline_succeeds=false", "-f", "sha=head", "-f", message] =>
                {
                    assert_eq!(
                        *message,
                        format!("squash_commit_message={}", pr()["title"].as_str().unwrap())
                    );
                    assert!(
                        !s.enabled,
                        "pipeline-success policy must be off during merge"
                    );
                    assert!(!s.panic_merge, "merge panic");
                    ensure!(!s.fail_merge, "GitLab: approval required");
                    s.merged = true;
                    s.armed_pipeline = None;
                    Value::Null
                }
                _ => panic!("unexpected glab command: {args:?}"),
            };
            Ok(value.to_string())
        });
        (client, state)
    }
    fn gitlab_exercise(
        state: GitLabState,
        args: &EmergencyLandArgs,
        human: bool,
        pr: &Value,
    ) -> (Result<String>, std::rc::Rc<std::cell::RefCell<GitLabState>>) {
        let backup = json!({"only_allow_merge_if_pipeline_succeeds":state.enabled,
            "allow_merge_on_skipped_pipeline":if state.nullable_skipped { Value::Null } else { json!(false) },
            "only_allow_merge_if_all_discussions_are_resolved":true});
        let armed = state.armed_pipeline.is_some();
        let (mut client, shared) = gitlab_fake(state);
        // Already-armed cases go through the actual adapter preparation too,
        // with the server reporting an opened MR behind running or failed CI.
        let prepared;
        let pr = if armed {
            let (change, scope, saved, base) = client.prepare_gitlab(args.n).unwrap();
            assert_eq!(scope, "projects/group%2Frepo");
            assert_eq!(saved, backup);
            assert_eq!(base, "main");
            prepared = change;
            &prepared
        } else {
            pr
        };
        let dir = tempfile::tempdir().unwrap();
        let result = preconditions(args, human, pr, "main").and_then(|()| {
            land(
                &mut client,
                args,
                pr,
                "projects/group%2Frepo",
                &backup,
                &dir.path().join("audit.jsonl"),
                "operator",
                &mut Admission::new(dir.path(), ChangeKey::parse("MR-7").unwrap(), false),
            )
        });
        if !shared.borrow().calls.is_empty() {
            let audit: Value = serde_json::from_str(
                std::fs::read_to_string(dir.path().join("audit.jsonl"))
                    .unwrap()
                    .trim(),
            )
            .unwrap();
            assert_eq!(
                audit["merge_sha"],
                if shared.borrow().merged {
                    "merge123"
                } else {
                    ""
                }
            );
            assert_eq!(audit["skipped_required_checks"], pr["required_checks"]);
        } else {
            assert!(!dir.path().join("audit.jsonl").exists());
        }
        (result, shared)
    }
    #[test]
    fn pr_emergency_land_gitlab_happy_and_already_off() {
        for enabled in [true, false] {
            let (result, state) = gitlab_exercise(
                GitLabState {
                    enabled,
                    ..Default::default()
                },
                &args(),
                true,
                &pr(),
            );
            assert_eq!(result.unwrap(), "merge123");
            let state = state.borrow();
            assert_eq!(state.enabled, enabled);
            let writes: Vec<_> = state
                .calls
                .iter()
                .filter(|c| c.get(2).is_some_and(|a| a == "PUT") && c[3] == "projects/group%2Frepo")
                .collect();
            assert_eq!(writes.len(), if enabled { 2 } else { 0 });
            if enabled {
                assert_eq!(
                    state.calls[0][5],
                    "only_allow_merge_if_pipeline_succeeds=false"
                );
                assert_eq!(
                    state.calls[3][5],
                    "only_allow_merge_if_pipeline_succeeds=true"
                );
            }
        }
    }
    // trace:TASK-3788 | ai:codex
    #[test]
    fn pr_emergency_land_gitlab_nullable_policy_and_armed_pipeline() {
        for enabled in [true, false] {
            for pipeline in ["running", "failed"] {
                for fail_merge in [false, true] {
                    let (result, shared) = gitlab_exercise(
                        GitLabState {
                            enabled,
                            nullable_skipped: true,
                            armed_pipeline: Some(pipeline),
                            fail_merge,
                            ..Default::default()
                        },
                        &args(),
                        true,
                        &pr(),
                    );
                    assert_eq!(result.is_ok(), !fail_merge);
                    let state = shared.borrow();
                    assert_eq!(state.enabled, enabled);
                    assert_eq!(
                        state.armed_pipeline,
                        if fail_merge { Some(pipeline) } else { None }
                    );
                    let writes: Vec<_> = state
                        .calls
                        .iter()
                        .filter(|c| c[2] == "PUT" && c[3] == "projects/group%2Frepo")
                        .collect();
                    assert_eq!(writes.len(), if enabled { 2 } else { 0 });
                    assert!(state.calls.iter().any(|c| c[3].ends_with("/merge")));
                }
            }
        }
    }

    #[test]
    fn pr_emergency_land_gitlab_policy_rejects_missing_invalid_and_changed_null() {
        use crate::forge::emergency_land::policy;
        let valid = json!({"only_allow_merge_if_pipeline_succeeds":false,
            "allow_merge_on_skipped_pipeline":null,
            "only_allow_merge_if_all_discussions_are_resolved":true});
        assert_eq!(policy(&valid).unwrap(), valid);
        for field in valid.as_object().unwrap().keys() {
            let mut missing = valid.clone();
            missing.as_object_mut().unwrap().remove(field);
            assert!(policy(&missing).is_err());
            for value in [json!("false"), json!(0), json!([])] {
                let mut invalid = valid.clone();
                invalid[field] = value;
                assert!(policy(&invalid).is_err());
            }
            if field != "allow_merge_on_skipped_pipeline" {
                let mut invalid = valid.clone();
                invalid[field] = Value::Null;
                assert!(policy(&invalid).is_err());
            }
        }
        let (mut client, _) = gitlab_fake(GitLabState::default());
        assert!(client
            .verify_protection("projects/group%2Frepo", &valid)
            .is_err());
    }

    #[test]
    fn pr_emergency_land_gitlab_revert_uses_actual_commit_parents() {
        for (parents, expected) in [
            (json!(["base", "squash"]), "git revert -m 1 abc123"),
            (json!(["base"]), "git revert abc123"),
        ] {
            let client = Client::fake(ForgeKind::GitLab, move |args| {
                assert_eq!(
                    args,
                    [
                        "api",
                        "-X",
                        "GET",
                        "projects/group%2Frepo/repository/commits/abc123"
                    ]
                );
                Ok(json!({"id":"abc123", "parent_ids":parents}).to_string())
            });
            assert_eq!(
                client
                    .revert_command("projects/group%2Frepo", "abc123")
                    .unwrap(),
                expected
            );
        }
        for commit in [
            json!({"id":"abc123"}),
            json!({"id":"other", "parent_ids":["base"]}),
            json!({"id":"abc123", "parent_ids":[]}),
            json!({"id":"abc123", "parent_ids":[null]}),
        ] {
            assert!(gitlab_revert_command(&commit, "abc123").is_err());
        }
    }

    #[test]
    fn pr_emergency_land_gitlab_merge_failure_panic_and_ambiguous_lift_restore() {
        for mode in 0..3 {
            let (result, state) = gitlab_exercise(
                GitLabState {
                    enabled: true,
                    fail_merge: mode == 0,
                    panic_merge: mode == 1,
                    fail_lift: mode == 2,
                    ..Default::default()
                },
                &args(),
                true,
                &pr(),
            );
            assert!(result.is_err());
            if mode == 0 {
                assert!(result
                    .unwrap_err()
                    .to_string()
                    .contains("approval required"));
            }
            let state = state.borrow();
            assert!(state.enabled);
            assert!(state.calls.iter().any(|c| c
                .last()
                .is_some_and(|s| s == "only_allow_merge_if_pipeline_succeeds=true")));
            if mode == 2 {
                assert!(!state.calls.iter().any(|c| c[3].ends_with("/merge")));
            }
        }
    }
    #[test]
    fn pr_emergency_land_gitlab_restore_and_verify_failures_show_recovery() {
        for mode in 0..3 {
            let (result, _) = gitlab_exercise(
                GitLabState {
                    enabled: true,
                    fail_restore: mode == 0,
                    mismatch: mode == 1,
                    fail_verify: mode == 2,
                    ..Default::default()
                },
                &args(),
                true,
                &pr(),
            );
            assert!(result.unwrap_err().to_string().contains(
                "glab api -X PUT projects/group%2Frepo -f only_allow_merge_if_pipeline_succeeds=true"));
        }
    }
    #[test]
    fn pr_emergency_land_gitlab_disabled_mismatch_recovery_preserves_original_setting() {
        let (result, state) = gitlab_exercise(
            GitLabState {
                mismatch: true,
                ..Default::default()
            },
            &args(),
            true,
            &pr(),
        );
        assert!(result.unwrap_err().to_string().contains(
            "glab api -X PUT projects/group%2Frepo -f only_allow_merge_if_pipeline_succeeds=false"
        ));
        assert!(!state
            .borrow()
            .calls
            .iter()
            .any(|c| c.get(2).is_some_and(|s| s == "PUT") && c[3] == "projects/group%2Frepo"));
    }
    #[test]
    fn pr_emergency_land_gitlab_refusals_and_dry_run_make_no_calls() {
        let mut cases = vec![(false, pr())];
        for (field, value) in [
            ("state", json!("CLOSED")),
            ("baseRefName", json!("other")),
            ("mergeable", json!("UNKNOWN")),
            ("isDraft", json!(true)),
            ("additions", json!(201)),
            ("changedFiles", json!(11)),
        ] {
            let mut p = pr();
            p[field] = value;
            cases.push((true, p));
        }
        for (human, p) in cases {
            let (result, state) = gitlab_exercise(GitLabState::default(), &args(), human, &p);
            assert!(result.is_err());
            assert!(state.borrow().calls.is_empty());
        }
        let mut a = args();
        a.dry_run = true;
        let (result, state) = gitlab_exercise(
            GitLabState {
                enabled: true,
                ..Default::default()
            },
            &a,
            true,
            &pr(),
        );
        assert!(result.is_ok());
        assert!(state.borrow().calls.is_empty());
        assert!(crate::forge::emergency_land::supported(ForgeKind::None)
            .unwrap_err()
            .to_string()
            .contains("no forge-side protection to lift; push the fix normally"));
    }
    #[test]
    fn pr_emergency_land_gitlab_normalization_and_ci_are_fail_closed() {
        use crate::forge::emergency_land::{gitlab_change, policy};
        let mr = json!({"overflow":false,"changes_count":"1",
            "changes":[{"diff":"@@ -1 +1 @@\n-old\n+new\n"}],
            "state":"opened","target_branch":"main","detailed_merge_status":"ci_must_pass",
            "has_conflicts":false,"draft":false,"sha":"head","diff_refs":{"head_sha":"head"},"title":"fix","head_pipeline":{"status":"running"}});
        // The full preparation uses only read APIs, encodes nested project paths
        // and retains only the three policy fields.
        for enabled in [true, false] {
            for skipped in [json!(false), Value::Null] {
                let expected_skipped = skipped.clone();
                let observed = mr.clone();
                let mut client = Client::fake(ForgeKind::GitLab, move |args| {
                    Ok(match args {
                ["api", "-X", "GET", "projects/:id"] => json!({
                    "id":42, "path_with_namespace":"group/sub/repo", "default_branch":"main",
                    "only_allow_merge_if_pipeline_succeeds":enabled,
                    "allow_merge_on_skipped_pipeline":skipped,
                    "only_allow_merge_if_all_discussions_are_resolved":true, "unrelated":"ignored"}),
                ["api", "-X", "GET", "projects/group%2Fsub%2Frepo/merge_requests/7"]
                | ["api", "-X", "GET", "projects/group%2Fsub%2Frepo/merge_requests/7/changes"] => {
                    let mut response = observed.clone(); response["target_project_id"] = json!(42); response
                }
                _ => panic!("unexpected preparation command: {args:?}"),
            }.to_string())
                });
                let (prepared, scope, backup, base) = client.prepare_gitlab(7).unwrap();
                assert_eq!(scope, "projects/group%2Fsub%2Frepo");
                assert_eq!(base, "main");
                assert_eq!(backup.as_object().unwrap().len(), 3);
                assert_eq!(prepared, gitlab_change(&mr).unwrap());
                assert_eq!(backup["allow_merge_on_skipped_pipeline"], expected_skipped);
                assert_eq!(client.needs_lift(&backup).unwrap(), enabled);
            }
        }
        let normalized = gitlab_change(&mr).unwrap();
        preconditions(&args(), true, &normalized, "main").unwrap();
        assert_eq!(normalized["additions"], 1);
        assert_eq!(normalized["deletions"], 1);
        for (key, value) in [
            ("overflow", json!(true)),
            ("overflow", Value::Null),
            ("changes_count", json!("1000+")),
            ("changes_count", json!("2")),
        ] {
            let mut bad = mr.clone();
            bad[key] = value;
            assert!(gitlab_change(&bad).is_err());
        }
        for (key, value) in [
            ("has_conflicts", json!(true)),
            ("detailed_merge_status", json!("checking")),
            ("detailed_merge_status", json!("future_state")),
        ] {
            let mut bad = mr.clone();
            bad[key] = value;
            assert!(preconditions(&args(), true, &gitlab_change(&bad).unwrap(), "main").is_err());
        }
        let mut stale = mr.clone();
        stale["diff_refs"]["head_sha"] = json!("old");
        assert!(gitlab_change(&stale).is_err());
        assert!(policy(&json!({"only_allow_merge_if_pipeline_succeeds":true})).is_err());
        assert_eq!(
            classify_ci_runs(
                gitlab_ci_runs(&json!([]), "abc123")
                    .unwrap()
                    .as_array()
                    .unwrap()
            ),
            CiState::Pending
        );
        for (status, expected) in [
            ("success", CiState::Green),
            ("running", CiState::Pending),
            ("failed", CiState::Red),
            ("canceled", CiState::Red),
            ("manual", CiState::Red),
        ] {
            let runs =
                gitlab_ci_runs(&json!([{"sha":"abc123","status":status}]), "abc123").unwrap();
            assert_eq!(classify_ci_runs(runs.as_array().unwrap()), expected);
        }
        assert!(gitlab_ci_runs(&json!([{"sha":"other","status":"success"}]), "abc123").is_err());
        assert!(gitlab_ci_runs(&json!([{"sha":"abc123","status":"future"}]), "abc123").is_err());
    }

    #[derive(Default)]
    struct Fake {
        calls: Vec<String>,
        enabled: bool,
        fail_merge: bool,
        fail_restore: bool,
        mismatch: bool,
        panic_merge: bool,
        fail_lift: bool,
        live: Option<Value>,
        late_field: Option<&'static str>,
        late_hold: Option<std::path::PathBuf>,
    }
    impl Forge for Fake {
        fn api(&mut self, method: &str, endpoint: &str) -> Result<Value> {
            self.calls.push(format!("{method} {endpoint}"));
            if endpoint.ends_with("/pulls/7") {
                return Ok(json!({"merged":true,"merge_commit_sha":"abc123"}));
            }
            match method {
                "DELETE" => {
                    self.enabled = false;
                    ensure!(!self.fail_lift, "lost lift response");
                }
                "POST" => {
                    ensure!(!self.fail_restore, "restore failed");
                    self.enabled = true;
                }
                _ => (),
            }
            Ok(
                json!({"enforce_admins":{"enabled":self.enabled}, "extra":self.mismatch, "url":"different"}),
            )
        }
        fn live(&mut self, _: &str, _: u64, budget: Duration) -> Result<Value> {
            assert!(!budget.is_zero() && budget <= Duration::from_secs(30));
            let mut live = self.live.clone().unwrap_or_else(pr);
            ensure!(!live.is_null(), "forge label read failed");
            if let Some(field) = self.late_field.filter(|_| !self.calls.is_empty()) {
                live[field] = json!("other");
            }
            Ok(live)
        }
        fn needs_lift(&self, backup: &Value) -> Result<bool> {
            backup["enforce_admins"]["enabled"]
                .as_bool()
                .context("missing enabled")
        }
        fn lift(&mut self, scope: &str) -> Result<()> {
            if let Some(path) = &self.late_hold {
                std::fs::write(path, "new hold")?;
            }
            self.api("DELETE", &format!("{scope}/enforce_admins"))?;
            Ok(())
        }
        fn restore_protection(&mut self, scope: &str) -> Result<()> {
            self.api("POST", &format!("{scope}/enforce_admins"))?;
            Ok(())
        }
        fn verify_protection(&mut self, scope: &str, backup: &Value) -> Result<()> {
            let after = self.api("GET", scope)?;
            ensure!(
                without_urls(after) == without_urls(backup.clone()),
                "protection differs from backup"
            );
            Ok(())
        }
        fn recovery_command(&self, scope: &str, _: &Value) -> String {
            format!("gh api -X POST {scope}/enforce_admins")
        }
        fn merge_sha(&mut self, _: &str, n: u64) -> Result<String> {
            Ok(
                self.api("GET", &format!("repos/o/r/pulls/{n}"))?["merge_commit_sha"]
                    .as_str()
                    .unwrap_or("")
                    .to_owned(),
            )
        }
        fn merge(&mut self, _: u64, _: &str, _: &str) -> Result<()> {
            self.calls.push("MERGE".into());
            assert!(!self.panic_merge, "merge panic");
            ensure!(!self.fail_merge, "merge failed");
            Ok(())
        }
    }
    fn args() -> EmergencyLandArgs {
        EmergencyLandArgs {
            n: 7,
            max_lines: 200,
            allow_large: false,
            dry_run: false,
            no_watch: true,
        }
    }
    fn pr() -> Value {
        json!({"state":"OPEN","baseRefName":"main","mergeable":"MERGEABLE","mergeStateStatus":"CLEAN","isDraft":false,"additions":1,"deletions":1,"changedFiles":1,"headRefOid":"head","labels":[],"title":"fix (STORY-2732)","required_checks":[{"name":"build","state":"pending"}]})
    }
    fn exercise(
        fake: &mut Fake,
        args: &EmergencyLandArgs,
        human: bool,
        pr: &Value,
    ) -> Result<String> {
        preconditions(args, human, pr, "main")?;
        let dir = tempfile::tempdir()?;
        let backup =
            json!({"enforce_admins":{"enabled":fake.enabled},"extra":false,"url":"original"});
        let result = land(
            fake,
            args,
            pr,
            "repos/o/r/branches/main/protection",
            &backup,
            &dir.path().join("audit.jsonl"),
            "operator",
            &mut Admission::new(dir.path(), ChangeKey::pr(7), false),
        );
        if args.dry_run {
            assert!(!dir.path().join("audit.jsonl").exists());
            return result;
        }
        let audit: Value =
            serde_json::from_str(std::fs::read_to_string(dir.path().join("audit.jsonl"))?.trim())?;
        assert_eq!(audit["skipped_required_checks"], pr["required_checks"]);
        result
    }
    #[test]
    fn pr_emergency_land_restrictions_before_and_after_lift() {
        const HEAD: &str = "a123456789012345678901234567890123456789";
        const OTHER: &str = "b123456789012345678901234567890123456789";
        for (case, refusal) in [
            ("ordinary", ""),
            ("marker", "local merge hold"),
            ("label", "forge merge-hold label"),
            ("pending", "review refusal at a12345678901"),
            ("short", "review refusal at a12345678901"),
            ("older", ""),
            ("approved", ""),
            ("damaged", "cannot read hold or verdict ledger"),
            ("failed read", "forge label read failed"),
            ("terminal", ""),
            ("late hold", "local merge hold"),
            ("late target", "live target changed"),
            ("late head", "live head changed"),
            ("current file", "review refusal"),
            ("archive", "review refusal"),
            ("damaged current file", "cannot read local verdict files"),
            ("damaged archive", "cannot read local verdict files"),
            ("other archive", ""),
            ("shadowed archive", ""),
            ("file superseded", ""),
            ("ledger refusal", "review refusal"),
            ("MR file", "review refusal"),
            ("GitLab PR file", "review refusal"),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let root = dir.path();
            let marker = ledger::legacy::hold_marker_path(root, 7);
            std::fs::create_dir_all(marker.parent().unwrap()).unwrap();
            let ledger = ledger::ledger_dir(root);
            std::fs::create_dir_all(&ledger).unwrap();
            ledger::bindings::bootstrap(root).unwrap();
            let verdict = |seq, head, kind, pending| {
                json!({
                    "v":1, "seq":seq, "at":"2026-12-08T02:00:00Z", "change":"PR-7", "kind":"verdict",
                    "head":head, "record":{"verdict":kind,"sweep_pending":pending,
                        "reviewed_sha":head,"recorded_at":"2026-12-08T02:00:00Z"}
                })
            };
            let mut fake = Fake {
                enabled: true,
                ..Default::default()
            };
            let (a, mut p) = (args(), pr());
            p["headRefOid"] = json!(HEAD);
            let mut live = p.clone();
            let change = match case {
                "MR file" | "GitLab PR file" => ChangeKey::parse("MR-7").unwrap(),
                _ => ChangeKey::pr(7),
            };
            let current = verdict_path(root, if case == "MR file" { "MR-7" } else { "PR-7" });
            let write = |path: &Path, body: &str| {
                std::fs::create_dir_all(path.parent().unwrap()).unwrap();
                std::fs::write(path, body).unwrap();
            };
            let file = |kind| {
                json!({"verdict":kind,"reviewed_sha":HEAD,
                "recorded_at":if case == "ledger refusal" { "2026-12-08T03:00:00Z" } else { "2026-12-08T01:00:00Z" }
            }).to_string()
            };
            let archive = current.with_extension("").join(format!(
                "{}.json",
                if case == "other archive" {
                    OTHER
                } else {
                    &HEAD[..7]
                }
            ));
            match case {
                "marker" | "terminal" => std::fs::write(&marker, "manual hold").unwrap(),
                "label" => live["labels"] = json!([{"name":HOLD_LABEL}]),
                "failed read" => live = Value::Null,
                "late hold" => fake.late_hold = Some(marker),
                "late target" => fake.late_field = Some("baseRefName"),
                "late head" => fake.late_field = Some("headRefOid"),
                "damaged" => std::fs::write(ledger.join("PR-7.jsonl"), "{\n").unwrap(),
                "pending" | "short" | "older" | "approved" | "file superseded"
                | "ledger refusal" => {
                    let head = match case {
                        "older" => OTHER,
                        "short" => &HEAD[..7],
                        _ => HEAD,
                    };
                    let first = verdict(1, head, "request-changes", case == "pending");
                    let mut body = format!("{first}\n");
                    if case == "approved" {
                        body.push_str(&format!("{}\n", verdict(2, head, "approved", false)));
                    }
                    if case == "file superseded" {
                        write(&current, &file("request-changes"));
                        body = format!("{}\n", verdict(1, head, "approved", false));
                    }
                    if case == "ledger refusal" {
                        write(&current, &file("approved"));
                    }
                    std::fs::write(ledger.join("PR-7.jsonl"), body).unwrap();
                }
                "current file" | "MR file" | "GitLab PR file" => {
                    write(&current, &file("request-changes"))
                }
                "archive" => write(&archive, &file("request-changes")),
                "damaged current file" => write(&current, "{"),
                "damaged archive" | "other archive" | "shadowed archive" => {
                    write(&archive, "{");
                    if case == "damaged archive" {
                        write(
                            &archive.with_file_name(format!("{HEAD}.json")),
                            &file("approved"),
                        );
                    }
                    if case == "shadowed archive" {
                        write(&current, &file("approved"));
                    }
                }
                _ => (),
            }
            fake.live = Some(live);
            let terminal = case == "terminal";
            let mut admission = Admission::new(root, change, !terminal);
            let scope = "repos/o/r/branches/main/protection";
            let late = case.starts_with("late");
            let mut asked = 0;
            let output = root.join("stderr");
            let admitted = admission.admit(
                &mut fake,
                scope,
                &p,
                false,
                std::fs::File::create(&output).unwrap(),
                |word| {
                    asked += 1;
                    assert_eq!(word, Some("emergency-land"));
                    let reason = terminal.then_some("local merge hold").unwrap_or(refusal);
                    let written = std::fs::read_to_string(&output).unwrap();
                    assert!(
                        written.starts_with("Restricted: ") && written.contains(reason),
                        "{case}: {written}"
                    );
                    ensure!(terminal, "deputy refused");
                    Ok("operator".into())
                },
            );
            assert!(fake.calls.is_empty(), "{case}");
            let denied = !refusal.is_empty() && !late;
            assert_eq!(asked, usize::from(terminal || denied));
            if denied {
                let error = admitted.unwrap_err().to_string();
                assert!(error.contains(refusal), "{case}: {error}");
                continue;
            }
            admitted.unwrap();
            let log = root.join("audit.jsonl");
            let policy = json!({"enforce_admins":{"enabled":true},"extra":false});
            let result = land(
                &mut fake,
                &a,
                &p,
                scope,
                &policy,
                &log,
                "op",
                &mut admission,
            );
            let body = std::fs::read_to_string(log).unwrap();
            let record: Value = serde_json::from_str(&body).unwrap();
            assert_eq!(record["caller"] == "terminal", terminal);
            let held = terminal || case == "late hold";
            assert_eq!(record["restricted"], held);
            let why = held.then_some("local merge hold");
            assert_eq!(record["restriction_reason"].as_str(), why);
            assert_eq!(record["restore_result"], "verified");
            assert!(fake.enabled && fake.calls.iter().any(|call| call.starts_with("POST")));
            assert_eq!(fake.calls.iter().any(|call| call == "MERGE"), !late);
            assert_eq!(result.is_err(), !refusal.is_empty(), "{case}: {result:?}");
            if late {
                assert!(record["merge_result"].as_str().unwrap().contains(refusal));
            }
        }
    }
    #[test]
    fn pr_emergency_land_live_adapters() {
        use std::{cell::RefCell, collections::VecDeque, rc::Rc};
        for kind in [ForgeKind::GitHub, ForgeKind::GitLab] {
            let gitlab = kind == ForgeKind::GitLab;
            let (scope, endpoint, protection, change, backup) = if gitlab {
                (
                    "projects/o%2Fr",
                    "projects/o%2Fr/merge_requests/7",
                    "projects/o%2Fr",
                    "MR-7",
                    json!({"only_allow_merge_if_pipeline_succeeds":true,"allow_merge_on_skipped_pipeline":false,
                        "only_allow_merge_if_all_discussions_are_resolved":true}),
                )
            } else {
                (
                    "repos/o/r/branches/main/protection",
                    "repos/o/r/pulls/7",
                    "repos/o/r/branches/main/protection/enforce_admins",
                    "PR-7",
                    json!({"enforce_admins":{"enabled":true}}),
                )
            };
            let wire = |target, head, held: bool| {
                let label = if gitlab {
                    json!(HOLD_LABEL)
                } else {
                    json!({"name":HOLD_LABEL})
                };
                let labels = if held { json!([label]) } else { json!([]) };
                if gitlab {
                    json!({"target_branch":target,"sha":head,"labels":labels})
                } else {
                    json!({"base":{"ref":target},"head":{"sha":head},"labels":labels})
                }
            };
            let policy_write = |enabled| {
                if gitlab {
                    let field = if enabled {
                        "only_allow_merge_if_pipeline_succeeds=true"
                    } else {
                        "only_allow_merge_if_pipeline_succeeds=false"
                    };
                    vec!["api", "-X", "PUT", protection, "-f", field]
                } else {
                    vec![
                        "api",
                        "-X",
                        if enabled { "POST" } else { "DELETE" },
                        protection,
                    ]
                }
            };
            let unavailable = "cannot read live target, head and labels";
            for (late, dry, target, head, expected) in [
                (false, false, "main", "head", "forge merge-hold label"),
                (false, false, "other", "head", "live target changed"),
                (false, false, "main", "other", "live head changed"),
                (false, true, "other", "head", "live target changed"),
                (false, true, "main", "other", "live head changed"),
                (true, false, "main", "head", unavailable),
                (true, false, "other", "head", "live target changed"),
                (true, false, "main", "other", "live head changed"),
            ] {
                let mut calls = VecDeque::new();
                let mut expect =
                    |args: &[&'static str], reply| calls.push_back((args.to_vec(), reply));
                let read = ["api", "-X", "GET", endpoint];
                if late {
                    expect(&read, Some(wire("main", "head", true)));
                    expect(&policy_write(false), Some(Value::Null));
                    expect(
                        &read,
                        (expected != unavailable).then(|| wire(target, head, false)),
                    );
                    expect(&policy_write(true), Some(Value::Null));
                    expect(&["api", "-X", "GET", scope], Some(backup.clone()));
                    expect(&read, Some(wire("main", "head", false)));
                } else {
                    expect(&read, Some(wire(target, head, true)));
                }
                let calls = Rc::new(RefCell::new(calls));
                let replies = calls.clone();
                let mut client = Client::fake(kind, move |args| {
                    let (wanted, reply) = replies
                        .borrow_mut()
                        .pop_front()
                        .expect("unexpected forge call");
                    assert_eq!(args, wanted);
                    Ok(reply.context("forge unavailable")?.to_string())
                });
                let dir = tempfile::tempdir().unwrap();
                let mut admission =
                    Admission::new(dir.path(), ChangeKey::parse(change).unwrap(), false);
                let mut asked = false;
                let admitted =
                    admission.admit(&mut client, scope, &pr(), dry, std::io::sink(), |_| {
                        asked = true;
                        Ok("operator".into())
                    });
                let log = dir.path().join("audit.jsonl");
                if late {
                    admitted.unwrap();
                    let result = land(
                        &mut client,
                        &args(),
                        &pr(),
                        scope,
                        &backup,
                        &log,
                        "operator",
                        &mut admission,
                    );
                    assert!(result.unwrap_err().to_string().contains(expected));
                    let record: Value =
                        serde_json::from_slice(&std::fs::read(log).unwrap()).unwrap();
                    assert_eq!(record["restore_result"], "verified");
                    assert_eq!(record["merge_result"], expected);
                } else if expected == "forge merge-hold label" {
                    admitted.unwrap();
                    assert_eq!(admission.reason.as_deref(), Some(expected));
                } else {
                    assert_eq!(admitted.unwrap_err().to_string(), expected);
                }
                assert_eq!(asked, late || expected == "forge merge-hold label");
                assert!(calls.borrow().is_empty(), "{kind:?}: {expected}");
            }
        }
    }
    #[test]
    fn pr_emergency_land_operator_gate() {
        assert!(operator_allowed(true, false, false, "operator"));
        for role in ["implementer", "reviewer"] {
            assert!(!operator_allowed(true, false, false, role));
        }
        for facts in [
            (false, false, false),
            (true, true, false),
            (true, false, true),
        ] {
            assert!(!operator_allowed(facts.0, facts.1, facts.2, "advisor"));
        }
    }
    #[test]
    fn pr_emergency_land_deputy_admission_keeps_lane_and_headless_refusals() {
        // `ship_interactive_tty` supplies this attested floor for script-deputy
        // jobs even though stdout is captured by the deputy transcript.
        let deputy_floor = true;
        let mut f = Fake {
            enabled: true,
            ..Default::default()
        };
        exercise(
            &mut f,
            &args(),
            operator_allowed(deputy_floor, false, false, "advisor"),
            &pr(),
        )
        .unwrap();
        assert!(f.enabled);
        for (headless, lane) in [(true, false), (false, true)] {
            let mut f = Fake::default();
            assert!(exercise(
                &mut f,
                &args(),
                operator_allowed(deputy_floor, headless, lane, "advisor"),
                &pr()
            )
            .is_err());
            assert!(f.calls.is_empty());
        }
    }
    #[test]
    fn pr_emergency_land_skill_reaches_claude_and_portable_inventory() {
        use aida_core::scaffolding::{inventory::portable_skill_inventory, ScaffoldConfig};
        let inventory = portable_skill_inventory(&ScaffoldConfig::default());
        let skill = &inventory["aida-emergency-fix"];
        assert_eq!(
            skill.skill_md_source(),
            Some("skills-portable/aida-emergency-fix.md")
        );
        assert!(aida_core::templates::EMBEDDED_TEMPLATES
            .contains_key("skills/aida-emergency-fix/SKILL.md"));
    }
    #[test]
    fn pr_emergency_land_happy_path() {
        let mut f = Fake {
            enabled: true,
            ..Default::default()
        };
        assert_eq!(exercise(&mut f, &args(), true, &pr()).unwrap(), "abc123");
        assert_eq!(
            f.calls
                .iter()
                .map(|s| s.split_whitespace().next().unwrap())
                .collect::<Vec<_>>(),
            ["DELETE", "MERGE", "POST", "GET", "GET"]
        );
        assert!(f.enabled);
    }
    #[test]
    fn pr_emergency_land_merge_failure_and_panic_restore() {
        for panic in [false, true] {
            let mut f = Fake {
                enabled: true,
                fail_merge: !panic,
                panic_merge: panic,
                ..Default::default()
            };
            assert!(exercise(&mut f, &args(), true, &pr()).is_err());
            assert!(f.enabled);
        }
        let mut f = Fake {
            enabled: true,
            fail_lift: true,
            ..Default::default()
        };
        assert!(exercise(&mut f, &args(), true, &pr()).is_err());
        assert!(f.enabled);
        assert!(!f.calls.iter().any(|c| c == "MERGE"));
    }
    #[test]
    fn pr_emergency_land_already_disabled_never_posts() {
        let mut f = Fake::default();
        exercise(&mut f, &args(), true, &pr()).unwrap();
        assert!(!f
            .calls
            .iter()
            .any(|c| c.starts_with("POST") || c.starts_with("DELETE")));
        assert!(!f.enabled);
    }
    #[test]
    fn pr_emergency_land_restore_failure_and_mismatch_print_recovery() {
        for mismatch in [false, true] {
            let mut f = Fake {
                enabled: true,
                mismatch,
                fail_restore: !mismatch,
                ..Default::default()
            };
            let err = exercise(&mut f, &args(), true, &pr())
                .unwrap_err()
                .to_string();
            assert!(err.contains("ERROR"));
            assert!(
                err.contains("gh api -X POST repos/o/r/branches/main/protection/enforce_admins")
            );
        }
    }
    #[test]
    fn pr_emergency_land_refusals_and_dry_run_do_not_write() {
        let mut cases = Vec::new();
        cases.push((false, pr())); // all production non-human/headless/role evidence maps to this input
        for (field, value) in [
            ("state", json!("CLOSED")),
            ("baseRefName", json!("other")),
            ("mergeable", json!("CONFLICTING")),
            ("mergeable", json!("UNKNOWN")),
            ("additions", json!(201)),
            ("changedFiles", json!(11)),
        ] {
            let mut p = pr();
            p[field] = value;
            cases.push((true, p));
        }
        for (human, p) in cases {
            let mut f = Fake::default();
            assert!(exercise(&mut f, &args(), human, &p).is_err());
            assert!(f.calls.is_empty());
        }
        let mut a = args();
        a.dry_run = true;
        let mut f = Fake::default();
        exercise(&mut f, &a, true, &pr()).unwrap();
        assert!(f.calls.is_empty());
        a.allow_large = true;
        let mut p = pr();
        p["changedFiles"] = json!(20);
        p["additions"] = json!(1000);
        exercise(&mut f, &a, true, &p).unwrap();
        assert!(f.calls.is_empty());
    }
}
