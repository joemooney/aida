// trace:TASK-HOME-2100 | ai:codex
//! Advisory, author-side review at the PR handoff.

use super::*;

#[derive(Default, Deserialize)]
#[serde(default)]
struct Policy {
    mode: Option<String>,
    fail_on: Option<String>,
    paths: Vec<String>,
    min_changed_lines: usize,
    spec_tags: Vec<String>,
    min_rework_round: Option<usize>,
    max_escalations_per_round: Option<usize>,
}

pub(crate) fn pre_pr_review(root: &Path, target: &str, head: &str) {
    if let Err(err) = run(root, target, head, &mut std::io::stderr()) {
        eprintln!("  warning: pre-PR review incomplete ({err:#}); continuing handoff");
    }
}

// trace:TASK-4277 | ai:codex
pub(crate) fn review_existing_change(
    root: &Path,
    forge: &dyn crate::forge::Forge,
    branch: &str,
    head: &str,
    output: &mut dyn std::io::Write,
) -> Result<()> {
    use crate::forge::ChangeLookup;
    let change = match forge.change_for_branch(branch)? {
        ChangeLookup::Found(change) if change.id != 0 => change,
        ChangeLookup::Found(_) | ChangeLookup::NoChange => return Ok(()),
        other => anyhow::bail!("could not identify the open change: {other:?}"),
    };
    let meta = forge.change_metadata(change.id, &mut crate::network_retry::NoopSink)?;
    crate::ship_from_seat::require_publication_change(
        branch,
        &meta.head_ref,
        meta.is_cross_repository,
    )?;
    run(root, &meta.base_ref, head, output)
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
    match policy.mode.as_deref().unwrap_or("off") {
        "off" => return Ok(()),
        "warn" => {}
        "block" => writeln!(output, "  pre-PR review: block runs in warn mode")?,
        mode => anyhow::bail!("invalid pre_pr_review.mode {mode:?}"),
    }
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
    if stats.is_empty() {
        return Ok(());
    }
    let project = crate::main_worktree_root_from(root);
    let mut store_path = project.join(".aida-store");
    if !store_path.try_exists()? {
        store_path = aida_core::resolve_requirements_path_in(&project, None, None, Path::new(""))
            .unwrap_or(store_path);
    }
    let storage = Storage::new(store_path);
    let (tagged, rework_context) = spec_triggers(root, &project, &storage, &range, &policy)?;
    if rework_context.is_empty() && (!(matched || tagged) || lines < policy.min_changed_lines) {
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
    review_prepare(
        &args,
        &storage,
        root.to_owned(),
        Some((rank, output, &rework_context)),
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

// trace:TASK-4277 | ai:codex
fn spec_triggers(
    root: &Path,
    project: &Path,
    storage: &Storage,
    range: &str,
    policy: &Policy,
) -> Result<(bool, String)> {
    if (policy.spec_tags.is_empty() && policy.min_rework_round.is_none())
        || !storage.path().try_exists()?
    {
        return Ok((false, String::new()));
    }
    let messages = range_commit_messages(root, range)?;
    let coverage = crate::review_gates::review_coverage_from_commits(&messages);
    if coverage.delivered.is_empty() && coverage.slice_refs.is_empty() {
        return Ok((false, String::new()));
    }
    let store = storage.load_for_read()?;
    let mut seen = BTreeSet::new();
    let mut tagged = false;
    let mut context = String::new();
    for id in coverage.delivered.iter().chain(&coverage.slice_refs) {
        let Some(spec) = store
            .get_requirement_by_spec_id(id)
            .filter(|spec| seen.insert(spec.id))
        else {
            continue;
        };
        tagged |= policy.spec_tags.iter().map(|tag| tag.trim()).any(|tag| {
            !tag.is_empty()
                && spec
                    .tags
                    .iter()
                    .any(|value| value.trim().eq_ignore_ascii_case(tag))
        });
        let (Some(minimum), Some(findings)) = (
            policy.min_rework_round,
            crate::queue_cmd::latest_findings_block(&spec.comments),
        ) else {
            continue;
        };
        let round = crate::queue_cmd::rework_round_from_comments(&spec.comments);
        let cap = policy.max_escalations_per_round.unwrap_or(1);
        if round >= minimum && reserve_escalation(project, spec.id, round, cap)? {
            use std::fmt::Write as _;
            writeln!(
                context,
                "## Prior independent review findings for {} (rework round {round})\n{}\n",
                spec.friendly_id(),
                fenced(findings)
            )?;
        }
    }
    Ok((tagged, context))
}

fn reserve_escalation(project: &Path, spec: uuid::Uuid, round: usize, cap: usize) -> Result<bool> {
    if cap == 0 {
        return Ok(false);
    }
    let dirs = [".aida", "reviews", "pre-pr-escalations"].map(OsStr::new);
    let dir = confined_dir(project, dirs, true)?;
    // Claim before invoking the runner. Concurrent handoffs and failed scans
    // count against the same local per-spec, per-round budget.
    for slot in 0..cap {
        dir.verify_confined()?;
        let name = format!("{spec}-{round}-{slot}");
        let flags = OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::CLOEXEC;
        match fd_fs::openat(&dir, name.as_str(), flags, Mode::RUSR | Mode::WUSR) {
            Ok(_) => return dir.verify_write().map(|()| true).map_err(Into::into),
            Err(rustix::io::Errno::EXIST) => continue,
            Err(err) => return Err(err).context("reserve pre-PR rework escalation"),
        }
    }
    Ok(false)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn exercise(base_policy: &str) -> (String, usize) {
        let (output, archives, _) = exercise_with_spec(base_policy, None, 1);
        (output, archives)
    }

    fn exercise_with_spec(
        base_policy: &str,
        spec: Option<aida_core::Requirement>,
        attempts: usize,
    ) -> (String, usize, String) {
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
        git_text(&root, &["update-ref", "refs/remotes/origin/release", &base]).unwrap();
        std::fs::write(root.join("auth.rs"), "fn new() {}\n").unwrap();
        git_text(&root, &["add", "--", "auth.rs"]).unwrap();
        crate::test_git::commit_fixture(&root);
        let path = if base_policy.is_empty() {
            "auth.rs"
        } else {
            "docs/**"
        };
        let head_policy = format!("[pre_pr_review]\nmode = 'warn'\npaths = ['{path}']\n");
        std::fs::write(&rules, head_policy).unwrap();
        git_text(&root, &["add", "--", ".aida/review-rules.toml"]).unwrap();
        assert!(crate::test_git::git_command()
            .current_dir(&root)
            .args([
                "-c",
                "user.name=fixture",
                "-c",
                "user.email=fixture@localhost"
            ])
            .args(["commit", "-qm", "handoff (Refs TASK-4277)"])
            .status()
            .unwrap()
            .success());
        let head = git_rev_parse(&root, "HEAD").unwrap();
        if let Some(spec) = spec {
            let mut store = aida_core::RequirementsStore::new();
            store.add_requirement(spec);
            Storage::new(root.join("requirements.yaml"))
                .save(&store)
                .unwrap();
        }
        use std::os::unix::fs::PermissionsExt;
        std::fs::write(&runner, r#"#!/bin/sh
cat >"$0.prompt"
echo '{"files":[{"path":"auth.rs","status":"reviewed"}],"findings":[{"path":"auth.rs","severity":"high","category":"bug","message":"high finding"},{"path":"auth.rs","severity":"low","category":"style","message":"low finding"}]}'
"#).unwrap();
        std::fs::set_permissions(&runner, std::fs::Permissions::from_mode(0o700)).unwrap();
        let mut forge = crate::forge::fake::RecordingForge::new();
        forge.metadata_base = "release".into();
        forge.open_for_branch = crate::forge::ChangeLookup::Found(crate::forge::ChangeRef {
            id: 42,
            url: String::new(),
            branch: forge.metadata_branch.clone(),
            base: String::new(),
            title: None,
        });
        let mut output = Vec::new();
        for _ in 0..attempts {
            output.clear();
            review_existing_change(&root, &forge, &forge.metadata_branch, &head, &mut output)
                .unwrap();
        }
        let archives = std::fs::read_dir(root.join(".aida/reviews"))
            .into_iter()
            .flatten()
            .filter(|entry| entry.as_ref().unwrap().path().extension() == Some(OsStr::new("sarif")))
            .count();
        let prompt = std::fs::read_to_string(runner.with_extension("prompt")).unwrap_or_default();
        (String::from_utf8(output).unwrap(), archives, prompt)
    }

    fn linked_spec() -> aida_core::Requirement {
        let mut spec = aida_core::Requirement::new("Review triggers".into(), String::new());
        spec.spec_id = Some("TASK-4277".into());
        spec
    }

    #[test]
    fn pre_pr_spec_tag_triggers_without_a_matching_path() {
        let policy = "[pre_pr_review]\nmode = 'warn'\nspec_tags = ['security', 'keystone']";
        assert_eq!(exercise_with_spec(policy, Some(linked_spec()), 1).1, 0);
        let mut spec = linked_spec();
        spec.tags.insert("Security".into());
        assert_eq!(exercise_with_spec(policy, Some(spec), 1).1, 1);
    }

    #[test]
    fn pre_pr_rework_round_reviews_full_range_and_respects_caps() {
        let mut spec = linked_spec();
        let policy =
            "[pre_pr_review]\nmode = 'warn'\nmin_rework_round = 2\nmin_changed_lines = 100";
        assert_eq!(exercise_with_spec(policy, Some(spec.clone()), 1).1, 0);
        spec.comments.push(aida_core::Comment::new(
            "reviewer".into(),
            "REVIEW FINDINGS TO ADDRESS (PR #42):\n- Preserve the prior guard".into(),
        ));
        let later = policy.replace("min_rework_round = 2", "min_rework_round = 3");
        assert_eq!(exercise_with_spec(&later, Some(spec.clone()), 1).1, 0);
        let (_, archives, prompt) = exercise_with_spec(policy, Some(spec.clone()), 3);
        assert_eq!(archives, 1);
        assert!(prompt.contains("rework round 2"), "{prompt}");
        assert!(prompt.contains("Preserve the prior guard"), "{prompt}");
        assert!(prompt.contains("+fn new()"), "{prompt}");
        let policy = format!("{policy}\nmax_escalations_per_round = 2");
        assert_eq!(exercise_with_spec(&policy, Some(spec), 3).1, 2);
    }

    #[test]
    fn pre_pr_escalation_slots_are_shared_by_concurrent_attempts() {
        let project = tempfile::tempdir().unwrap();
        let root = project.path();
        let spec = uuid::Uuid::new_v4();
        let attempts = std::thread::scope(|scope| {
            let first = scope.spawn(|| reserve_escalation(root, spec, 2, 1).unwrap());
            let second = scope.spawn(|| reserve_escalation(root, spec, 2, 1).unwrap());
            [first.join().unwrap(), second.join().unwrap()]
        });
        assert_eq!(attempts.into_iter().filter(|reserved| *reserved).count(), 1);
        assert!(!reserve_escalation(root, spec, 3, 0).unwrap());
        assert!(reserve_escalation(root, spec, 3, 1).unwrap());
        let linked = tempfile::tempdir().unwrap();
        std::os::unix::fs::symlink(root.join(".aida"), linked.path().join(".aida")).unwrap();
        assert!(reserve_escalation(linked.path(), spec, 4, 1).is_err());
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
}
