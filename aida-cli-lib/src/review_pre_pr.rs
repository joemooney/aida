// trace:TASK-HOME-2100 | ai:codex
//! Advisory, author-side review at the PR handoff.

use super::*;

#[derive(Default, Deserialize)]
#[serde(default)]
struct Policy {
    mode: Option<String>,
    fail_on: Option<String>,
    paths: Vec<String>,
    spec_tags: Vec<String>, // trace:TASK-4277 | ai:claude
    min_changed_lines: usize,
}

pub(crate) fn pre_pr_review(root: &Path, target: &str, head: &str) {
    if let Err(err) = run(root, target, head, &mut std::io::stderr()) {
        eprintln!("  warning: pre-PR review incomplete ({err:#}); continuing handoff");
    }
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
    if lines < policy.min_changed_lines {
        return Ok(());
    }
    // The path trigger never depends on the store. trace:TASK-4277 | ai:claude
    let tags = &policy.spec_tags;
    if !matched && (tags.is_empty() || !tag_trigger(root, &base, &head, tags, output)?) {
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
    let storage = Storage::new(crate::main_worktree_root_from(root).join(".aida-store"));
    review_prepare(&args, &storage, root.to_owned(), Some((rank, output)))
}

/// Whether a spec named in `base..head` carries one of `tags`; tags that could not
/// be checked are reported, never read as "no match". trace:TASK-4277 | ai:claude
fn tag_trigger(
    root: &Path,
    base: &str,
    head: &str,
    tags: &[String],
    output: &mut dyn std::io::Write,
) -> Result<bool> {
    use aida_core::db::{DatabaseBackend, GitBackend};
    let (mut hit, mut unchecked) = (None, Vec::new());
    let mut check = || -> Result<()> {
        let store = crate::main_worktree_root_from(root).join(".aida-store");
        let store = GitBackend::open_existing(&store)?.load()?;
        for id in linked_spec_ids(root, &Default::default(), Some(base), Some(head))? {
            let mut specs = store.requirements.iter();
            let Some(spec) = specs.find(|spec| spec.matches_id_ignore_case(&id)) else {
                let id = aida_core::node_alias::display_spec_id(&id);
                unchecked.push(format!("{id} is not in the store"));
                continue;
            };
            let carried = |tag: &&String| spec.tags.iter().any(|t| t.eq_ignore_ascii_case(tag));
            if let (None, Some(tag)) = (&hit, tags.iter().find(carried)) {
                hit = Some(format!("{} carries the tag {tag:?}", spec.friendly_id()));
            }
        }
        Ok(())
    };
    if let Err(err) = check() {
        unchecked.push(format!("{err:#}").replace(['\n', '\r'], " "));
    }
    if !unchecked.is_empty() {
        let why = unchecked.join("; ");
        let line = format!("spec tags were not checked ({why})");
        writeln!(output, "  pre-PR review: {line}")?;
    }
    if let Some(hit) = &hit {
        writeln!(output, "  pre-PR review: {hit}")?;
    }
    Ok(hit.is_some())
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
        exercise_specs(base_policy, None, "(TASK-1)")
    }

    /// `tag` is the tag of TASK-1; `None` leaves a store that cannot be loaded.
    fn exercise_specs(base_policy: &str, tag: Option<&str>, refs: &str) -> (String, usize) {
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
        let head_policy = format!("[pre_pr_review]\nmode = 'warn'\npaths = ['{path}']\n");
        std::fs::write(&rules, head_policy + "spec_tags = ['security']\n").unwrap();
        std::fs::write(root.join("auth.rs"), "fn new() {}\n").unwrap();
        git_text(&root, &["add", "-A"]).unwrap();
        git_text(&root, &["config", "user.name", "f"]).unwrap();
        git_text(&root, &["config", "user.email", "f@localhost"]).unwrap();
        let head = crate::test_git::submodule::commit(&root, &format!("feat: change {refs}"));
        let store = temp.path().join("store"); // an unbound clone refuses new spec IDs
        let mut spec = aida_core::Requirement::new("t".into(), "d".into());
        spec.spec_id = Some("TASK-1".into());
        spec.tags.extend(tag.map(str::to_owned));
        aida_core::object_store::write_object(&store.join("objects"), &spec).unwrap();
        let metadata = tag.map_or("[", |_| "name: test");
        std::fs::write(store.join("metadata.yaml"), metadata).unwrap();
        std::fs::rename(store, root.join(".aida-store")).unwrap();
        use std::os::unix::fs::PermissionsExt;
        std::fs::write(&runner, r#"#!/bin/sh
cat >/dev/null
echo '{"files":[{"path":"auth.rs","status":"reviewed"}],"findings":[{"path":"auth.rs","severity":"high","category":"bug","message":"high finding"},{"path":"auth.rs","severity":"low","category":"style","message":"low finding"}]}'
"#).unwrap();
        std::fs::set_permissions(&runner, std::fs::Permissions::from_mode(0o700)).unwrap();
        let mut output = Vec::new();
        run(&root, "main", &head, &mut output).unwrap();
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

    // trace:TASK-4277 | ai:claude
    #[test]
    fn pre_pr_review_spec_tags_trigger_and_report_what_was_not_checked() {
        let policy = |path: &str| {
            format!("[pre_pr_review]\nmode='warn'\nspec_tags=['Security']\npaths=['{path}']\n")
        };
        let (tags, path) = (policy("docs/**"), policy("**/auth.rs"));
        let below = format!("{tags}min_changed_lines = 100");
        let head_only = "[pre_pr_review]\nmode = 'warn'\npaths = []";
        let (one, two, hit) = ("(TASK-1)", "(TASK-9, TASK-1)", "TASK-1 carries the tag");
        let missing = "spec tags were not checked (TASK-9 is not in the store)";
        // policy, tag of TASK-1 (None: unreadable store), IDs, reviews, lines about tags
        for (policy, tag, refs, reviews, lines) in [
            (tags.as_str(), Some("security"), one, 1, vec![hit]),
            (&tags, Some("security"), "(Refs task-1)", 1, vec![hit]),
            (&tags, Some("security-x"), one, 0, vec![]),
            (&path, None, one, 1, vec![]),
            (&tags, None, one, 0, vec!["spec tags were not checked ("]),
            (&below, Some("security"), one, 0, vec![]),
            (head_only, Some("security"), one, 0, vec![]),
            (&tags, Some("security"), two, 1, vec![missing, hit]),
            (&tags, Some("other"), two, 0, vec![missing]),
        ] {
            let (output, archives) = exercise_specs(policy, tag, refs);
            let case = format!("{policy} {tag:?} {refs}: {output}");
            assert_eq!(archives, reviews, "{case}");
            let about = |l: &&str| l.contains("carries the tag") || l.contains("spec tags were");
            assert_eq!(output.lines().filter(about).count(), lines.len(), "{case}");
            assert!(lines.iter().all(|line| output.contains(line)), "{case}");
            let nothing_else = output.lines().count() == lines.len();
            assert!(reviews == 1 || nothing_else, "{case}");
        }
    }
}
