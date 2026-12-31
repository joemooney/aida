//! BUG-2404: session-end / `aida pr` auto-queue read the new review story's
//! ID out of `aida add` output. The agreed-plus-local display
//! (`Added: STORY-2272 (STORY-HOME-288) - …`) was passed whole to `rel add`
//! and `queue add`, so the story was filed but never linked or queued. The
//! parser now takes exactly one stored ID or refuses.
// trace:BUG-2404 | ai:claude

use super::*;
use crate::pr_lookup::parse_spec_id_from_add_output as parse;
use aida_core::RequirementsStore;

pub(super) const LOCAL: &str = "STORY-B6B1278890774EF993D2EBC327862470-288";

#[test]
fn agreed_plus_local_display_yields_the_stored_local_id() {
    assert_eq!(
        parse(&format!(
            "Added: STORY-2272 ({LOCAL}) - Review PR-3207: fix\n"
        )),
        Some(LOCAL.to_string())
    );
    // ANSI around either part, and a title holding ` - ` and ID-like text.
    assert_eq!(
        parse(&format!(
            "Added: \x1b[1mSTORY-2272\x1b[0m (\x1b[2m{LOCAL}\x1b[0m) - Review PR-9: TASK-1 - BUG-2 (STORY-3)\n"
        )),
        Some(LOCAL.to_string())
    );
}

#[test]
fn supported_single_id_forms_still_parse() {
    // No alias: agreed or canonical node-local only.
    assert_eq!(
        parse("Added: STORY-82 - title\nHint: link via STORY-1\n"),
        Some("STORY-82".into())
    );
    assert_eq!(
        parse(&format!("Added: {LOCAL} - title\n")),
        Some(LOCAL.into())
    );
    // Legacy backend, with a UUID line that must never be read as identity.
    assert_eq!(
        parse("Requirement added successfully!\nUUID: 019e1300-0000-7000-8000-000000000288\nID: \x1b[32mSTORY-77\x1b[0m\n"),
        Some("STORY-77".into())
    );
    // Sanitized intake prints the ID with no title.
    assert_eq!(parse("Added: TASK-5\n"), Some("TASK-5".into()));
    // Both shapes naming the same ID agree.
    assert_eq!(
        parse("Added: STORY-9 - t\nID: STORY-9\n"),
        Some("STORY-9".into())
    );
}

#[test]
fn malformed_ambiguous_or_missing_output_is_refused() {
    for out in [
        "",
        "something unrelated\nwarning: STORY-1 is stale\n",
        // A whole decorated string with no ` (` separator is not one ID.
        "Added: STORY-2272 STORY-HOME-288 - t\n",
        // Unclosed / multi-token alias.
        "Added: STORY-2272 (STORY-HOME-288 - t\n",
        "Added: STORY-2272 (STORY-1 STORY-2) - t\n",
        // A title, not an ID.
        "Added: Review the thing - t\n",
        "Added:  - t\n",
        "ID: not an id\n",
        // Two different IDs.
        "Added: STORY-1 - a\nAdded: STORY-2 - b\n",
        "Added: STORY-1 - a\nID: STORY-2\n",
    ] {
        assert_eq!(parse(out), None, "{out:?}");
    }
}

#[derive(Clone, Copy, PartialEq)]
enum Forge {
    GitHub,
    GitLab,
}

pub(super) struct Opts<'a> {
    forge: Forge,
    add_out: &'a str,
    queue_rc: u8,
    rel_rc: u8,
    /// Seed the store with an already-filed `Review <PR|MR>-42` story whose
    /// stored ID is [`LOCAL`] (an interrupted earlier run).
    existing_story: bool,
}

impl<'a> Opts<'a> {
    pub(super) fn add(add_out: &'a str) -> Self {
        Opts {
            forge: Forge::GitHub,
            add_out,
            queue_rc: 0,
            rel_rc: 0,
            existing_story: false,
        }
    }
}

pub(super) struct Fixture {
    pub(super) _dir: tempfile::TempDir,
    pub(super) repo: std::path::PathBuf,
    log: std::path::PathBuf,
    _forge: crate::test_env::EnvVarsGuard,
    _aida: crate::kernel::test_aida_exe::Guard,
}

impl Fixture {
    /// A real `main..feat` range delivering TASK-77, a fake GitHub or GitLab
    /// forge for change 42, a home-fixture store, and a recording fake `aida`
    /// that prints `add_out` on `add` and exits `rel_rc` / `queue_rc` on
    /// `rel add` / `queue add`. The log keeps every argument intact: args end
    /// in US (0x1f), invocations in RS (0x1e), so a multi-line `--description`
    /// cannot split one call into several records.
    pub(super) fn new(opts: Opts<'_>) -> Self {
        let Opts {
            forge,
            add_out,
            queue_rc,
            rel_rc,
            existing_story,
        } = opts;
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path().join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        git(&repo, &["init", "-q", "-b", "main"]);
        git(&repo, &["commit", "-q", "--allow-empty", "-m", "base"]);
        git(&repo, &["checkout", "-q", "-b", "feat"]);
        git(
            &repo,
            &[
                "commit",
                "-q",
                "--allow-empty",
                "-m",
                "[AI:claude] fix(x): thing (TASK-77)",
            ],
        );
        let (origin_url, noun) = match forge {
            Forge::GitHub => ("https://github.com/acme/widget.git", "PR"),
            Forge::GitLab => ("https://gitlab.com/acme/widget.git", "MR"),
        };
        git(&repo, &["remote", "add", "origin", origin_url]);
        let store_path = repo.join(".aida-store");
        std::fs::create_dir_all(repo.join(".aida")).unwrap();
        std::fs::write(
            repo.join(".aida/config.toml"),
            "store_path = \".aida-store\"\n",
        )
        .unwrap();
        let mut store = RequirementsStore::default();
        if existing_story {
            let mut story =
                aida_core::Requirement::new(format!("Review {noun}-42: thing"), String::new());
            story.spec_id = Some(LOCAL.into());
            story.status = aida_core::RequirementStatus::Approved;
            store.requirements.push(story);
        }
        crate::test_env::home_fixture_backend(&store_path)
            .unwrap()
            .save(&store)
            .unwrap();

        // GitHub answers `pr list` / `pr view`; on GitLab `gh` must never be
        // the forge that resolves the change, so it only fails.
        let gh = dir.path().join("gh");
        crate::test_exec::write_executable(
            &gh,
            match forge {
                Forge::GitHub => "#!/bin/sh\n\
                     case \"$1 $2\" in\n\
                     'pr list') printf '42\\tthing\\thttps://github.com/acme/widget/pull/42\\tfeat\\n' ;;\n\
                     'pr view') printf '{\"state\":\"OPEN\",\"title\":\"thing\",\"baseRefName\":\"main\",\"headRefName\":\"feat\"}\\n' ;;\n\
                     *) exit 1 ;;\n\
                     esac\n",
                Forge::GitLab => "#!/bin/sh\nexit 1\n",
            },
        );
        // `glab api -X GET <path> …`: the list query returns an array, the
        // single-MR read an object.
        let glab = dir.path().join("glab");
        crate::test_exec::write_executable(
            &glab,
            "#!/bin/sh\n\
             case \" $* \" in *\" --include \"*) printf 'HTTP/2.0 200 OK\\n\\n';; esac\n\
             mr='{\"iid\":42,\"web_url\":\"https://gitlab.com/acme/widget/-/merge_requests/42\",\"source_branch\":\"feat\",\"target_branch\":\"main\",\"title\":\"thing\",\"state\":\"opened\",\"sha\":\"deadbeef\"}'\n\
             case \"$4\" in\n\
             'projects/:id/merge_requests') printf '[%s]\\n' \"$mr\" ;;\n\
             'projects/:id/merge_requests/42') printf '%s\\n' \"$mr\" ;;\n\
             *) exit 1 ;;\n\
             esac\n",
        );
        let log = dir.path().join("aida.log");
        let add_out_path = dir.path().join("add.out");
        std::fs::write(&add_out_path, add_out).unwrap();
        let aida = dir.path().join("aida");
        crate::test_exec::write_executable(
            &aida,
            format!(
                "#!/bin/sh\n\
                 for a in \"$@\"; do printf '%s\\037' \"$a\"; done >> '{log}'\n\
                 printf '\\036' >> '{log}'\n\
                 case \"$1 $2\" in\n\
                 'rel add') exit {rel_rc} ;;\n\
                 'queue add') exit {queue_rc} ;;\n\
                 esac\n\
                 if [ \"$1\" = add ]; then cat '{out}'; fi\n",
                log = log.display(),
                out = add_out_path.display()
            ),
        );
        let _forge = crate::test_env::EnvVarsGuard::set(&[
            ("AIDA_TEST_GH_BINARY", gh.to_str().unwrap()),
            ("AIDA_TEST_GLAB_BINARY", glab.to_str().unwrap()),
        ]);
        let _aida = crate::kernel::test_aida_exe::set(aida);
        Fixture {
            _dir: dir,
            repo,
            log,
            _forge,
            _aida,
        }
    }

    /// Run session-end auto-queue; return the outcome and every recorded
    /// `aida` invocation as its exact argv.
    pub(super) fn run(&self) -> (AutoQueueOutcome, Calls) {
        let outcome = try_auto_queue_pr_review_unbumped(
            &self.repo,
            "feat",
            "session-bug-2404",
            AutoQueueOrigin::SessionEnd,
        );
        (outcome, self.calls())
    }

    fn calls(&self) -> Calls {
        let raw = std::fs::read_to_string(&self.log).unwrap_or_default();
        let calls = raw
            .split('\x1e')
            .filter(|rec| !rec.is_empty())
            .map(|rec| {
                rec.strip_suffix('\x1f')
                    .unwrap_or(rec)
                    .split('\x1f')
                    .map(str::to_string)
                    .collect()
            })
            .collect();
        Calls(calls)
    }
}

fn git(repo: &std::path::Path, args: &[&str]) {
    let out = crate::test_git::git_command()
        .current_dir(repo)
        .args(["-c", "user.name=t", "-c", "user.email=t@example.com"])
        .args(args)
        .output()
        .unwrap();
    assert!(out.status.success(), "git {args:?}: {out:?}");
}

#[derive(Debug)]
pub(super) struct Calls(Vec<Vec<String>>);

impl Calls {
    fn with_prefix(&self, prefix: &[&str]) -> Vec<&Vec<String>> {
        self.0
            .iter()
            .filter(|argv| {
                argv.len() >= prefix.len() && argv.iter().zip(prefix).all(|(a, p)| a == p)
            })
            .collect()
    }
    pub(super) fn adds(&self) -> Vec<&Vec<String>> {
        self.with_prefix(&["add"])
    }
    fn has(&self, prefix: &[&str]) -> bool {
        !self.with_prefix(prefix).is_empty()
    }
    fn mentions(&self, needle: &str) -> bool {
        self.0.iter().flatten().any(|a| a.contains(needle))
    }
}

/// The full successful handoff for `id`: one child add printing canonical
/// IDs, the `implements` link to TASK-77 (both directions), and the reviewer
/// queue insertion of exactly `id`.
pub(super) fn assert_filed_linked_queued(
    outcome: &AutoQueueOutcome,
    calls: &Calls,
    id: &str,
    title: &str,
) {
    assert!(
        matches!(outcome.status, AutoQueueStatus::Filed),
        "{}\n{calls:?}",
        outcome.summary
    );
    assert_eq!(outcome.review_spec.as_deref(), Some(id), "{calls:?}");
    let adds = calls.adds();
    assert_eq!(adds.len(), 1, "{calls:?}");
    assert_eq!(
        adds[0].last().map(String::as_str),
        Some("--canonical-ids"),
        "child add must print canonical IDs: {calls:?}"
    );
    assert!(adds[0].iter().any(|a| a == title), "{calls:?}");
    assert!(
        calls.has(&["rel", "add", id, "TASK-77", "--type", "implements"]),
        "{calls:?}"
    );
    assert!(
        calls.has(&["rel", "add", "TASK-77", id, "--type", "implemented-by"]),
        "{calls:?}"
    );
    assert!(
        calls.has(&["queue", "add", id, "--for", "reviewer"]),
        "{calls:?}"
    );
}

#[test]
fn session_end_files_links_and_queues_the_exact_stored_id() {
    let fx = Fixture::new(Opts::add(&format!(
        "Added: STORY-2272 ({LOCAL}) - Review PR-42: thing\nHint: x\n"
    )));
    let (outcome, calls) = fx.run();
    assert_filed_linked_queued(&outcome, &calls, LOCAL, "Review PR-42: thing");
    assert!(!calls.mentions("STORY-2272"), "{calls:?}");
}

#[test]
fn session_end_links_and_queues_every_supported_add_output_form() {
    for (out, id) in [
        // No alias: the agreed ID alone.
        ("Added: STORY-82 - Review PR-42: thing\n".to_string(), "STORY-82"),
        // Canonical node-local ID alone.
        (format!("Added: {LOCAL} - Review PR-42: thing\n"), LOCAL),
        // Legacy backend `ID:` line, colored, with a UUID that is not identity.
        (
            "Requirement added successfully!\nUUID: 019e1300-0000-7000-8000-000000000288\nID: \x1b[32mSTORY-77\x1b[0m\n"
                .to_string(),
            "STORY-77",
        ),
        // ANSI around both parts of the agreed+local display, ID-like title.
        (
            format!("Added: \x1b[1mSTORY-2272\x1b[0m (\x1b[2m{LOCAL}\x1b[0m) - Review PR-42: TASK-1 (STORY-3)\n"),
            LOCAL,
        ),
    ] {
        let fx = Fixture::new(Opts::add(&out));
        let (outcome, calls) = fx.run();
        assert_filed_linked_queued(&outcome, &calls, id, "Review PR-42: thing");
    }
}

#[test]
fn gitlab_mr_files_a_review_mr_story_and_queues_the_exact_stored_id() {
    let fx = Fixture::new(Opts {
        forge: Forge::GitLab,
        ..Opts::add(&format!(
            "Added: STORY-2272 ({LOCAL}) - Review MR-42: thing\n"
        ))
    });
    let (outcome, calls) = fx.run();
    assert_filed_linked_queued(&outcome, &calls, LOCAL, "Review MR-42: thing");
    assert!(outcome.summary.contains("MR-42"), "{}", outcome.summary);
}

#[test]
fn existing_review_story_retry_reuses_its_exact_id_without_a_second_add() {
    for forge in [Forge::GitHub, Forge::GitLab] {
        let fx = Fixture::new(Opts {
            forge,
            existing_story: true,
            // Would surface as a wrong ID if the retry ever re-filed.
            ..Opts::add("Added: STORY-999 - duplicate\n")
        });
        let (outcome, calls) = fx.run();
        assert!(
            matches!(outcome.status, AutoQueueStatus::AlreadyExists),
            "{}\n{calls:?}",
            outcome.summary
        );
        assert_eq!(outcome.review_spec.as_deref(), Some(LOCAL), "{calls:?}");
        assert!(calls.adds().is_empty(), "no second story: {calls:?}");
        // The interrupted run's missing link is repaired, then queued.
        assert!(
            calls.has(&["rel", "add", LOCAL, "TASK-77", "--type", "implements"]),
            "{calls:?}"
        );
        assert!(
            calls.has(&["queue", "add", LOCAL, "--for", "reviewer"]),
            "{calls:?}"
        );
        assert!(!calls.mentions("STORY-999"), "{calls:?}");
    }
}

#[test]
fn queue_failure_is_a_durable_retry_not_a_claimed_queue_or_second_story() {
    let fx = Fixture::new(Opts {
        queue_rc: 1,
        ..Opts::add(&format!("Added: STORY-2272 ({LOCAL}) - r\n"))
    });
    let (outcome, calls) = fx.run();
    assert!(
        matches!(outcome.status, AutoQueueStatus::SkippedNeedsAttention),
        "{}",
        outcome.summary
    );
    assert_eq!(outcome.review_spec.as_deref(), Some(LOCAL));
    assert!(
        outcome.summary.contains("durable retry"),
        "{}",
        outcome.summary
    );
    assert_eq!(calls.adds().len(), 1, "{calls:?}");
}

#[test]
fn link_failure_is_a_durable_retry_and_never_claims_the_queue() {
    let fx = Fixture::new(Opts {
        rel_rc: 1,
        ..Opts::add(&format!("Added: STORY-2272 ({LOCAL}) - r\n"))
    });
    let (outcome, calls) = fx.run();
    assert!(
        matches!(outcome.status, AutoQueueStatus::SkippedNeedsAttention),
        "{}",
        outcome.summary
    );
    assert_eq!(outcome.review_spec.as_deref(), Some(LOCAL));
    assert!(
        outcome.summary.contains("linking it failed") && outcome.summary.contains("durable retry"),
        "{}",
        outcome.summary
    );
    assert_eq!(calls.adds().len(), 1, "{calls:?}");
    assert!(calls.has(&["rel", "add", LOCAL]), "{calls:?}");
    assert!(!calls.has(&["queue", "add"]), "{calls:?}");
}

#[test]
fn unreadable_add_output_refuses_without_linking_or_queueing_a_guess() {
    for out in [
        "Added: STORY-2272 STORY-HOME-288 - r\n",
        "Added: \x1b[1mSTORY-2272 STORY-HOME-288\x1b[0m - r\n",
        "Added: STORY-1 - a\nAdded: STORY-2 - b\n",
        "Added: STORY-1 - a\nID: STORY-2\n",
        "Added: Review the thing - r\n",
        "done\n",
    ] {
        let fx = Fixture::new(Opts::add(out));
        let (outcome, calls) = fx.run();
        assert!(
            matches!(outcome.status, AutoQueueStatus::SkippedNeedsAttention),
            "{out:?}: {}",
            outcome.summary
        );
        assert!(outcome.review_spec.is_none(), "{out:?}");
        assert!(
            outcome.summary.contains("refusing to guess"),
            "{}",
            outcome.summary
        );
        assert_eq!(calls.adds().len(), 1, "{calls:?}");
        assert!(
            !calls.has(&["rel", "add"]) && !calls.has(&["queue", "add"]),
            "{out:?}: {calls:?}"
        );
    }
}

// trace:BUG-3070 | ai:codex
#[cfg(unix)]
mod bug_3070 {
    use super::*;
    use crate::session_start::{preflight_spec_status, PreflightDecision};
    use crate::{handle_session_command, SessionArgs};
    use aida_core::{
        object_store, DatabaseBackend, Requirement, RequirementStatus, RequirementStatus::*,
    };

    const SPEC: &str = "TASK-77";
    const SECOND: &str = "BUG-8";
    const NODE: &str = "STORY-b6b1278890774ef993d2ebc327862470-7";

    fn project(existing_story: bool) -> Option<Fixture> {
        if aida_testkit::test_env::run_path_isolated_test_in_scratch() {
            return None;
        }
        let fx = Fixture::new(Opts::add(
            "Added: STORY-B6B1278890774EF993D2EBC327862470-288 - review\n",
        ));
        let repo = &fx.repo;
        std::env::set_current_dir(repo).unwrap();
        for id in [SECOND, NODE] {
            let subject = format!("change ({id})");
            git(repo, &["commit", "-q", "--allow-empty", "-m", &subject]);
        }
        git(repo, &["update-ref", "refs/remotes/origin/feat", "HEAD"]);
        git(repo, &["checkout", "-q", "main"]);
        let gh = fx._dir.path().join("gh");
        let script = std::fs::read_to_string(&gh).unwrap();
        crate::test_exec::write_executable(&gh, script.replace(
            "case \"$1 $2\" in",
            r#"case " $* " in
                *" --limit 50 "*) echo '[{"number":42,"title":"thing","headRefName":"feat","mergeable":"MERGEABLE","statusCheckRollup":[{"status":"COMPLETED","conclusion":"SUCCESS","name":"build"}]}]'; exit 0 ;;
                *" --limit 101 "*) printf '42\tthing (TASK-77)\thttps://github.com/acme/widget/pull/42\tfeat\tmain\n'; exit 0 ;;
                *"/protection "*) echo 'Branch not protected' >&2; exit 1 ;;
            esac
            case "$1 $2" in"#,
        ));
        let store = repo.join(".aida-store");
        aida_core::git_ops::init(&store).unwrap();
        aida_core::git_ops::configure_user(&store, "fixture", "fixture@example.com").unwrap();
        let backend = crate::test_env::home_fixture_backend(&store).unwrap();
        for id in [SPEC, SECOND, NODE] {
            let mut req = Requirement::new(id.to_owned(), String::new());
            req.spec_id = Some(id.to_uppercase());
            req.status = Approved;
            backend.add_requirement(req).unwrap();
        }

        // The recording child also installs a real story object on add.
        let mut story = Requirement::new("Review PR-42: thing".into(), String::new());
        story.spec_id = Some(LOCAL.into());
        story.status = Approved;
        let staged = object_store::write_object(&fx._dir.path().join("staged"), &story).unwrap();
        let dest = object_store::object_path(&store.join("objects"), LOCAL).unwrap();
        std::fs::create_dir_all(dest.parent().unwrap()).unwrap();
        if existing_story {
            backend.add_requirement(story).unwrap();
        }
        let recorder = fx._dir.path().join("aida");
        let script = std::fs::read_to_string(&recorder).unwrap();
        let install = format!(
            "cp {} {} || exit 1\n",
            crate::cast_recording::shell_quote(staged.to_str().unwrap()),
            crate::cast_recording::shell_quote(dest.to_str().unwrap())
        );
        crate::test_exec::write_executable(
            &recorder,
            script.replace("then cat", &format!("then {install}cat")),
        );
        Some(fx)
    }

    fn check_review(fx: &Fixture, existing: bool) {
        let calls = fx.calls();
        assert_eq!(calls.adds().len(), usize::from(!existing), "{calls:?}");
        assert!(
            calls.has(&["queue", "add", LOCAL, "--for", "reviewer"]),
            "{calls:?}"
        );
        assert!(
            calls.has(&["rel", "add", LOCAL, NODE, "--type", "implements"]),
            "{calls:?}"
        );
        let story = object_store::read_object(&fx.repo.join(".aida-store/objects"), LOCAL).unwrap();
        assert_eq!(story.title, "Review PR-42: thing");
    }

    fn status(fx: &Fixture, id: &str) -> RequirementStatus {
        object_store::read_object(&fx.repo.join(".aida-store/objects"), id)
            .unwrap()
            .status
    }

    fn register(fx: &Fixture, scope: &str) -> crate::SessionLease {
        let tree = fx._dir.path().join("seat");
        git(
            &fx.repo,
            &["worktree", "add", "-q", tree.to_str().unwrap(), "feat"],
        );
        crate::session_harness_worktree_register(
            "old-session",
            tree.to_str().unwrap(),
            None,
            Some("feat"),
            Some(scope),
        )
        .unwrap();
        crate::list_leases(&fx.repo).pop().unwrap()
    }

    fn end_session(existing: bool, reworked: bool) {
        let Some(fx) = project(existing) else {
            return;
        };
        let lease = register(&fx, SPEC);
        assert_eq!(status(&fx, SPEC), InProgress);
        if reworked {
            let backend =
                crate::test_env::home_fixture_backend(&fx.repo.join(".aida-store")).unwrap();
            let mut req = backend.get_requirement_by_spec_id(SPEC).unwrap().unwrap();
            req.status = Approved;
            backend.update_requirement(&req).unwrap();
        }
        let cli = crate::TEST_CLI
            .try_parse_from(["aida", "session", "end", &lease.id, "--yes", "--skip-ci"])
            .unwrap();
        let SessionArgs { inner } = cli.command.registered::<SessionArgs>();
        handle_session_command(&inner).unwrap();
        assert!(crate::list_leases(&fx.repo).is_empty());
        check_review(&fx, existing);
        let actual = status(&fx, SPEC);
        if reworked {
            assert_eq!(actual, Approved);
            assert_eq!(
                preflight_spec_status(SPEC, Some(&actual), false),
                PreflightDecision::AllowAndBump
            );
        } else {
            assert_eq!(actual, InProgress);
        }
        assert_eq!(status(&fx, SECOND), Approved);
        assert_eq!(status(&fx, NODE), Approved);
    }

    #[test]
    fn bug_3070_session_end_files_review_after_rework() {
        end_session(false, true);
    }

    #[test]
    fn bug_3070_session_end_reuses_review_after_rework() {
        end_session(true, true);
    }

    #[test]
    fn bug_3070_session_end_preserves_in_progress() {
        end_session(false, false);
    }

    #[test]
    fn bug_3070_orphan_sweep_claims_review_after_rework() {
        let Some(fx) = project(false) else {
            return;
        };
        assert_eq!(
            crate::collect_open_prs_uncached(&fx.repo).by_branch["feat"]
                .ci_rollup
                .as_deref(),
            Some("pass")
        );
        let lines = crate::sweep_orphaned_reviews(&fx.repo);
        assert!(
            lines
                .iter()
                .any(|line| line.contains("claimed orphaned PR #42 for reviewer")),
            "{lines:?}"
        );
        check_review(&fx, false);
        assert_eq!(status(&fx, SPEC), Approved);
        assert_eq!(status(&fx, SECOND), Approved);
        assert_eq!(status(&fx, NODE), Approved);
    }

    // trace:BUG-3135 | ai:codex
    fn pickup(fx: &Fixture, flags: &[&str]) -> anyhow::Result<()> {
        let argv = ["aida", "queue", "work", "PR-42", "--role", "reviewer"];
        let cli = crate::TEST_CLI.try_parse_from(argv.into_iter().chain(flags.iter().copied()))?;
        let args = cli.command.registered::<crate::queue_cmd::QueueArgs>();
        let root = fx.repo.join(".aida-store");
        crate::queue_cmd::handle_queue_command(&args.inner, &crate::Storage::new(&root), &root)
    }

    fn forge(fx: &Fixture, title: &str, branch: &str, list: &str) {
        let head = crate::resolve_commit_sha(&fx.repo, "feat").unwrap();
        git(&fx.repo, &["update-ref", "refs/pull/42/head", &head]);
        git(
            &fx.repo,
            &[
                "config",
                &format!("url.{}.insteadOf", fx.repo.display()),
                "https://github.com/acme/widget.git",
            ],
        );
        let config = fx.repo.join(".aida/config.toml");
        let toml = "store_path = \".aida-store\"\n[forge]\nprovider = \"github\"\n";
        std::fs::write(config, toml).unwrap();
        let gh = fx._dir.path().join("gh");
        let script = std::fs::read_to_string(&gh).unwrap();
        let responses = format!(
            r#"case "$1 $2 $5" in
            "pr view title,commits") echo '{title}'; exit 0 ;;
            "pr view state,"*) echo '{{"state":"OPEN","title":"thing","headRefName":"{branch}","headRefOid":"{head}","baseRefName":"main"}}'; exit 0 ;;
            "pr list "*) {list} ;;
        esac
        "#
        );
        crate::test_exec::write_executable(
            &gh,
            script.replace("case \" $* \" in", &format!("{responses}case \" $* \" in")),
        );
    }

    const TWO: &str = "change (TASK-77)	change (BUG-8)";

    fn add_task_91(fx: &Fixture) {
        let db = crate::test_env::home_fixture_backend(&fx.repo.join(".aida-store")).unwrap();
        let mut req = Requirement::new("unrelated".into(), String::new());
        req.status = Approved;
        req.spec_id = Some("TASK-91".into());
        db.add_requirement(req).unwrap();
    }

    fn reviewer_row(story: &Requirement) -> String {
        format!("- user_id: u\n  requirement_id: {}\n  position: 0\n  added_by: u\n  added_at: 2026-01-01T00:00:00Z\n  for_role: reviewer\n", story.id)
    }

    #[test]
    fn bug_3135_two_specs() {
        let Some(fx) = project(false) else { return };
        add_task_91(&fx);
        git(&fx.repo, &["branch", "-f", "feat", "feat^"]);
        forge(&fx, TWO, "feat", "");
        git(
            &fx.repo,
            &["update-ref", "refs/remotes/origin/feat", "feat"],
        );
        git(&fx.repo, &["checkout", "-q", "-B", "feat", "main"]);
        git(
            &fx.repo,
            &["commit", "-q", "--allow-empty", "-m", "old (TASK-91)"],
        );
        git(&fx.repo, &["checkout", "-q", "main"]);
        let root = fx.repo.join(".aida-store");
        let staged = fx._dir.path().join("staged");
        let story = object_store::read_object(&staged, LOCAL).unwrap();
        let queue = root.join("registry/queues/u.yaml");
        std::fs::create_dir_all(queue.parent().unwrap()).unwrap();
        let pending = fx._dir.path().join("pending");
        std::fs::write(&pending, reviewer_row(&story)).unwrap();
        let child = fx._dir.path().join("aida");
        let script = std::fs::read_to_string(&child).unwrap();
        let queues = queue.parent().unwrap();
        let saved = queues.with_extension("saved");
        let publish = format!(
            "'queue add') cp '{}' '{}' && mv '{dir}' '{}' && touch '{dir}' || exit 1; ",
            pending.display(),
            queue.display(),
            saved.display(),
            dir = queues.display()
        );
        crate::test_exec::write_executable(&child, script.replace("'queue add')", &publish));
        let err = pickup(&fx, &[]).unwrap_err().to_string();
        assert!(err.contains("review story handoff failed:"), "{err}");
        assert!(err.contains("Not a directory"), "{err}");
        std::fs::remove_file(queues).unwrap();
        std::fs::rename(saved, queues).unwrap();
        let plan = crate::queue_cmd::resolve_queue_work_plan(
            &crate::Storage::new(&root),
            "u",
            Some("PR-42"),
            None,
            false,
            false,
            false,
            None,
        )
        .unwrap();
        assert_eq!(plan.anchor_display, LOCAL);
        assert_eq!(plan.review_target.unwrap().1, 42);
        pickup(&fx, &["--no-launch", "--no-pull"]).unwrap();
        assert_eq!(crate::list_leases(&fx.repo).len(), 1);
        assert_eq!(fx.calls().with_prefix(&["queue", "add"]).len(), 1);
        let calls = fx.calls();
        assert_eq!(calls.with_prefix(&["rel", "add", LOCAL]).len(), 2);
        assert!(calls.mentions("covers 2 specs"));
        for id in [SPEC, SECOND] {
            assert!(calls.has(&["rel", "add", LOCAL, id, "--type", "implements"]));
        }
    }

    // trace:BUG-3135 | ai:codex
    #[test]
    fn bug_3135_branch_status() {
        let Some(fx) = project(false) else { return };
        add_task_91(&fx);
        git(&fx.repo, &["branch", "-f", "feat", "feat^"]);
        git(&fx.repo, &["branch", "task-91-fix", "feat"]);
        forge(&fx, TWO, "task-91-fix", "");
        pickup(&fx, &[]).unwrap_err();
        assert_eq!(fx.calls().adds().len(), 1);
        assert_eq!(status(&fx, "TASK-91"), Approved);
    }

    #[test]
    fn bug_3135_fetch() {
        let Some(fx) = project(false) else { return };
        let remote = fx._dir.path().join("remote");
        let path = remote.to_str().unwrap();
        git(&fx.repo, &["clone", "-q", ".", path]);
        git(&remote, &["checkout", "-q", "origin/feat~2"]);
        git(
            &remote,
            &["commit", "-q", "--allow-empty", "-m", "new (BUG-8)"],
        );
        let head = crate::resolve_commit_sha(&remote, "HEAD").unwrap();
        forge(&fx, TWO, "feat", "");
        let gh = fx._dir.path().join("gh");
        let script = std::fs::read_to_string(&gh).unwrap();
        let old = crate::resolve_commit_sha(&fx.repo, "feat").unwrap();
        crate::test_exec::write_executable(&gh, script.replace(&old, &head));
        git(&fx.repo, &["remote", "set-url", "origin", path]);
        let log = fx._dir.path().join("fetches");
        let upload = format!("echo fetch >> '{}'; git upload-pack", log.display());
        git(&fx.repo, &["config", "remote.origin.uploadpack", &upload]);
        let err = pickup(&fx, &[]).unwrap_err().to_string();
        assert!(
            err.contains("review story handoff failed:")
                && err.contains("missing request head")
                && err.contains(&head),
            "{err}"
        );
        assert!(fx.calls().adds().is_empty());
        assert_eq!(std::fs::read_to_string(&log).unwrap(), "fetch\n");
        git(&remote, &["update-ref", "refs/pull/42/head", "HEAD"]);
        pickup(&fx, &[]).unwrap_err();
        assert_eq!(std::fs::read_to_string(&log).unwrap(), "fetch\nfetch\n");
        let calls = fx.calls();
        assert_eq!(calls.adds().len(), 1);
        assert_eq!(calls.with_prefix(&["rel", "add", LOCAL]).len(), 2);
        for id in [SPEC, SECOND] {
            assert!(calls.has(&["rel", "add", LOCAL, id, "--type", "implements"]));
        }
    }

    #[test]
    fn bug_3135_metadata() {
        let Some(fx) = project(false) else { return };
        forge(&fx, TWO, "feat", "");
        let gh = fx._dir.path().join("gh");
        let script = std::fs::read_to_string(&gh).unwrap();
        let refusal = r#"state,"*) echo permission denied >&2; exit 1;"#;
        crate::test_exec::write_executable(&gh, script.replace(r#"state,"*)"#, refusal));
        let err = pickup(&fx, &[]).unwrap_err().to_string();
        assert!(err.contains("review story handoff failed:"), "{err}");
        assert!(
            err.contains("permission denied") && err.contains("gh pr view 42"),
            "{err}"
        );
        assert!(
            !err.contains("<branch>") && !err.contains("--branch"),
            "{err}"
        );
    }

    #[test]
    fn bug_3135_wrong_number() {
        let Some(fx) = project(false) else { return };
        let list = r#"printf '43	thing	https://github.com/acme/widget/pull/43	feat
'; exit 0"#;
        forge(&fx, TWO, "feat", list);
        let err = pickup(&fx, &[]).unwrap_err().to_string();
        assert!(err.contains("review story unavailable:"), "{err}");
        assert!(err.contains("PR-42") && err.contains("PR-43"), "{err}");
        assert!(fx.calls().adds().is_empty());
        for id in [SPEC, SECOND, NODE] {
            assert_eq!(status(&fx, id), Approved);
        }
    }

    #[test]
    fn bug_3135_title_only() {
        let Some(fx) = project(false) else { return };
        git(&fx.repo, &["checkout", "-q", "-B", "feat", "main"]);
        git(&fx.repo, &["commit", "-q", "--allow-empty", "-m", "change"]);
        git(&fx.repo, &["update-ref", "-d", "refs/remotes/origin/feat"]);
        git(&fx.repo, &["checkout", "-q", "main"]);
        forge(&fx, "TASK-77: change (BUG-8)	change", "feat", "");
        let err = pickup(&fx, &[]).unwrap_err().to_string();
        assert!(err.contains("review story unavailable:"), "{err}");
        assert!(err.contains("the commits of PR-42 name no spec"), "{err}");
        assert!(fx.calls().adds().is_empty());
    }

    #[test]
    fn bug_3135_log() {
        check_held_log(Completed);
    }

    #[test]
    fn bug_3135_log_shelved() {
        check_held_log(NeedsAttention);
    }

    fn check_held_log(status: RequirementStatus) {
        let Some(fx) = project(false) else { return };
        forge(&fx, TWO, "fix/v(2)", "echo unavailable >&2; exit 1");
        let db = crate::test_env::home_fixture_backend(&fx.repo.join(".aida-store")).unwrap();
        let staged = fx._dir.path().join("staged");
        crate::review_watch::bug_3135_check_log(&status.to_string(), |key| {
            if key == "PR-2" {
                let mut story = object_store::read_object(&staged, LOCAL).unwrap();
                story.status = status.clone();
                story.title = "Review PR-2: thing".into();
                db.add_requirement(story).unwrap();
            }
            let mut cmd = std::process::Command::new(crate::test_exec::matching_aida_cli());
            cmd.current_dir(&fx.repo)
                .args(["queue", "work", key, "--role", "reviewer"]);
            Some(cmd)
        });
    }

    #[test]
    fn bug_3135_caller() {
        if aida_testkit::test_env::run_path_isolated_test_in_scratch() {
            return;
        }
        let Some(fx) = project(false) else { return };
        forge(&fx, TWO, "feat", "");
        let lease = register(&fx, "TASK-91");
        add_task_91(&fx);
        let path = crate::leases::lease_path(&fx.repo, &lease.id);
        let hold = crate::punt::hold_signal_path(&fx.repo, &lease.scope);
        std::fs::create_dir_all(hold.parent().unwrap()).unwrap();
        std::fs::write(&hold, r#"{"spec":"TASK-91","branch":"other"}"#).unwrap();
        std::env::set_current_dir(&lease.worktree_path).unwrap();
        let bytes = || [&path, &hold].map(|p| std::fs::read(p).unwrap());
        let before = bytes();
        let err = pickup(&fx, &[]).unwrap_err().to_string();
        assert!(!err.contains("<branch>"), "{err}");
        check_review(&fx, false);
        assert_eq!(bytes(), before);
        assert_eq!(status(&fx, "TASK-91"), Approved);
    }

    #[test]
    fn bug_3135_single() {
        let Some(fx) = project(false) else { return };
        forge(&fx, "change (TASK-77)", "feat", "");
        pickup(&fx, &["--no-launch", "--no-pull"]).unwrap();
        assert!(fx.calls().adds().is_empty());
        assert_eq!(crate::list_leases(&fx.repo).len(), 1);
    }

    #[test]
    fn bug_3135_failed() {
        let Some(fx) = project(false) else { return };
        let list = "printf 'permission denied\ncheck access\n' >&2; exit 1";
        forge(&fx, TWO, "fix/v(2)", list);
        let error = pickup(&fx, &[]).unwrap_err();
        let terminal = error.to_string();
        let (summary, help) = crate::agent_error_summary_help(&terminal);
        let command = "aida pr auto-queue-review --branch 'fix/v(2)'";
        assert_eq!(help.as_deref(), Some(command));
        for line in [terminal.as_str(), summary] {
            assert!(
                line.contains("permission denied") && line.contains("check access"),
                "{line}"
            );
            assert!(
                line.contains(command) && !line.contains("<branch>"),
                "{line}"
            );
        }
    }

    // trace:BUG-3135 | ai:codex
    fn check_held_story(status: RequirementStatus, force: bool) {
        let Some(fx) = project(true) else { return };
        forge(&fx, TWO, "feat", "");
        let root = fx.repo.join(".aida-store");
        let db = crate::test_env::home_fixture_backend(&root).unwrap();
        let mut story = db.get_requirement_by_spec_id(LOCAL).unwrap().unwrap();
        story.status = status;
        db.update_requirement(&story).unwrap();
        let queue = root.join("registry/queues/u.yaml");
        if force {
            std::fs::create_dir_all(queue.parent().unwrap()).unwrap();
            let child = fx._dir.path().join("aida");
            let script = std::fs::read_to_string(&child).unwrap();
            let pending = fx._dir.path().join("pending");
            std::fs::write(&pending, reviewer_row(&story)).unwrap();
            let publish = format!(
                "'queue add') cp '{}' '{}' || exit 1; ",
                pending.display(),
                queue.display()
            );
            crate::test_exec::write_executable(&child, script.replace("'queue add')", &publish));
            pickup(&fx, &["--force", "--no-launch", "--no-pull"]).unwrap();
            check_review(&fx, true);
            assert_eq!(fx.calls().with_prefix(&["queue", "add"]).len(), 1);
            assert_eq!(crate::list_leases(&fx.repo).len(), 1);
            return;
        }
        let err = pickup(&fx, &[]).unwrap_err().to_string();
        assert!(
            err.contains("review story unavailable:")
                && err.contains(&format!("{LOCAL} ({})", story.status))
                && !err.contains("auto-queue-review"),
            "{err}"
        );
        assert!(fx.calls().adds().is_empty());
        assert!(fx.calls().with_prefix(&["queue", "add"]).is_empty());
        assert!(db.queue_users().unwrap().is_empty());
    }

    #[test]
    fn bug_3135_closed() {
        check_held_story(Completed, false);
    }

    #[test]
    fn bug_3135_shelved() {
        check_held_story(NeedsAttention, false);
    }

    #[test]
    fn bug_3135_force_shelved() {
        check_held_story(NeedsAttention, true);
    }

    #[test]
    fn bug_3135_preview() {
        let Some(fx) = project(false) else { return };
        forge(&fx, TWO, "feat", "");
        for flag in ["--dry-run", "--list-sessions"] {
            pickup(&fx, &[flag]).unwrap_err();
            assert!(fx.calls().adds().is_empty());
        }
    }

    #[test]
    fn bug_3070_auto_queue_review_claims_both_specs() {
        let Some(fx) = project(false) else {
            return;
        };
        let cli = crate::TEST_CLI
            .try_parse_from(["aida", "pr", "auto-queue-review", "--branch", "feat"])
            .unwrap();
        let args = cli.command.registered::<crate::pr_cmd::PrArgs>();
        crate::pr_cmd::handle_pr_command(&args.inner).unwrap();
        check_review(&fx, false);
        assert_eq!(status(&fx, SPEC), InProgress);
        assert_eq!(status(&fx, SECOND), InProgress);
    }
}
