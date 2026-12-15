// trace:STORY-4170 | ai:claude
//! The real GitHub client against a fake `gh` whose default host is another
//! account.
use super::*;

const FAKE_GH: &str = r#"#!/bin/sh
D="$(dirname "$0")"; echo "$*" >> "$D/argv"
case "$*" in
"api user --jq .login --hostname ghe.example.com") echo ghe-me ;;
"api user"*) echo default-me ;;
"api -X POST "*) cat > "$D/stdin"; [ -n "${GH_DEBUG+x}" ] && touch "$D/debug"
  case "$(cat "$D/post")" in
  ok) echo '{"id":1001,"html_url":"https://x/1001"}' ;;
  garbled) touch "$D/stored"; echo '<html>' ;;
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
    let root = dir.path();
    for args in [&["init", "-q"][..], &["remote", "add", "origin", origin]] {
        let mut git = crate::test_git::git_command();
        assert!(git.current_dir(root).args(args).status().unwrap().success());
    }
    crate::test_exec::write_executable(&root.join("gh"), FAKE_GH);
    let gh = root.join("gh");
    let bin = ("AIDA_TEST_GH_BINARY", gh.to_str());
    let repo = ("GH_REPO", Some("h.io/x/y"));
    let pins = [bin, ("GH_HOST", None), repo, ("GH_DEBUG", Some("api"))];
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

fn post(forge: &GitHubForge, body: &str) -> Result<PostedComment> {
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
fn story_4170_login_and_post_use_the_pinned_host_and_repo() {
    fixture(|root, forge| {
        set(root, "post", "ok");
        assert_eq!(forge.comment_author_login().unwrap(), "ghe-me");
        post(&forge, "x").unwrap();
        let argv = argv(root);
        assert_eq!(argv.len(), 2, "{argv:?}");
        for l in &argv {
            assert!(l.ends_with("--hostname ghe.example.com"), "{l}");
            assert!(l.starts_with("api user") || l.contains(" repos/acme/proj/"));
        }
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
        let (kind, text) = failure("Failed (HTTP 422)");
        assert_eq!(kind, "rejected");
        assert!(text.contains("Failed (HTTP 422)"), "{text}");
        assert_eq!(failure("Failed (HTTP 502)").0, "unknown");
        let mixed = "upstream reported HTTP 422 (HTTP 502)";
        assert_eq!(failure(mixed).0, "unknown");
        assert!(!root.join("debug").exists(), "gh saw GH_DEBUG");
        assert_eq!(failure("garbled").0, "unknown");
        assert!(root.join("stored").exists());
    });
}

#[test]
fn story_4170_without_a_pin_every_comment_call_refuses_before_gh() {
    fixture(|root, _| {
        set(root, "post", "ok");
        let forge = GitHubForge::new(root);
        assert!(forge.comment_author_login().is_err());
        assert!(post(&forge, "x").is_err());
        assert!(argv(root).is_empty(), "{:?}", argv(root));
    });
}

#[test]
fn story_4170_a_hostless_or_malformed_pin_refuses_before_gh() {
    for origin in ["git@gha:a/b.git", "https://h.io/a/{repo}.git"] {
        fixture_at(origin, |root, forge| {
            set(root, "post", "ok");
            let err = forge.comment_author_login().unwrap_err();
            assert!(post(&forge, "x").is_err());
            assert!(argv(root).is_empty(), "{origin}: {:?}", argv(root));
            assert!(!origin.contains("alias") || format!("{err}").contains("set origin"));
        });
    }
}
