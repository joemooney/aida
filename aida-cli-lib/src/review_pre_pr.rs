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
    // trace:TASK-4277 | ai:claude
    min_rework_round: Option<usize>,
    max_escalations_per_round: Option<usize>,
    // trace:TASK-4281 | ai:codex
    #[serde(default = "default_true")]
    propose_fixes: bool,
    #[serde(default = "default_true")]
    rework_adversarial: bool,
}

fn default_true() -> bool {
    true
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
    // A due rework-round sweep runs on its own. trace:TASK-4277 | ai:claude
    let cap = policy.max_escalations_per_round.unwrap_or(1);
    let refusals = match policy.min_rework_round {
        Some(min) => rework_sweep(root, &base, &head, (min, cap), output)?,
        None => String::new(),
    };
    if refusals.is_empty() && lines < policy.min_changed_lines {
        return Ok(());
    }
    // The path trigger never depends on the store. trace:TASK-4277 | ai:claude
    let tags = &policy.spec_tags;
    if refusals.is_empty()
        && !matched
        && (tags.is_empty() || !tag_trigger(root, &base, &head, tags, output)?)
    {
        return Ok(());
    }

    // trace:TASK-4281 | ai:codex
    let adversarial = policy.rework_adversarial && !refusals.is_empty();
    let args = ReviewPrepareArgs {
        from: Some(base),
        to: Some(head),
        run_review: true,
        propose_fixes: policy.propose_fixes,
        adversarial,
        ab_arm: Some(
            if adversarial {
                "adversarial"
            } else {
                "single-pass"
            }
            .into(),
        ),
        no_codegraph: true,
        sarif: Some(format!(".aida/reviews/pre-pr-{}.sarif", uuid::Uuid::new_v4()).into()),
        ..Default::default()
    };
    let storage = Storage::new(crate::main_worktree_root_from(root).join(".aida-store"));
    review_prepare(
        &args,
        &storage,
        root.to_owned(),
        Some((rank, output, &refusals)),
    )
}

/// The earlier refusal reasons of each linked spec whose rework round reached
/// the minimum and still has a sweep left this round; empty when none is due.
/// A round or counter that cannot be read runs no sweep and says so.
// trace:TASK-4277 | ai:claude
fn rework_sweep(
    root: &Path,
    base: &str,
    head: &str,
    (min, cap): (usize, usize),
    output: &mut dyn std::io::Write,
) -> Result<String> {
    use aida_core::db::{DatabaseBackend, GitBackend};
    let (mut refusals, mut notes, mut seen) = (String::new(), Vec::new(), BTreeSet::new());
    let mut sweep = || -> Result<()> {
        let project = crate::main_worktree_root_from(root);
        let store = GitBackend::open_existing(&project.join(".aida-store"))?.load()?;
        for id in linked_spec_ids(root, &Default::default(), Some(base), Some(head))? {
            let mut specs = store.requirements.iter();
            let Some(spec) = specs.find(|spec| spec.matches_id_ignore_case(&id)) else {
                let id = aida_core::node_alias::display_spec_id(&id);
                notes.push(format!("the rework round of {id} could not be read"));
                continue;
            };
            let (id, round) = (
                spec.friendly_id(),
                crate::queue_cmd::rework_round_from_comments(&spec.comments),
            );
            if round < min || !seen.insert(spec.id) {
                continue;
            } else if !escalation_slot(&project, spec.id, round, cap)? {
                notes.push(format!(
                    "{id} already had its sweep for rework round {round}"
                ));
                continue;
            }
            let mut blocks = spec.comments.clone();
            blocks.retain(|c| crate::review_verdict_display::is_findings_block(&c.content));
            blocks.sort_by_key(|c| c.created_at);
            refusals += &format!("## Earlier independent-review refusals for {id}\n");
            refusals.extend(blocks.iter().map(|c| fenced(&c.content)));
            let what = "the whole branch is reviewed with the earlier refusal reasons";
            notes.push(format!("{id} is in rework round {round}: {what}"));
        }
        Ok(())
    };
    if let Err(err) = sweep() {
        let why = format!("{err:#}").replace(['\n', '\r'], " ");
        (refusals, notes) = (
            String::new(),
            vec![format!("no rework-round sweep ran ({why})")],
        );
    }
    for note in notes {
        writeln!(output, "  pre-PR review: {note}")?;
    }
    Ok(refusals)
}

/// Claims one of `cap` sweeps of `spec` in `round` before the runner starts,
/// so a failed or concurrent handoff still counts.
// trace:TASK-4277 | ai:claude
fn escalation_slot(project: &Path, spec: uuid::Uuid, round: usize, cap: usize) -> Result<bool> {
    let parts = [".aida", "pre-pr-escalations"].map(OsStr::new);
    let dir = confined_dir(project, parts, true).context("open the rework-round counter")?;
    let flags = OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC;
    for slot in 0..cap {
        dir.verify_confined()?;
        let name = format!("{spec}-{round}-{slot}");
        match fd_fs::openat(&dir, name.as_str(), flags, Mode::RUSR | Mode::WUSR) {
            Ok(_) => return Ok(dir.verify_write().map(|()| true)?),
            Err(rustix::io::Errno::EXIST) => continue,
            Err(err) => return Err(err).context("count the rework-round sweep"),
        }
    }
    Ok(false)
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

    fn exercise_specs(base_policy: &str, tag: Option<&str>, refs: &str) -> (String, usize) {
        let (output, archives, _) = exercise_runs(base_policy, tag, refs, 0, (false, 1)).remove(0);
        (output, archives)
    }

    /// `tag` is the tag of TASK-1; `None` leaves a store that cannot be loaded.
    /// TASK-1 carries `refused` findings blocks; `runs` handoffs each report
    /// (output, archives so far, runner prompt); `broken` leaves an unreadable
    /// escalation counter.
    // trace:TASK-4277 | ai:claude
    fn exercise_runs(
        base_policy: &str,
        tag: Option<&str>,
        refs: &str,
        refused: usize,
        (broken, runs): (bool, usize),
    ) -> Vec<(String, usize, String)> {
        let temp = tempfile::tempdir().unwrap();
        exercise_runner(temp.path(), base_policy, tag, refs, refused, (broken, runs))
    }

    // trace:TASK-4281 | ai:codex
    fn exercise_runner(
        temp: &Path,
        base_policy: &str,
        tag: Option<&str>,
        refs: &str,
        refused: usize,
        (broken, runs): (bool, usize),
    ) -> Vec<(String, usize, String)> {
        let root = temp.join("repo");
        let runner = temp.join("runner");
        std::fs::create_dir_all(root.join(".aida")).unwrap();
        let path = format!("{}:/usr/bin:/bin", temp.display());
        let _env = crate::test_env::AmbientGuard::hermetic_and(
            &root,
            None,
            &[if refused > 0 && runner.with_extension("fail").exists() {
                ("PATH", Some(path.as_str()))
            } else {
                ("AIDA_REVIEW_RUNNER_CMD", runner.to_str())
            }],
        );
        git_text(&root, &["init", "-q"]).unwrap();
        let rules = root.join(".aida/review-rules.toml");
        std::fs::write(&rules, format!("exclude = ['.aida/**']\n{base_policy}")).unwrap();
        std::fs::create_dir(root.join("src")).unwrap();
        let waiver = "// aida-review:allow(bug) -- fixture\nfn guarded() {}\n";
        std::fs::write(root.join("src/auth.rs"), format!("{waiver}fn old() {{}}\n")).unwrap();
        git_text(&root, &["add", "-A"]).unwrap();
        let base = crate::test_git::commit_fixture(&root);
        git_text(&root, &["update-ref", "refs/remotes/origin/main", &base]).unwrap();
        let path = if base_policy.is_empty() {
            "src/auth.rs"
        } else {
            "docs/**"
        };
        let head_policy = format!("[pre_pr_review]\nmode = 'warn'\npaths = ['{path}']\n");
        std::fs::write(&rules, head_policy + "spec_tags = ['security']\n").unwrap();
        std::fs::write(root.join("src/auth.rs"), format!("{waiver}fn new() {{}}\n")).unwrap();
        std::fs::write(root.join("src/peer.rs"), "fn peer() {}\n").unwrap();
        git_text(&root, &["add", "-A"]).unwrap();
        git_text(&root, &["config", "user.name", "f"]).unwrap();
        git_text(&root, &["config", "user.email", "f@localhost"]).unwrap();
        let head = crate::test_git::submodule::commit(&root, &format!("feat: change {refs}"));
        let store = temp.join("store"); // an unbound clone refuses new spec IDs
        let mut spec = aida_core::Requirement::new("t".into(), "d".into());
        spec.spec_id = Some("TASK-1".into());
        spec.tags.extend(tag.map(str::to_owned));
        let prefix = crate::review_verdict_display::FINDINGS_BLOCK_PREFIX;
        for n in 0..refused {
            let block = format!("{prefix}round {n}): refusal reason {n}");
            spec.comments
                .push(aida_core::Comment::new("r".into(), block));
        }
        aida_core::object_store::write_object(&store.join("objects"), &spec).unwrap();
        let metadata = tag.map_or("[", |_| "name: test");
        std::fs::write(store.join("metadata.yaml"), metadata).unwrap();
        std::fs::rename(store, root.join(".aida-store")).unwrap();
        use std::os::unix::fs::PermissionsExt;
        std::fs::write(&runner, r#"#!/bin/sh
echo "$AIDA_REVIEW_PASS" >>"$0.calls"
case "$AIDA_REVIEW_PASS" in
finder) cat >"$0.prompt" ;;
*) cat >/dev/null ;;
esac
mode=$(cat "$0.fail" 2>/dev/null)
[ "$AIDA_REVIEW_PASS" != "${mode%%:*}" ] || exit 1
case "$AIDA_REVIEW_PASS" in
challenger) echo '{"verdicts":[{"index":0,"verdict":"reproduced"},{"index":1,"verdict":"refuted","reason":"false alarm"},{"index":2,"verdict":"reproduced"}]}' ;;
propose-fixes)
   [ "$mode" != partial ] || [ "$(grep -c '^propose-fixes$' "$0.calls")" = 1 ] || exit 1
   echo '{"fixes":[{"index":1,"existing_code":"fn new() {}","replacement_code":"fn fixed() {}","explanation":"Correct the high finding"}]}' ;;
*)
   code='fn new() {}'
   [ "$mode" != challenger:waiver ] || code='fn guarded() {}'
   reply='{"files":[{"path":"src/auth.rs","status":"reviewed"},{"path":"src/peer.rs","status":"reviewed"}],"findings":[{"path":"src/auth.rs","severity":"high","category":"bug","message":"high finding","existing_code":"'"$code"'"},{"path":"src/auth.rs","severity":"high","category":"bug","message":"false alarm"},{"path":"src/auth.rs","severity":"low","category":"style","message":"low finding"}]}'
   if [ "$mode" = partial ]; then
       for n in 1 2 3 4 5 6 7; do
           reply="${reply%\]\}}, {\"path\":\"src/auth.rs\",\"severity\":\"high\",\"category\":\"bug\",\"message\":\"extra $n\"}]}"
       done
   elif grep -q 'Sibling-Defect Propagation' "$0.prompt"; then
       reply='{"findings":[{"path":"src/peer.rs","severity":"high","category":"bug","message":"sibling finding"}]}'
   fi
   printf '%s\n' "$reply" ;;
esac
"#).unwrap();
        std::fs::set_permissions(&runner, std::fs::Permissions::from_mode(0o700)).unwrap();
        if broken {
            std::fs::write(root.join(".aida/pre-pr-escalations"), "").unwrap();
        }
        let mut results = Vec::new();
        for _ in 0..runs {
            let mut output = Vec::new();
            run(&root, "main", &head, &mut output).unwrap();
            let archives = std::fs::read_dir(root.join(".aida/reviews"))
                .into_iter()
                .flatten()
                .count();
            let prompt = runner.with_extension("prompt");
            let text = std::fs::read_to_string(&prompt).unwrap_or_default();
            let _ = std::fs::remove_file(prompt);
            results.push((String::from_utf8(output).unwrap(), archives, text));
        }
        results
    }

    // trace:TASK-4281 | ai:codex
    fn review_output(
        policy: &str,
        refused: usize,
        fail: &str,
    ) -> (String, String, serde_json::Value) {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path();
        std::os::unix::fs::symlink(dir.join("runner"), dir.join("claude")).unwrap();
        std::fs::write(dir.join("runner.fail"), fail).unwrap();
        let author = if fail == "same" { "claude" } else { "codex" };
        let refs = format!("[AI:{author}] (TASK-1)");
        let (output, count, _) =
            exercise_runner(dir, policy, Some("x"), &refs, refused, (false, 1)).remove(0);
        assert_eq!(count, 1);
        let passes = std::fs::read_to_string(dir.join("runner.calls")).unwrap();
        let archive = output
            .lines()
            .find_map(|line| line.strip_prefix("  pre-PR review SARIF: "))
            .unwrap();
        let bytes = std::fs::read(dir.join("repo").join(archive)).unwrap();
        let mut sarif: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        (output, passes, sarif["runs"][0]["results"].take())
    }

    // trace:TASK-4281 | ai:codex
    #[test]
    fn pre_pr_proposals_default_on_and_can_be_disabled() {
        for (setting, enabled) in [("", true), ("propose_fixes=false", false)] {
            let policy = format!("[pre_pr_review]\nmode='warn'\npaths=['**/auth.rs']\n{setting}");
            let (_, passes, results) = review_output(&policy, 0, "");
            assert_eq!(passes.lines().any(|pass| pass == "propose-fixes"), enabled);
            let high = &results[0];
            assert!(high["message"]["text"].to_string().contains("high finding"));
            assert_eq!(high["fixes"].is_array(), enabled, "{high}");
        }
        let (out, _, rows) =
            review_output("[pre_pr_review]\nmode='warn'\npaths=['**']", 0, "partial");
        assert!(rows[0]["fixes"].is_array(), "{rows}");
        assert!(out.contains("some fixes could not be proposed"));
    }

    // trace:TASK-4281 | ai:codex
    #[test]
    fn pre_pr_sweep_warns_only_about_surviving_high_finding() {
        if crate::test_env::run_path_isolated_test() {
            return;
        }
        let (output, passes, results) = review_output(&format!("{ROUNDS}fail_on='low'"), 2, "");
        assert!(passes.contains("challenger"), "{passes}");
        assert!(output.contains("high finding"), "{output}");
        assert!(!output.contains("false alarm"), "{output}");
        assert!(!output.contains("low finding"), "{output}");
        assert_eq!(results.as_array().unwrap().len(), 3);
        assert_eq!(results[2]["message"]["text"], "false alarm");
        assert_eq!(results[2]["suppressions"][0]["kind"], "external");
        let (output, passes, _) = review_output(ROUNDS, 2, "same");
        assert!(!passes.contains("challenger"), "{passes}");
        assert!(output.contains("high finding\" (not challenged)"));
    }

    // trace:TASK-4281 | ai:codex
    #[test]
    fn pre_pr_path_and_opted_out_sweep_skip_challenger() {
        if crate::test_env::run_path_isolated_test() {
            return;
        }
        let path = "[pre_pr_review]\nmode='warn'\npaths=['**/auth.rs']\nfail_on='low'";
        let sweep = format!("{ROUNDS}fail_on='low'\nrework_adversarial=false");
        for (policy, refused) in [(path, 0), (sweep.as_str(), 2)] {
            let (output, passes, _) = review_output(policy, refused, "");
            assert!(!passes.contains("challenger"), "{passes}");
            assert!(output.contains("false alarm"), "{output}");
            assert!(output.contains("low finding"), "{output}");
        }
        let (output, _, rows) =
            review_output(&format!("follow_up_pass=true\n{ROUNDS}"), 2, "challenger");
        assert!(output.contains("sibling finding\" (not challenged)"));
        assert_eq!(rows[3]["message"]["text"], "sibling finding", "{rows}");
    }

    // trace:TASK-4281 | ai:codex
    #[test]
    fn pre_pr_failed_optional_passes_keep_findings() {
        if crate::test_env::run_path_isolated_test() {
            return;
        }
        let failures = [
            ("challenger", "not challenged"),
            ("propose-fixes", "no fixes were proposed"),
        ];
        for (pass, notice) in failures {
            let (output, passes, rows) = review_output(&format!("{ROUNDS}fail_on='low'"), 2, pass);
            assert!(passes.contains(pass), "{passes}");
            assert!(output.contains(notice), "{output}");
            assert!(output.contains("high finding"), "{output}");
            assert_eq!(rows.as_array().unwrap().len(), 3);
            if pass == "challenger" {
                assert!(output.contains("false alarm"), "{output}");
                assert!(output.contains("low finding"), "{output}");
                assert!(rows[0]["properties"]["unchallenged"].as_bool().unwrap());
            }
        }
        let policy = format!("challenger_effort='invalid'\n{ROUNDS}fail_on='low'");
        let (output, passes, _) = review_output(&policy, 2, "");
        assert!(!passes.contains("challenger"), "{passes}");
        assert!(
            output.contains("\"low finding\" (not challenged)"),
            "{output}"
        );
        let (output, passes, rows) = review_output(ROUNDS, 2, "challenger:waiver");
        assert!(passes.contains("challenger"), "{passes}");
        assert!(!output.contains("high finding"), "waived warning: {output}");
        assert_eq!(rows[2]["suppressions"][0]["kind"], "external", "{rows}");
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

    // trace:TASK-4277 | ai:claude
    const ROUNDS: &str = "[pre_pr_review]\nmode='warn'\npaths=['docs/**']\nmin_rework_round=3\n";

    // trace:TASK-4277 | ai:claude
    #[test]
    fn task_4277_round_below_minimum_runs_no_sweep() {
        let runs = exercise_runs(ROUNDS, Some("x"), "(TASK-1)", 1, (false, 1));
        assert_eq!(runs, [(String::new(), 0, String::new())]);
    }

    // trace:TASK-4277 | ai:claude
    #[test]
    fn task_4277_round_at_minimum_runs_one_sweep_with_prior_refusals() {
        let runs = exercise_runs(ROUNDS, Some("x"), "(TASK-1)", 2, (false, 1));
        let (output, archives, prompt) = &runs[0];
        assert_eq!(*archives, 1, "{output}");
        assert!(
            output.contains("TASK-1 is in rework round 3: the whole branch"),
            "{output}"
        );
        let reasons = [
            "refusals for TASK-1",
            "refusal reason 0",
            "refusal reason 1",
        ];
        assert!(reasons.iter().all(|r| prompt.contains(r)), "{prompt}");
    }

    // trace:TASK-4277 | ai:claude
    #[test]
    fn task_4277_second_trigger_in_the_same_round_is_capped() {
        let policy = format!("{ROUNDS}max_escalations_per_round=1\n");
        let runs = exercise_runs(&policy, Some("x"), "(TASK-1)", 2, (false, 2));
        assert_eq!(runs[0].1, 1, "{}", runs[0].0);
        let (output, archives, prompt) = &runs[1];
        assert_eq!((*archives, prompt.as_str()), (1, ""), "{output}");
        assert!(output.contains("TASK-1 already had its sweep for rework round 3"));
    }

    // trace:TASK-4277 | ai:claude
    #[test]
    fn task_4277_unreadable_round_or_counter_runs_no_sweep_and_says_so() {
        for (tag, broken, why) in [
            (
                Some("x"),
                true,
                "no rework-round sweep ran (open the rework-round counter",
            ),
            (None, false, "no rework-round sweep ran ("),
        ] {
            let runs = exercise_runs(ROUNDS, tag, "(TASK-1)", 2, (broken, 1));
            let (output, archives, prompt) = &runs[0];
            assert_eq!((*archives, prompt.as_str()), (0, ""), "{output}");
            assert!(output.contains(why), "{output}");
        }
    }
}
