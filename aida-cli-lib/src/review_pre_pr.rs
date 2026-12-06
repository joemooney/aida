// trace:TASK-HOME-2100 | ai:codex
//! Author-side review at the PR handoff.

use super::*;

#[derive(Default, Deserialize)]
#[serde(default)]
struct Policy {
    mode: Option<String>,
    fail_on: Option<String>,
    paths: Vec<String>,
    min_changed_lines: usize,
}

// trace:TASK-4278 | ai:codex
#[derive(Debug)]
pub(super) struct Blocked {
    summary: String,
    retry: Option<String>,
}

impl Blocked {
    pub(super) fn new(summary: String) -> Self {
        Self {
            summary,
            retry: None,
        }
    }
}

impl std::fmt::Display for Blocked {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "pre-PR review blocked handoff; fix the findings")?;
        if let Some(retry) = &self.retry {
            write!(f, " or retry with `{retry}`")?;
        }
        write!(f, "\n{}", self.summary)
    }
}

thread_local! {
    static SKIP: std::cell::Cell<Option<(String, String)>> = const { std::cell::Cell::new(None) };
}

// The full ship ceremony calls into the shared PR command on this thread.
// Keep the override invocation-local and consume it at PR creation.
pub(crate) struct PrePrSkip(Option<(String, String)>);

impl PrePrSkip {
    pub(crate) fn scoped(spec: &str, reason: Option<&str>) -> Self {
        Self(SKIP.replace(reason.map(|reason| (spec.into(), reason.into()))))
    }
}

impl Drop for PrePrSkip {
    fn drop(&mut self) {
        SKIP.set(self.0.take());
    }
}

pub(crate) fn pre_pr_skip_reason(reason: &str) -> std::result::Result<String, &'static str> {
    let reason = reason.trim();
    if reason.is_empty() {
        return Err("pre-PR review override requires a nonblank reason");
    }
    Ok(reason.into())
}

pub(crate) fn pre_pr_review(
    root: &Path,
    target: &str,
    head: &str,
    branch: &str,
    body: &mut String,
    seat: Option<&Path>,
) -> Result<()> {
    let Some((spec, reason)) = SKIP.take() else {
        if let Err(mut err) = run(root, target, head, &mut std::io::stderr()) {
            if let Some(blocked) = err.downcast_mut::<Blocked>() {
                let ship = match seat {
                    Some(clone) => format!(
                        "aida ship --from-seat {}",
                        aida_core::work_binding::shell_quote(&clone.to_string_lossy())
                    ),
                    None => "aida ship --no-merge".into(),
                };
                blocked.retry = Some(format!(
                    "{ship} --skip-pre-pr-review --reason 'your reason'"
                ));
                return Err(err);
            }
            eprintln!("  warning: pre-PR review incomplete ({err:#}); continuing handoff");
        }
        return Ok(());
    };
    // trace:TASK-4278 | ai:codex
    let remote = crate::ship_from_seat::pin_remote_branch(root, branch)?;
    anyhow::ensure!(
        remote.as_ref().is_some_and(|pin| pin.tip == head),
        "origin/{branch} no longer matches pushed head {head}; pre-PR override was not recorded"
    );
    let storage = crate::lane_recovery::storage_for(&crate::main_worktree_root_from(root))
        .context("resolve pre-PR override audit store")?;
    let _author_store = aida_core::provenance::author_store_scope(storage.path());
    let store = storage.load()?;
    let req = store
        .get_requirement_unambiguous(&spec)?
        .context("pre-PR review override requires a stored spec")?;
    let comment = aida_core::Comment::new(
        crate::get_default_author(),
        format!("Pre-PR review skipped at {head}. Reason: {reason:?}"),
    )
    .with_session_id(crate::resolve_current_session_id());
    storage
        .update_spec_atomically(req, |live| live.add_comment(comment))?
        .context("pre-PR review override spec disappeared before audit")?;
    body.insert_str(0, &format!("Pre-PR review skipped at `{head}`.\n\n"));
    Ok(())
}

fn run(root: &Path, target: &str, head: &str, output: &mut dyn std::io::Write) -> Result<()> {
    let target = format!("refs/remotes/origin/{target}");
    git_text(root, &["check-ref-format", &target])?;
    let head = git_rev_parse(root, &format!("{head}^{{commit}}"))?;
    let base = git_merge_base(root, &target, &head)?;
    let Some(table) = committed_review_rules(root, Some(&base))?.pre_pr_review else {
        return Ok(());
    };
    let policy: Policy = table.try_into().context("parse [pre_pr_review]")?;
    let block = match policy.mode.as_deref().unwrap_or("off") {
        "off" => return Ok(()),
        "warn" => false,
        "block" => true,
        mode => anyhow::bail!("invalid pre_pr_review.mode {mode:?}"),
    };
    let severity = policy.fail_on.as_deref().unwrap_or("high");
    let rank = aida_core::review_engine::severity_rank(severity)
        .with_context(|| format!("invalid pre_pr_review.fail_on {severity:?}"))?;
    let paths = compile_exclusions(&policy.paths).context("compile pre_pr_review.paths")?;
    let range = format!("{base}..{head}");
    let args = [
        "diff",
        "--no-ext-diff",
        "--no-textconv",
        "--find-renames",
        "--numstat",
        "-z",
        &range,
        "--",
    ];
    let stats = git_bytes(root, &args.map(OsStr::new))?;
    let (matched, lines) = change_stats(&stats, &paths)?;
    if !matched || lines < policy.min_changed_lines {
        return Ok(());
    }

    let args = ReviewPrepareArgs {
        from: Some(base),
        to: Some(head),
        run_review: true,
        ab_arm: Some("single-pass".into()),
        no_codegraph: true,
        sarif: Some(format!(".aida/reviews/pre-pr-{}.sarif", uuid::Uuid::new_v4()).into()),
        ..Default::default()
    };
    let main = crate::main_worktree_root_from(root);
    let storage = crate::lane_recovery::storage_for(&main)
        .unwrap_or_else(|_| Storage::new(main.join(".aida-store")));
    review_prepare(
        &args,
        &storage,
        root.to_owned(),
        Some((rank, block, output)),
    )
}

fn change_stats(stats: &[u8], paths: &[(&str, CompiledGlob)]) -> Result<(bool, usize)> {
    let mut records = stats.split(|&byte| byte == 0).filter(|row| !row.is_empty());
    let (mut matched, mut lines) = (false, 0usize);
    let matches = |path: &[u8]| {
        let path = String::from_utf8_lossy(path);
        paths.iter().any(|(_, glob)| glob.matches(&path))
    };
    while let Some(row) = records.next() {
        let mut fields = row.splitn(3, |&byte| byte == b'\t');
        for _ in 0..2 {
            let count = fields.next().context("missing numstat line count")?;
            if count != b"-" {
                lines = lines.saturating_add(std::str::from_utf8(count)?.parse()?);
            }
        }
        let path = fields.next().context("missing numstat path")?;
        matched |= if path.is_empty() {
            let old = records.next().context("missing rename source")?;
            let new = records.next().context("missing rename destination")?;
            matches(old) || matches(new)
        } else {
            matches(path)
        };
    }
    Ok((matched, lines))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn exercise(base_policy: &str) -> (String, usize) {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("repo");
        let runner = temp.path().join("runner");
        std::fs::create_dir_all(root.join(".aida")).unwrap();
        let _env = crate::test_env::AmbientGuard::hermetic_and(
            &root,
            None,
            &[("AIDA_REVIEW_RUNNER_CMD", runner.to_str())],
        );
        git_text(&root, &["init", "-q"]).unwrap();
        let rules = root.join(".aida/review-rules.toml");
        std::fs::write(&rules, format!("exclude = ['.aida/**']\n{base_policy}")).unwrap();
        std::fs::write(root.join("auth.rs"), "fn old() {}\n").unwrap();
        git_text(&root, &["add", "-A"]).unwrap();
        let base = crate::test_git::commit_fixture(&root);
        git_text(&root, &["update-ref", "refs/remotes/origin/main", &base]).unwrap();
        let path = if base_policy.is_empty() {
            "auth.rs"
        } else {
            "docs/**"
        };
        let head_policy = format!("[pre_pr_review]\nmode = 'block'\npaths = ['{path}']\n");
        std::fs::write(&rules, head_policy).unwrap();
        std::fs::write(root.join("auth.rs"), "fn new() {}\n").unwrap();
        git_text(&root, &["add", "-A"]).unwrap();
        let head = crate::test_git::commit_fixture(&root);
        use std::os::unix::fs::PermissionsExt;
        std::fs::write(&runner, r#"#!/bin/sh
cat >/dev/null
echo '{"files":[{"path":"auth.rs","status":"reviewed"}],"findings":[{"path":"auth.rs","severity":"high","category":"bug","message":"high finding"},{"path":"auth.rs","severity":"low","category":"style","message":"low finding"}]}'
"#).unwrap();
        std::fs::set_permissions(&runner, std::fs::Permissions::from_mode(0o700)).unwrap();
        let mut output = Vec::new();
        if let Err(err) = run(&root, "main", &head, &mut output) {
            assert!(err.is::<Blocked>(), "{err:#}");
            output = err.to_string().into_bytes();
        }
        let archives = std::fs::read_dir(root.join(".aida/reviews"))
            .into_iter()
            .flatten()
            .count();
        (String::from_utf8(output).unwrap(), archives)
    }

    #[test]
    fn pre_pr_review_uses_base_policy_and_warns_after_archiving() {
        let (output, archives) =
            exercise("[pre_pr_review]\nmode = 'warn' # advisory\npaths = ['**/auth.rs']");
        assert_eq!(archives, 1);
        assert!(output.contains("high finding"), "{output}");
        assert!(output.contains(".sarif"), "{output}");
        assert!(!output.contains("low finding"), "{output}");
    }

    #[test]
    fn pre_pr_review_skips_below_threshold_and_when_off() {
        let off = (String::new(), 0);
        assert_eq!(exercise(""), off);
        let below =
            "[pre_pr_review]\nmode = 'warn'\npaths = ['**/auth.rs']\nmin_changed_lines = 100";
        assert_eq!(exercise(below), off);
        let unrelated = "[pre_pr_review]\nmode = 'warn'\npaths = ['docs/**']";
        assert_eq!(exercise(unrelated), off);
    }

    #[test]
    fn pre_pr_block_refuses_at_threshold_and_names_archived_findings() {
        let (message, archives) = exercise("[pre_pr_review]\nmode = 'block'\npaths = ['auth.rs']");
        assert_eq!(archives, 1);
        for expected in ["blocked handoff", "high finding", ".sarif"] {
            assert!(message.contains(expected), "{message}");
        }
        assert!(!message.contains("low finding"), "{message}");
        let policy = "[pre_pr_review]\nmode = 'block'\npaths = ['auth.rs']\nfail_on = 'critical'";
        assert!(!exercise(policy).0.contains("blocked handoff"));
    }

    #[test]
    fn pre_pr_skip_requires_reason() {
        use clap::Parser;
        let args = ["ship", "--skip-pre-pr-review", "--reason", " \t"];
        assert!(crate::pr_cmd::ShipArgs::try_parse_from(args[..2].iter().copied()).is_err());
        assert!(crate::pr_cmd::ShipArgs::try_parse_from(args).is_err());
    }

    #[test]
    fn pre_pr_skip_bypasses_review_only_after_audit() {
        let repo = tempfile::tempdir().unwrap();
        let root = repo.path();
        let _env = crate::test_env::AmbientGuard::hermetic_and(root, None, &[]);
        let head = crate::test_git::commit_fixture(root);
        // trace:TASK-4278 | ai:codex
        git_text(root, &["remote", "add", "origin", "."]).unwrap();
        git_text(root, &["update-ref", "refs/heads/published", &head]).unwrap();
        let storage = Storage::new(root.join("requirements.yaml"));
        let mut store = aida_core::RequirementsStore::new();
        let spec = aida_core::Requirement::new("Review handoff".into(), String::new());
        let id = spec.id.to_string();
        store.requirements.push(spec);
        storage.save(&store).unwrap();
        let mut body = "Existing body".to_owned();
        let _skip = PrePrSkip::scoped("TASK-999", Some("retry"));
        assert!(pre_pr_review(root, "main", &head, "published", &mut body, None).is_err());
        assert_eq!(body, "Existing body");
        let other_head = crate::test_git::commit_fixture(root);
        let _skip = PrePrSkip::scoped(&id, Some("mismatched head"));
        let err =
            pre_pr_review(root, "main", &other_head, "published", &mut body, None).unwrap_err();
        assert!(err.to_string().contains("no longer matches pushed head"));
        assert!(storage.load().unwrap().requirements[0].comments.is_empty());
        let _skip = PrePrSkip::scoped(&id, Some("reviewed offline"));
        pre_pr_review(root, "main", &head, "published", &mut body, None).unwrap();
        let store = storage.load().unwrap();
        let [comment] = store.requirements[0].comments.as_slice() else {
            panic!("expected one override audit");
        };
        assert_eq!(comment.author, crate::get_default_author());
        assert!(comment.content.contains(&head) && comment.content.contains("reviewed offline"));
        assert_eq!(
            body,
            format!("Pre-PR review skipped at `{head}`.\n\nExisting body")
        );
    }
}
