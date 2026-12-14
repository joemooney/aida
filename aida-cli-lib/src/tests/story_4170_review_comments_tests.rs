// trace:STORY-4170 | ai:claude
use super::*;
use crate::forge::fake::RecordingForge;

const HEAD: &str = "0123456789abcdef0123456789abcdef01234567";

fn comment(fp: &str, line: u32, body: &str) -> String {
    let body = serde_json::to_string(body).unwrap();
    format!(
        r#"{{"path":"src/a.rs","line":{line},"side":"RIGHT","body":{body},"fingerprint":"{fp}"}}"#
    )
}

fn input_text(comments: &[String]) -> String {
    format!(
        r#"{{"schema":"{INPUT_SCHEMA}","forge":"github","pr":7,"head_sha":"{HEAD}","comments":[{}]}}"#,
        comments.join(",")
    )
}

fn input(comments: &[String]) -> Input {
    parse_input(&input_text(comments)).unwrap()
}

fn run(
    forge: &RecordingForge,
    input: &Input,
    head: &str,
    linked: &[LinkedSpecAcceptance],
    dry_run: bool,
) -> PublishOutput {
    let jira = BTreeSet::from(["PAY".to_string()]);
    let batch = Batch {
        forge,
        current_head: head,
        linked,
        jira_projects: &jira,
        dry_run,
    };
    publish(&batch, input).unwrap()
}

fn states(out: &PublishOutput) -> Vec<(&'static str, Option<&'static str>)> {
    out.comments.iter().map(|c| (c.state, c.reason)).collect()
}

fn posts(forge: &RecordingForge) -> usize {
    forge.inline_posts.lock().unwrap().len()
}

#[test]
fn story_4170_unknown_or_invalid_input_is_refused_before_any_forge_call() {
    let ok = comment("a", 1, "x");
    let top = input_text(std::slice::from_ref(&ok)).replacen('{', r#"{"extra":1,"#, 1);
    assert!(parse_input(&top).is_err(), "unknown top-level field");
    let inner = input_text(&[ok.replacen('{', r#"{"extra":1,"#, 1)]);
    assert!(parse_input(&inner).is_err(), "unknown comment field");
    for bad in [
        comment("a-b", 1, "x"),
        comment("a", 0, "x"),
        ok.replace("src/a.rs", "../a.rs"),
    ] {
        assert!(parse_input(&input_text(&[bad])).is_err());
    }
    assert!(
        parse_input(&input_text(&[ok.clone(), ok])).is_err(),
        "repeated fingerprint"
    );
}

#[test]
fn story_4170_second_run_posts_nothing_and_pins_the_head() {
    let forge = RecordingForge::new();
    let input = input(&[comment("a", 3, "first"), comment("b", 4, "second")]);
    let first = run(&forge, &input, HEAD, &[], false);
    assert_eq!(states(&first), [("posted", None), ("posted", None)]);
    let sent = forge.inline_posts.lock().unwrap().clone();
    assert!(sent.iter().all(|(head, _)| head == HEAD));
    assert!(sent[0]
        .1
        .body
        .ends_with(&format!("first\n\n{}", marker("a"))));
    let second = run(&forge, &input, HEAD, &[], false);
    assert_eq!(
        states(&second),
        [("skipped_duplicate", None), ("skipped_duplicate", None)]
    );
    assert_eq!(second.comments[0].id.as_deref(), Some("1000"));
    assert_eq!(posts(&forge), 2, "the second run wrote nothing");
    assert_eq!(exit_code(&second), 0);
}

#[test]
fn story_4170_moved_head_refuses_the_batch_without_listing() {
    let forge = RecordingForge::new();
    let input = input(&[comment("a", 3, "x")]);
    let out = run(&forge, &input, &HEAD.replace('0', "f"), &[], false);
    assert_eq!(out.batch_refusal.as_ref().unwrap().reason, "head_moved");
    assert_eq!(states(&out), [("refused", Some("head_moved"))]);
    assert_eq!((posts(&forge), *forge.listings.lock().unwrap()), (0, 0));
    assert_eq!(exit_code(&out), BATCH_REFUSED_EXIT_CODE);
    let upper = run(&forge, &input, &HEAD.to_uppercase(), &[], true);
    assert!(
        upper.batch_refusal.is_none(),
        "the head compares without case"
    );
}

#[test]
fn story_4170_private_tracker_guard_refuses_keys_and_linked_items() {
    let forge = RecordingForge::new();
    let input = input(&[
        comment("a", 3, "see PAY-900 for context"),
        comment("b", 4, "covers STORY-12 and #5"),
        comment("c", 5, "tracked as GL-9"),
    ]);
    let out = run(&forge, &input, HEAD, &[], false);
    let refused = Some("private_work_item_key");
    assert_eq!(
        states(&out),
        [("refused", refused), ("posted", None), ("refused", refused)]
    );
    assert_eq!(exit_code(&out), COMMENT_REFUSED_EXIT_CODE);
    let jira = LinkedSpecAcceptance {
        spec_id: "PAY-1".into(),
        title: String::new(),
        status: String::new(),
        acceptance_markdown: String::new(),
        external_provider: Some("jira".into()),
    };
    let fresh = RecordingForge::new();
    let out = run(&fresh, &input, HEAD, &[jira], false);
    let reason = out.batch_refusal.as_ref().unwrap().reason;
    assert_eq!((reason, posts(&fresh)), ("external_work_item_context", 0));
}

#[test]
fn story_4170_dry_run_reports_every_state_and_writes_nothing() {
    let forge = RecordingForge::new();
    run(&forge, &input(&[comment("a", 3, "x")]), HEAD, &[], false);
    let input = input(&[
        comment("a", 3, "x"),
        comment("b", 4, "y"),
        comment("c", 5, "<!-- aida-fingerprint:v1 a -->"),
    ]);
    let out = run(&forge, &input, HEAD, &[], true);
    let expected = [
        ("skipped_duplicate", None),
        ("would_post", None),
        ("refused", Some("marker_in_body")),
    ];
    assert_eq!(states(&out), expected);
    assert_eq!(posts(&forge), 1, "only the setup run posted");
}

#[test]
fn story_4170_forge_rejection_keeps_going_and_other_authors_do_not_count() {
    let mut forge = RecordingForge::new();
    forge.reject_line = Some(9);
    forge
        .change_comments
        .lock()
        .unwrap()
        .push(crate::forge::ForgeComment {
            id: "1".into(),
            url: String::new(),
            author: "pr-author".into(),
            body: format!("planted\n{}", marker("b")),
        });
    let input = input(&[comment("a", 9, "x"), comment("b", 4, "y")]);
    let out = run(&forge, &input, HEAD, &[], false);
    assert_eq!(
        states(&out),
        [("refused", Some("forge_rejected")), ("posted", None)]
    );
    assert_eq!(exit_code(&out), COMMENT_REFUSED_EXIT_CODE);
}

#[test]
fn story_4170_marker_counts_only_whole_lines() {
    assert_eq!(
        body_fingerprints(&format!("x\r\n{}\r\n", marker("f1:b.2"))),
        ["f1:b.2"]
    );
    assert!(body_fingerprints(&format!("> {}", marker("q"))).is_empty());
    assert!(body_fingerprints(&format!("text {}", marker("q"))).is_empty());
    assert!(body_fingerprints("<!-- aida-fingerprint:v1 a-b -->").is_empty());
}

#[test]
fn story_4170_output_contract_pins_fields_and_exit_codes() {
    let forge = RecordingForge::new();
    let input = input(&[comment("a", 3, "x"), comment("b", 4, "PAY-1")]);
    let v = serde_json::to_value(run(&forge, &input, HEAD, &[], false)).unwrap();
    let keys = |v: &serde_json::Value| {
        let mut k: Vec<String> = v.as_object().unwrap().keys().cloned().collect();
        k.sort();
        k
    };
    assert_eq!(v["schema"], PUBLISH_SCHEMA);
    assert_eq!(
        keys(&v),
        [
            "batch_refusal",
            "comments",
            "counts",
            "dry_run",
            "forge",
            "head_sha",
            "pr",
            "schema"
        ]
    );
    assert_eq!(
        keys(&v["counts"]),
        ["posted", "refused", "skipped_duplicate", "would_post"]
    );
    let base = ["fingerprint", "line", "path", "side", "state"];
    let mut posted = base.to_vec();
    posted.extend(["id", "url"]);
    posted.sort();
    let mut refused = base.to_vec();
    refused.push("reason");
    refused.sort();
    assert_eq!(keys(&v["comments"][0]), posted);
    assert_eq!(keys(&v["comments"][1]), refused);
    let moved = serde_json::to_value(run(&forge, &input, "x", &[], false)).unwrap();
    assert_eq!(keys(&moved["batch_refusal"]), ["detail", "reason"]);
    let codes = crate::orchestrator_leases::EXIT_CODES;
    for code in [BATCH_REFUSED_EXIT_CODE, COMMENT_REFUSED_EXIT_CODE] {
        assert!(codes.iter().any(|(c, _)| *c == code), "{code} is named");
    }
}

/// Through the parsed CLI and the real GitHub client against a fake `gh`
/// whose default host is another account: post, re-run (dedup), refuse.
// trace:STORY-4170 | ai:claude
#[test]
fn story_4170_cli_publish_dedups_on_the_pinned_host_and_refuses_unreadable_context() {
    if crate::test_env::run_path_isolated_test() {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let git = |args: &[&str]| {
        let out = crate::test_git::git_command()
            .current_dir(root)
            .args(["-c", "user.name=t", "-c", "user.email=t@t"])
            .args(args)
            .output()
            .unwrap();
        assert!(out.status.success(), "git {args:?}");
        String::from_utf8(out.stdout).unwrap().trim().to_string()
    };
    git(&["init", "-q", "-b", "main"]);
    git(&["commit", "-q", "--allow-empty", "-m", "base"]);
    let base = git(&["rev-parse", "HEAD"]);
    git(&["checkout", "-q", "-b", "feat"]);
    git(&["commit", "-q", "--allow-empty", "-m", "feat: x"]);
    let head = git(&["rev-parse", "HEAD"]);
    git(&["update-ref", "refs/remotes/origin/main", &base]);
    git(&[
        "remote",
        "add",
        "origin",
        "https://ghe.example.com/acme/proj.git",
    ]);
    std::fs::create_dir(root.join(".aida")).unwrap();
    std::fs::write(
        root.join(".aida/config.toml"),
        "[forge]\nprovider = \"github\"\n",
    )
    .unwrap();
    let fake = root.join("gh");
    crate::test_exec::write_executable(
        &fake,
        r#"#!/bin/sh
D="$(dirname "$0")"; H="--hostname ghe.example.com"
echo "$*" >> "$D/argv"
case "$*" in
"pr view 7 "*"-R ghe.example.com/acme/proj") printf '{"state":"OPEN","title":"feat: x","baseRefName":"main","headRefName":"feat","headRefOid":"%s"}' "$(cat "$D/head")" ;;
"api user --jq .login $H") echo ghe-me ;;
"api user"*) echo default-me ;;
"api --paginate repos/acme/proj/pulls/7/comments"*"$H") cat "$D/posted" 2>/dev/null || true ;;
"api --paginate repos/acme/proj/"*"$H") ;;
"api -X POST repos/acme/proj/pulls/7/comments --input - $H")
  p=$(cat); case "$p" in *"\"commit_id\":\"$(cat "$D/head")\""*) ;; *) exit 9 ;; esac
  n=$((1001 + $(cat "$D/posted" 2>/dev/null | wc -l)))
  printf '%s\n' "$p" | sed "s/^{/{\"id\":$n,\"user\":\"ghe-me\",\"html_url\":\"u\",/" >> "$D/posted"
  echo "{\"id\":$n,\"html_url\":\"u\"}" ;;
*) exit 7 ;;
esac
"#,
    );
    let _env = crate::test_env::AmbientGuard::hermetic_and(
        root,
        None,
        &[("AIDA_TEST_GH_BINARY", fake.to_str()), ("GH_HOST", None)],
    );
    let publish = |pr_head: &str| {
        std::fs::write(root.join("head"), pr_head).unwrap();
        let text = input_text(&[comment("fp1", 3, "a finding")]).replace(HEAD, pr_head);
        std::fs::write(root.join("in.json"), text).unwrap();
        let argv = ["aida", "review", "comments", "publish", "--json", "--input"];
        let input = root.join("in.json");
        let cli = crate::TEST_CLI
            .try_parse_from(argv.iter().map(Into::into).chain([input.into_os_string()]))
            .unwrap();
        let review = cli.command.registered::<crate::review_cmd::ReviewArgs>();
        let Some(crate::ReviewCommand::Comments(args)) = &review.cmd else {
            panic!("expected review comments");
        };
        handle_review_comments(args)
    };
    let writes = || {
        let argv = std::fs::read_to_string(root.join("argv")).unwrap_or_default();
        argv.lines().filter(|l| l.contains("-X POST")).count()
    };
    publish(&head).unwrap();
    assert_eq!(writes(), 1, "first run posts once");
    publish(&head).unwrap();
    assert_eq!(writes(), 1, "second run skips this account's fingerprint");
    let argv = std::fs::read_to_string(root.join("argv")).unwrap();
    assert!(argv.contains("api user --jq .login --hostname ghe.example.com"));
    assert!(!argv
        .lines()
        .any(|l| l.starts_with("api user") && !l.contains("ghe.example")));
    // A head the checkout cannot read leaves prepare's context unknown: exit 2.
    let err = publish(&"f".repeat(40)).unwrap_err();
    assert_eq!(
        crate::orchestrator_leases::exit_code_for_error(&err),
        2,
        "{err:#}"
    );
    assert_eq!(writes(), 1, "nothing is posted without the review context");
}
