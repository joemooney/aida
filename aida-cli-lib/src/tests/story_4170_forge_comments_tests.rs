// trace:STORY-4170 | ai:claude
//! The real GitHub client against a fake `gh` whose default host is another
//! account.
use super::*;

const FAKE_GH: &str = r#"#!/bin/sh
D="$(dirname "$0")"; echo "$*" >> "$D/argv"
json() {
  if [ -n "${CLICOLOR_FORCE:-}${GH_FORCE_TTY:-}" ]; then esc=$(printf '\033')
    printf '%s\n' "$1" | sed "s/\(\"[^\"]*\"\|[0-9][0-9]*\)/${esc}[32m&${esc}[0m/g"
  else printf '%s\n' "$1"; fi
}
mode=$(cat "$D/mode" 2>/dev/null)
case "$*" in
"pr view 7 "*) oid=',"headRefOid":"0123456789abcdef0123456789abcdef01234567"'
  case "$mode" in no-title) title= ;; numeric-title) title=',"title":7' ;; *) title=',"title":"Topic"' ;; esac
  if [ "$(grep -c '^pr view' "$D/argv")" = 2 ]; then
    case "$mode" in moved*) oid=',"headRefOid":"0000000000000000000000000000000000000000"' ;; head-error) exit 7 ;; no-oid) oid= ;; esac
  fi
  printf '{"state":"OPEN","baseRefName":"main","headRefName":"topic"%s%s}\n' "$title" "$oid" ;;
"api user --jq "*) echo true ;;
"api user --hostname ghe.example.com")
  if [ -f "$D/login" ]; then cat "$D/login"; else echo '{"login":"ghe-me"}'; fi ;;
"api user --hostname github.com") if [ "$mode" = login ]; then exit 7; else echo '{"login":"default-me"}'; fi ;;
"api repos/"*)
  k=$(printf %s "$2" | tr '/?&=' '____')
  case "$mode:$k" in
  list:*) exit 7 ;;
  again:*pulls_7_comments*page_1|moved-duplicate:*pulls_7_comments*page_1)
    grep -q 'aida-fingerprint:v1 f' "$D/stdin" || exit 7
    printf '%s\n' '[{"id":1001,"user":{"login":"default-me"},"body":"finding\n\n<!-- aida-fingerprint:v1 f -->"}]'
    exit ;;
  esac
  if [ -f "$D/endless" ] && [ "$(wc -l < "$D/argv")" -le 150 ]; then json '[{"id":9}]'
  elif [ -f "$D/$k.fail" ]; then echo 'gh: Server Error (HTTP 500)' >&2; exit 1
  elif [ -f "$D/$k" ]; then json "$(cat "$D/$k")"; else json '[]'; fi ;;
"api -X POST "*) cat > "$D/stdin"; [ -n "${GH_DEBUG+x}" ] && touch "$D/debug"
  case "$(cat "$D/post")" in
  ok) case "$*" in *" --include "*) printf 'HTTP/2.0 201 Created\nContent-Type: application/json\r\n\r\n' ;; esac
    json '{"id":1001,"html_url":"https://x/1001"}' ;;
  502) printf 'HTTP/2.0 502 Bad Gateway\r\n\r\n'; echo 'gh: upstream reported HTTP 422' >&2; exit 1 ;;
  422) printf 'HTTP/2.0 422 Unprocessable Entity\n\n'; echo 'gh: Failed (HTTP 422)' >&2; exit 1 ;;
  garbled) touch "$D/stored"; printf 'HTTP/2.0 201 Created\n\n<html>\n' ;;
  *) echo "gh: $(cat "$D/post")" >&2; exit 1 ;; esac ;;
*) exit 7 ;;
esac
"#;
const HEAD: &str = "0123456789abcdef0123456789abcdef01234567";

fn fixture(test: impl FnOnce(&Path, GitHubForge)) {
    fixture_at("https://ghe.example.com/acme/proj.git", test);
}

fn fixture_at(origin: &str, test: impl FnOnce(&Path, GitHubForge)) {
    if crate::test_env::run_path_isolated_test() {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let root = &dir.path().join("project");
    std::fs::create_dir(root).unwrap();
    for args in [&["init", "-q"][..], &["remote", "add", "origin", origin]] {
        let mut git = crate::test_git::git_command();
        assert!(git.current_dir(root).args(args).status().unwrap().success());
    }
    crate::test_exec::write_executable(&root.join("gh"), FAKE_GH);
    let gh = root.join("gh");
    let bin = ("AIDA_TEST_GH_BINARY", gh.to_str());
    let repo = ("GH_REPO", Some("h.io/x/y"));
    let pins = [
        bin,
        ("AIDA_TEST_GLAB_BINARY", Some("/bin/false")),
        ("GH_HOST", None),
        ("XDG_CONFIG_HOME", dir.path().to_str()),
        repo,
        ("GH_DEBUG", Some("api")),
        ("CLICOLOR_FORCE", Some("1")),
        ("GH_FORCE_TTY", Some("1")),
    ];
    let _env = crate::test_env::AmbientGuard::hermetic_and(root, None, &pins);
    test(root, GitHubForge::for_review(root).unwrap());
}

fn set(root: &Path, name: &str, text: &str) {
    std::fs::write(root.join(name), text).unwrap();
}

fn argv(root: &Path) -> Vec<String> {
    let text = std::fs::read_to_string(root.join("argv")).unwrap_or_default();
    text.lines().map(String::from).collect()
}

fn pr() -> ChangeRef {
    let (url, branch, base) = (String::new(), "feat".into(), "main".into());
    ChangeRef {
        id: 7,
        url,
        branch,
        base,
        title: None,
    }
}

fn post(forge: &dyn Forge, body: &str) -> Result<PostedComment> {
    let (path, side) = ("src/a.rs".into(), "RIGHT".into());
    let comment = InlineComment {
        path,
        line: 3,
        side,
        body: body.into(),
    };
    forge.post_inline_comment(&pr(), HEAD, &comment)
}

#[test]
fn story_4170_login_listing_and_post_use_the_pinned_host_and_repo() {
    fixture(|root, forge| {
        set(root, "post", "ok");
        assert_eq!(forge.comment_author_login().unwrap(), "ghe-me");
        assert!(forge.list_change_comments(&pr()).unwrap().is_empty());
        post(&forge, "x").unwrap();
        let argv = argv(root);
        assert_eq!(argv.len(), 5, "{argv:?}");
        for l in &argv {
            assert!(l.ends_with("--hostname ghe.example.com"), "{l}");
            assert!(l.starts_with("api user") || l.contains(" repos/acme/proj/"));
        }
    });
    fixture_at("git@github.com:acme/proj.git", |root, forge| {
        set(root, "post", "ok");
        assert_eq!(forge.comment_author_login().unwrap(), "default-me");
        post(&forge, "x").unwrap();
        let calls = argv(root);
        assert_eq!(calls.len(), 2);
        assert!(calls.iter().all(|l| l.ends_with("--hostname github.com")));
    });
}

#[test]
fn story_4170_post_sends_the_body_on_stdin_and_types_its_failures() {
    fixture(|root, forge| {
        set(root, "post", "ok");
        let posted = post(&forge, "secret finding").unwrap();
        assert_eq!(posted.id, "1001");
        assert_eq!(posted.url, "https://x/1001");
        let stdin: serde_json::Value =
            serde_json::from_slice(&std::fs::read(root.join("stdin")).unwrap()).unwrap();
        assert_eq!(stdin["body"], "secret finding");
        assert_eq!(stdin["commit_id"], HEAD);
        assert_eq!(stdin["path"], "src/a.rs");
        assert_eq!(stdin["line"], 3);
        assert_eq!(stdin["side"], "RIGHT");
        let args = argv(root);
        let endpoint = args[0].split_whitespace().nth(3).unwrap();
        assert_eq!(endpoint, "repos/acme/proj/pulls/7/comments");
        assert!(argv(root).iter().all(|l| !l.contains("secret")));
        let failure = |mode: &str| {
            set(root, "post", mode);
            let err = post(&forge, "x").unwrap_err();
            let text = format!("{err:#}");
            match err.downcast::<InlinePostFailure>().expect(&text) {
                InlinePostFailure::Rejected(_) => ("rejected", text),
                InlinePostFailure::OutcomeUnknown(_) => ("unknown", text),
            }
        };
        assert_eq!(failure("502").0, "unknown");
        let (kind, text) = failure("422");
        assert_eq!(kind, "rejected");
        assert!(text.contains("Failed (HTTP 422)"), "{text}");
        assert_eq!(failure("Failed (HTTP 422)").0, "unknown");
        assert!(!root.join("debug").exists(), "gh saw GH_DEBUG");
        assert_eq!(failure("garbled").0, "unknown");
        assert!(root.join("stored").exists());
    });
}

#[test]
fn story_4170_p3a2_post_start_error_preserves_errno() {
    fixture(|root, forge| {
        let gh = root.join("gh");
        std::fs::remove_file(&gh).unwrap();
        std::os::unix::fs::symlink("gh", &gh).unwrap();
        let err = post(&forge, "x").unwrap_err();
        assert!(!err.is::<InlinePostFailure>(), "{err:#}");
        assert!(err.to_string().contains("could not invoke"), "{err:#}");
        let cause = err.chain().nth(1).unwrap();
        let cause = cause.downcast_ref::<std::io::Error>().unwrap();
        assert_eq!(cause.raw_os_error(), Some(libc::ELOOP));
    });
}

#[test]
fn story_4170_p3a2_post_reader_error_is_unknown() {
    use crate::bounded_process::test_hooks::FAIL_STDERR_SPAWN;
    use std::sync::atomic::Ordering::Relaxed;

    fixture(|_, forge| {
        FAIL_STDERR_SPAWN.store(b'p', Relaxed);
        let err = post(&forge, "x").unwrap_err();
        assert_eq!(FAIL_STDERR_SPAWN.load(Relaxed), 0, "injection did not fire");
        let failure = err.downcast::<InlinePostFailure>().unwrap();
        assert!(matches!(failure, InlinePostFailure::OutcomeUnknown(_)));
    });
}

#[test]
fn story_4170_without_a_pin_every_comment_call_refuses_before_gh() {
    fixture(|root, _| {
        set(root, "post", "ok");
        let forge = GitHubForge::new(root);
        assert!(forge.comment_author_login().is_err());
        assert!(forge.list_change_comments(&pr()).is_err());
        assert!(post(&forge, "x").is_err());
        assert!(argv(root).is_empty(), "{:?}", argv(root));
    });
}

#[test]
fn story_4170_a_hostless_or_malformed_pin_refuses_before_gh() {
    for origin in [
        "git@ghe.example.com:acme/proj.git",
        "https://ghe.example.com:8443/acme/proj.git",
        "ssh://git@ghe.example.com:2222/acme/proj.git",
        "git@gha:a/b.git",
        "https://h.io/a/{repo}.git",
    ] {
        fixture_at(origin, |root, forge| {
            set(root, "post", "ok");
            let list = forge.list_change_comments(&pr()).map(drop);
            let login = forge.comment_author_login().map(drop);
            for result in [login, post(&forge, "x").map(drop), list] {
                let err = result.expect_err(origin);
                if !origin.contains("{repo}") {
                    let remedy = "set origin to the https URL of the repository";
                    assert!(err.to_string().contains(remedy), "{origin}: {err}");
                }
            }
            assert!(argv(root).is_empty(), "{origin}: {:?}", argv(root));
        });
    }
}

#[test]
fn story_4170_listing_joins_pages_and_refuses_bad_pages() {
    fixture(|root, forge| {
        let page = |key: &str, body: &str| {
            let key = format!("repos_acme_proj_{key}");
            set(root, &key, body);
            root.join(key)
        };
        let first = "pulls_7_comments_per_page_100_page_1";
        let second = "pulls_7_comments_per_page_100_page_2";
        let review = "pulls_7_reviews_per_page_100_page_1";
        let issue = "issues_7_comments_per_page_100_page_1";
        for (i, key) in [first, second, issue, review].into_iter().enumerate() {
            let id = i + 1;
            let body = format!(r#"[{{"id":{id},"user":{{"login":"me"}}}}]"#);
            page(key, &body);
        }
        let all = forge.list_change_comments(&pr()).unwrap();
        let kinds = [
            "review_thread",
            "review_thread",
            "issue_comment",
            "review_body",
        ];
        assert_eq!(all.len(), kinds.len());
        for (i, (c, kind)) in all.iter().zip(kinds).enumerate() {
            assert_eq!(c.id, (i + 1).to_string());
            assert_eq!((c.kind, c.author.as_str()), (kind, "me"));
        }
        let failed = page(&format!("{second}.fail"), "");
        let err = forge.list_change_comments(&pr()).unwrap_err();
        assert!(format!("{err:#}").contains("page=2"), "{err:#}");
        std::fs::remove_file(failed).unwrap();
        for (body, reason) in [
            ("not json", "unreadable listing"),
            ("[{}]", "comment has no id"),
            (r#"[{"id":1,"body":false}]"#, "non-text field"),
            (r#"[{"id":1,"html_url":0}]"#, "non-text field"),
            (r#"[{"id":1,"user":{"login":[]}}]"#, "non-text field"),
            (r#"[{"id":1,"user":"me"}]"#, "non-object user"),
        ] {
            page(review, body);
            let err = forge.list_change_comments(&pr()).unwrap_err();
            assert!(format!("{err:#}").contains(reason), "{err:#}");
        }
        page(review, r#"[{"id":4,"body":null,"user":null}]"#);
        let comments = forge.list_change_comments(&pr()).unwrap();
        assert_eq!((&*comments[3].body, &*comments[3].author), ("", ""));
    });
}

#[test]
fn story_4170_listing_stops_at_page_101() {
    fixture(|root, forge| {
        set(root, "endless", "");
        let err = forge.list_change_comments(&pr()).unwrap_err();
        assert!(err.to_string().contains("more than 100 pages"), "{err:#}");
        assert_eq!(argv(root).len(), 101);
    });
}

#[test]
fn story_4170_recording_forge_retains_only_stored_posts() {
    let mut forge = fake::RecordingForge::new();
    let posted = post(&forge, "normal").unwrap();
    forge.reject_line = Some(3);
    let err = post(&forge, "rejected").unwrap_err();
    let failure = err.downcast::<InlinePostFailure>().unwrap();
    assert!(matches!(failure, InlinePostFailure::Rejected(_)));
    assert_eq!(forge.list_change_comments(&pr()).unwrap().len(), 1);
    forge.reject_line = None;
    forge.unknown_line = Some(3);
    let err = post(&forge, "unknown").unwrap_err();
    let failure = err.downcast::<InlinePostFailure>().unwrap();
    assert!(matches!(failure, InlinePostFailure::OutcomeUnknown(_)));
    let listed = forge.list_change_comments(&pr()).unwrap();
    assert_eq!(listed.len(), 2);
    assert_eq!(listed[0].id, posted.id);
    assert_eq!(listed[1].body, "unknown");
}

#[test]
fn story_4170_login_requires_a_nonblank_json_string() {
    fixture(|root, forge| {
        for login in ["true", r#""""#, r#""  ""#, "null", "garbled"] {
            let reply = format!(r#"{{"login":{login}}}"#);
            set(root, "login", &reply);
            assert!(forge.comment_author_login().is_err(), "{reply}");
        }
        set(root, "login", "{}");
        assert!(forge.comment_author_login().is_err());
        set(root, "login", r#"{"login":"ghe-me"}"#);
        assert_eq!(forge.comment_author_login().unwrap(), "ghe-me");
    });
}

#[test]
fn story_4170_publish_command() {
    use crate::review_comments::handle;
    use crate::review_comments_args::ReviewCommentsCommand::Publish;
    use serde_json::{json, Value};
    fixture_at("https://github.com/acme/proj.git", |root, _| {
        crate::test_git::commit_fixture(root);
        let cfg = root.parent().unwrap();
        std::fs::create_dir(cfg.join("aida")).unwrap();
        set(cfg, "aida/review-work-items.toml", "enabled = false");
        set(root, "post", "ok");
        for (case, code, posts, heads, count) in [
            ("invalid", 2, 0, 0, ""),
            ("missing", 1, 0, 0, ""),
            ("login", 1, 0, 1, ""),
            ("list", 1, 0, 1, ""),
            ("no-title", 1, 0, 1, ""),
            ("numeric-title", 1, 0, 1, ""),
            ("no-oid", 1, 0, 2, ""),
            ("control-path", 2, 0, 0, ""),
            ("head-error", 1, 0, 2, ""),
            ("moved", 42, 0, 2, "refused"),
            ("first", 0, 1, 2, "posted"),
            ("again", 0, 0, 1, "skipped_duplicate"),
            ("moved-duplicate", 42, 0, 2, "refused"),
            ("dry", 0, 0, 1, "would_post"),
            ("private", 43, 1, 2, "posted"),
        ] {
            set(root, "mode", case);
            set(root, "argv", "");
            let comment = |fp, line, body| json!({"fingerprint":fp,"line":line,"body":body,"side":"RIGHT","path":"file"});
            let mut comments = vec![comment("f", 1, "finding")];
            match case {
                "private" => comments.push(comment("g", 2, "PAY-1")),
                "moved-duplicate" => comments.push(comment("g", 2, "finding")),
                "control-path" => comments[0]["path"] = json!("../\u{1b}[31mfile"),
                _ => {}
            }
            let data = json!({"schema":"aida.review.comments.input/v1","forge":"github","pr":7,"head_sha":HEAD,"external_work_items":[],"comments":comments});
            let input = root.join("input");
            match case {
                "invalid" => set(root, "input", "!"),
                "missing" => std::fs::remove_file(&input).unwrap(),
                _ => set(root, "input", &data.to_string()),
            }
            let cmd = Publish {
                input,
                dry_run: case == "dry",
                json: true,
            };
            let mut output = Vec::new();
            let result = handle(&cmd, &mut output);
            let exit = crate::orchestrator_leases::exit_code_for_error;
            assert_eq!(result.as_ref().err().map_or(0, exit), code, "{case}");
            let err = result.err().map(|err| err.to_string()).unwrap_or_default();
            let calls = argv(root).join("\n");
            assert_eq!(calls.matches("pr view").count(), heads, "{case}");
            assert_eq!(calls.matches("-X POST").count(), posts, "{case}");
            if code == 1 && heads > 0 {
                assert!(err.starts_with("nothing was posted"), "{err}");
            }
            if matches!(case, "no-title" | "numeric-title" | "no-oid") {
                assert!(err.contains("the pull request data is incomplete"), "{err}");
                assert!(heads == 2 || argv(root).len() == 1, "{calls}");
            }
            assert!(!err.contains('\u{1b}'), "{err:?}");
            assert!(heads > 0 || calls.is_empty(), "{case}");
            if count.is_empty() {
                assert!(output.is_empty(), "{case}");
            } else {
                let out: Value = serde_json::from_slice(&output).unwrap();
                assert_eq!(out["schema"], "aida.review.comments.publish/v1");
                let n = 1 + usize::from(case == "moved-duplicate");
                assert_eq!(out["counts"][count], n, "{case}");
            }
        }
        assert!(!root.join(".aida-store").exists());
    });
}

#[test]
fn story_4170_publish_command_origin() {
    use crate::review_comments_args::ReviewCommentsCommand::Publish;
    use serde_json::json;
    for (origin, provider) in [
        ("https://github.com/acme/proj.git", "pure-git"),
        ("https://github.com:8443/acme/proj.git", "github"),
        ("git@work:acme/proj.git", "github"),
    ] {
        fixture_at(origin, |root, _| {
            let cfg = root.parent().unwrap();
            std::fs::create_dir(cfg.join("aida")).unwrap();
            set(cfg, "aida/review-work-items.toml", "enabled = false");
            std::fs::create_dir(root.join(".aida")).unwrap();
            let config = format!("[forge]\nprovider = \"{provider}\"\n");
            set(root, ".aida/config.toml", &config);
            let data = json!({"schema":"aida.review.comments.input/v1","forge":"github","pr":7,"head_sha":HEAD,"external_work_items":[],"comments":[{"fingerprint":"f","line":1,"body":"finding","side":"RIGHT","path":"file"}]});
            set(root, "input", &data.to_string());
            for dry_run in [true, false] {
                let cmd = Publish {
                    input: root.join("input"),
                    dry_run,
                    json: true,
                };
                let mut output = Vec::new();
                let result = crate::review_comments::handle(&cmd, &mut output);
                if provider == "pure-git" {
                    result.unwrap();
                    let written = std::fs::read(root.join(".aida/config.toml")).unwrap();
                    assert_eq!(written, config.as_bytes());
                    let out: serde_json::Value = serde_json::from_slice(&output).unwrap();
                    assert_eq!(out["schema"], "aida.review.comments.publish/v1");
                    break;
                }
                let err = result.unwrap_err();
                assert_eq!(crate::orchestrator_leases::exit_code_for_error(&err), 1);
                assert!(err.to_string().starts_with("nothing was posted"), "{err}");
                let calls = argv(root);
                assert!(calls.is_empty(), "{origin}, {dry_run}: {calls:?}");
            }
        });
    }
}

#[test]
fn story_4170_p4_status_command() {
    use crate::review_comments_args::ReviewCommentsCommand::Status;
    for (host, mode, fps, code, calls) in [
        ("github.com", "", &[][..], 0, 7),
        ("github.com", "failed-page", &[][..], 1, 4),
        ("github.com", "failed-page", &["f"][..], 1, 4),
        ("github.com", "", &["bad fp"][..], 2, 0),
        ("github.com:8443", "", &[][..], 1, 0),
        ("gitlab.com", "", &[][..], 1, 0),
        ("github.com", "no-title", &[][..], 1, 1),
    ] {
        fixture_at(&format!("https://{host}/acme/proj.git"), |root, _| {
            let page = "repos_acme_proj_pulls_7_comments_per_page_100_page_";
            set(root, &format!("{page}1"), r#"[{"id":1}]"#);
            set(
                root,
                &format!("{page}2"),
                r#"[{"id":2,"body":"<!-- aida-fingerprint:v1 f -->","user":{"login":"default-me"},"html_url":"https://github.com/acme/proj/pull/7#discussion_r2"}]"#,
            );
            set(root, "mode", mode);
            if mode == "failed-page" {
                set(root, &format!("{page}2.fail"), "");
            }
            let cmd = Status {
                pr: 7,
                fingerprint: fps.iter().map(|fp| (*fp).into()).collect(),
                json: true,
            };
            let mut out = Vec::new();
            let err = crate::review_comments::handle(&cmd, &mut out).err();
            let exit = crate::orchestrator_leases::exit_code_for_error;
            assert_eq!(err.as_ref().map_or(0, exit), code, "{mode}: {err:?}");
            let log = argv(root);
            assert_eq!(log.len(), calls, "{log:?}");
            assert!(!log.iter().any(|line| line.contains("-X POST")));
            assert!(!root.join(".aida-store").exists());
            if code == 0 {
                let value: serde_json::Value = serde_json::from_slice(&out).unwrap();
                assert_eq!(value["comments"][0]["fingerprint"], "f");
            } else {
                assert!(out.is_empty());
            }
            if mode == "failed-page" {
                assert!(err.unwrap().to_string().contains("page=2"));
            }
        });
    }
}
