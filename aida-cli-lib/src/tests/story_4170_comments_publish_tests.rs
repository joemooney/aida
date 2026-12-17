use super::*;
use crate::forge::{fake::RecordingForge, ForgeComment};
use crate::orchestrator_leases::exit_code_for_error as exit;
use serde_json::{json, Value};
use std::{fs, path::Path};

const HEAD: &str = "abcdefabcdefabcdefabcdefabcdefabcdefabcd";
static JIRA: std::sync::LazyLock<BTreeSet<String>> =
    std::sync::LazyLock::new(|| BTreeSet::from(["PAY".into()]));

fn fixture(bodies: &[&str]) -> Input {
    let comments: Vec<_> = bodies.iter().enumerate().map(|(i, body)| {
        json!({"fingerprint": i.to_string(), "path": "file", "line": i + 1, "side": "RIGHT", "body": body})
    }).collect();
    let data = json!({"schema": INPUT_SCHEMA, "forge": "github", "pr": 7, "head_sha": HEAD,
        "external_work_items": [], "comments": comments});
    parse_input(&data.to_string()).unwrap()
}

fn metadata(head: &str) -> ChangeMetadata {
    let mut change = RecordingForge::new()
        .change_metadata(7, &mut crate::network_retry::NoopSink)
        .unwrap();
    change.head_sha = head.into();
    change
}

fn batch(forge: &RecordingForge) -> Batch<'_> {
    Batch {
        forge,
        current_head: &|| Ok(metadata(HEAD)),
        linked: &|_| Ok((vec![], JIRA.clone())),
        dry_run: false,
    }
}

fn refusal(batch: &Batch<'_>, input: &Input) -> &'static str {
    let out = publish(batch, input).unwrap();
    assert_eq!(exit_code(&out), 42);
    let value = serde_json::to_value(&out.batch_refusal).unwrap();
    assert_eq!(keys(&value), "detail reason");
    out.batch_refusal.unwrap().reason
}

#[test]
fn story_4170_batch_order() {
    let forge = RecordingForge::new();
    let mut b = batch(&forge);
    b.current_head = &|| Ok(metadata(""));
    b.linked = &|_| panic!("early refusal must precede lookup");
    let mut i = fixture(&["text"]);
    i.external_work_items.push("PAY-1".into());
    i.forge = "gitlab".into();
    assert_eq!(refusal(&b, &i), "forge_mismatch");
    i.forge = "github".into();
    for dry_run in [false, true] {
        b.dry_run = dry_run;
        assert_eq!(refusal(&b, &i), "external_work_item_context");
    }
    i.external_work_items.clear();
    assert_eq!(refusal(&b, &i), "head_moved");
    assert!(forge.comment_listings.lock().unwrap().is_empty());
    assert!(forge.inline_posts.lock().unwrap().is_empty());
    let head = || Ok(metadata(&HEAD.to_uppercase()));
    b.current_head = &head;
    b.linked = &|_| Ok((vec![], JIRA.clone()));
    assert_eq!(publish(&b, &i).unwrap().counts.would_post, 1);
}

#[test]
fn story_4170_linked_context() {
    let forge = RecordingForge::new();
    let mut b = batch(&forge);
    let i = fixture(&["text"]);
    b.linked = &|_| {
        let spec = LinkedSpecAcceptance {
            spec_id: "PAY-1".into(),
            external_provider: Some("jira".into()),
            ..LinkedSpecAcceptance::default()
        };
        Ok((vec![spec], JIRA.clone()))
    };
    assert_eq!(refusal(&b, &i), "external_work_item_context");
    b.linked = &|_| anyhow::bail!("unreadable context");
    b.dry_run = true;
    assert_eq!(refusal(&b, &i), "context_unavailable");
    assert!(forge.comment_listings.lock().unwrap().is_empty());
}

#[test]
fn story_4170_private_key_and_visible_marker() {
    let forge = RecordingForge::new();
    let out = publish(&batch(&forge), &fixture(&["PAY-900", "```\ntext", "ok"])).unwrap();
    assert_eq!(exit_code(&out), 43);
    assert_eq!(out.comments[0].reason, Some("private_work_item_key"));
    assert_eq!(out.comments[1].reason, Some("marker_not_hidden"));
    assert_eq!(out.counts.posted, 1);

    let private = "PAY-900 __PAY-900__ _PAY-900_ **PAY-900** fix-PAY-900 pay-900";
    let public = "STORY-4170 __TASK-4013__ #12 UTF-8 payload-9 GH-12 xpay-900";
    let empty = BTreeSet::new();
    for (bodies, projects, refused) in [
        (private, &*JIRA, true),
        ("__PAY-900__", &empty, true),
        (public, &*JIRA, false),
    ] {
        for body in bodies.split_whitespace() {
            let forge = RecordingForge::new();
            let mut b = batch(&forge);
            let linked = |_: &ChangeMetadata| Ok((vec![], projects.clone()));
            b.linked = &linked;
            let out = publish(&b, &fixture(&[body, "ok"])).unwrap();
            assert_eq!(exit_code(&out), if refused { 43 } else { 0 }, "{body}");
            let reason = refused.then_some("private_work_item_key");
            assert_eq!(out.comments[0].reason, reason, "{body}");
            let posts = forge.inline_posts.lock().unwrap();
            assert_eq!(posts.len(), if refused { 1 } else { 2 }, "{body}");
            assert_eq!(posts.last().unwrap().1.line, 2);
        }
    }
}

#[test]
fn story_4170_dedup_and_dry_run() {
    let forge = RecordingForge::new();
    let mut b = batch(&forge);
    let comments = [
        ("30", "codex-bot", "0"),
        ("9", "CODEX-BOT", "0"),
        ("1", "other", "1"),
    ];
    let comments = comments.map(|(id, author, fp)| ForgeComment {
        id: id.into(),
        url: id.into(),
        author: author.into(),
        body: marker(fp),
        kind: "review_thread",
    });
    forge
        .change_comments
        .lock()
        .unwrap()
        .extend(comments.map(|comment| (7, comment)));
    let mut i = fixture(&["x", "y", "aida-fingerprint:"]);
    i.comments[0].path = "f\x1b[31mile".into();
    b.dry_run = true;
    let out = publish(&b, &i).unwrap();
    let mut text = Vec::new();
    write_output(&out, false, &mut text).unwrap();
    assert!(String::from_utf8(text)
        .unwrap()
        .starts_with("file:1 RIGHT 0"));
    assert_eq!(out.comments[0].id.as_deref(), Some("9"));
    assert_eq!(states(&out), ["skipped_duplicate", "would_post", "refused"]);
    assert!(forge.inline_posts.lock().unwrap().is_empty());
    b.dry_run = false;
    assert_eq!(publish(&b, &i).unwrap().counts.posted, 1);
    assert_eq!(publish(&b, &i).unwrap().counts.skipped_duplicate, 2);
    assert_eq!(forge.inline_posts.lock().unwrap().len(), 1);
}

#[test]
fn story_4170_p3a2_comment_dedup_is_scoped_to_the_change() {
    let forge = RecordingForge::new();
    let mut input = fixture(&["text"]);
    let first = publish(&batch(&forge), &input).unwrap();
    assert_eq!(first.counts.posted, 1);
    input.pr = 8;
    let change = ChangeRef {
        id: 8,
        url: String::new(),
        branch: String::new(),
        base: String::new(),
        title: None,
    };
    assert!(forge.list_change_comments(&change).unwrap().is_empty());
    let second = publish(&batch(&forge), &input).unwrap();
    assert_eq!(forge.list_change_comments(&change).unwrap().len(), 1);
    assert_ne!(first.comments[0].id, second.comments[0].id);
}

fn keys(v: &Value) -> String {
    let mut keys: Vec<_> = v.as_object().unwrap().keys().map(String::as_str).collect();
    keys.sort_unstable();
    keys.join(" ")
}

fn states(out: &PublishOutput) -> Vec<&'static str> {
    out.comments.iter().map(|c| c.state).collect()
}

#[test]
fn story_4170_post_failures_and_contract() {
    let mut forge = RecordingForge::new();
    forge.reject_line = Some(1);
    forge.unknown_line = Some(3);
    let i = fixture(&["reject", "ok", "unknown", "later"]);
    let out = publish(&batch(&forge), &i).unwrap();
    assert_eq!(exit_code(&out), 43);
    assert_eq!(states(&out), ["refused", "posted", "unknown", "refused"]);
    let value = serde_json::to_value(out).unwrap();
    assert_eq!(
        keys(&value),
        "batch_refusal comments counts dry_run forge head_sha pr schema"
    );
    let counts = json!({"posted":1,"refused":2,"skipped_duplicate":0,"unknown":1,"would_post":0});
    assert_eq!(value["counts"], counts);
    let refused = "fingerprint line path reason side state";
    let posted = "fingerprint id line path side state url";
    for (c, expected) in value["comments"]
        .as_array()
        .unwrap()
        .iter()
        .zip([refused, posted, refused])
    {
        assert_eq!(keys(c), expected);
    }
    assert_eq!(value["comments"][0]["reason"], "forge_rejected");
    assert_eq!(value["comments"][2]["reason"], "outcome_unknown");
    assert_eq!(value["comments"][3]["reason"], "not_attempted");
    let next = publish(&batch(&forge), &i).unwrap();
    assert_eq!((next.counts.skipped_duplicate, next.counts.posted), (2, 1));
    forge.reject_line = None;
    forge.fail_start_line = Some(2);
    forge.change_comments.lock().unwrap().clear();
    let out = publish(&batch(&forge), &fixture(&["ok", "start", "later"])).unwrap();
    assert_eq!(states(&out), ["posted", "refused", "refused"]);
    for comment in &out.comments[1..] {
        assert_eq!(comment.reason, Some("not_attempted"));
    }
}

#[test]
fn story_4170_offline_context() {
    use crate::test_git::submodule::{commit, git, repo};
    use crate::{network_retry::NoopSink, review_prepare::publication_work_items};
    use std::fs::{create_dir, write};
    if crate::test_env::run_path_isolated_test() {
        return;
    }
    let unavailable = Some("context_unavailable");
    let external = Some("external_work_item_context");
    let enabled = Some("[work_items]\nenabled = true");
    let bad = Some("secret = [");
    let off = Some("enabled = false\njira_projects = [\"PAY\"]");
    for (case, rules, operator, reason) in [
        ("limits", None, Some("command"), external),
        ("missing base", enabled, None, unavailable),
        ("bad rules", bad, None, unavailable),
        ("wrong shape", Some("work_items = 1"), None, unavailable),
        ("link", None, Some("link"), unavailable),
        ("bad operator", None, bad, unavailable),
        ("bad store", enabled, None, unavailable),
        ("shallow", enabled, None, unavailable),
        ("shallow", enabled, Some("enabled = false"), None),
        ("dangling store", enabled, None, unavailable),
        ("absent files", None, None, None),
        ("enabled pass", None, Some("command"), None),
        ("with projects", None, off, None),
        ("off", Some("[work_items]\nenabled = false"), None, None),
        ("override", bad, Some("enabled = false"), None),
    ] {
        let (project, home) = (repo(), tempfile::tempdir().unwrap());
        let (root, dir) = (project.path(), home.path());
        for name in ["gh", "glab", "tracker"] {
            crate::test_exec::write_executable(&dir.join(name), "#!/bin/sh\ntouch \"${0%/*}/ran\"");
        }
        let env = aida_core::exec_context::Environment::capture();
        let path = format!("{}:{}", dir.display(), env.var("PATH").unwrap());
        let vars = [
            ("PATH", Some(path.as_str())),
            ("XDG_CONFIG_HOME", dir.to_str()),
            ("JIRA_BASE_URL", None),
            ("JIRA_PROJECTS", None),
            ("AIDA_TEST_GH_BINARY", None),
            ("AIDA_TEST_GLAB_BINARY", None),
        ];
        let _env = crate::test_env::AmbientGuard::hermetic_and(root, None, &vars);
        if let Some(text) = rules {
            create_dir(root.join(".aida")).unwrap();
            let file = ".aida/review-rules.toml";
            write(root.join(file), text).unwrap();
            git(root, &["add", file]);
            commit(root, "rules");
        }
        let clone = dir.join("shallow");
        let root = if case == "shallow" {
            let dest = clone.to_str().unwrap();
            git(root, &["clone", "-q", "--no-local", "--depth=1", ".", dest]);
            clone.as_path()
        } else {
            root
        };
        git(root, &["update-ref", "refs/remotes/origin/main", "HEAD"]);
        create_dir(dir.join("aida")).unwrap();
        let config = dir.join("aida/review-work-items.toml");
        match operator {
            Some("link") => std::os::unix::fs::symlink("missing", config).unwrap(),
            Some("command") => {
                let command = format!("work_item_cmd = [{:?}]", dir.join("tracker"));
                write(config, command).unwrap();
            }
            Some(text) => write(config, text).unwrap(),
            None => {}
        }
        if case == "bad store" {
            std::fs::create_dir_all(root.join(".aida-store/objects")).unwrap();
            write(root.join(".aida-store/metadata.yaml"), "secret = [").unwrap();
        }
        if case == "dangling store" {
            std::os::unix::fs::symlink("missing", root.join(".aida-store")).unwrap();
        }
        if case == "limits" {
            for n in 0..40 {
                let subject = if n == 0 { "PAY-900" } else { "subject" };
                let args = ["commit", "--allow-empty", "-qm", subject];
                crate::test_git::submodule::git(root, &args);
            }
        }
        let forge = RecordingForge::new();
        let mut change = forge.change_metadata(7, &mut NoopSink).unwrap();
        if case == "missing base" {
            change.base_ref = "missing".into();
        }
        change.head_sha = git(root, &["rev-parse", "HEAD"]);
        if !matches!(case, "enabled pass" | "shallow" | "dangling store") {
            change.title = "PAY-1 PAY-2 GH-3 GL-4 PAY-5 PAY-6".into();
            change.head_ref = "topic/PAY-7".into();
        }
        let linked = |change: &ChangeMetadata| publication_work_items(root, change);
        let head = || Ok(change.clone());
        let body = if case == "with projects" {
            "pay-1"
        } else {
            "ok"
        };
        let mut input = fixture(&[body]);
        input.head_sha.clone_from(&change.head_sha);
        let mut batch = batch(&forge);
        batch.linked = &linked;
        batch.current_head = &head;
        for dry_run in [true, false] {
            batch.dry_run = dry_run;
            let out = publish(&batch, &input).unwrap();
            let actual = out.batch_refusal.as_ref().map(|r| r.reason);
            assert_eq!(actual, reason, "{case}: {out:?}");
            assert!(
                case != "with projects" || out.comments[0].reason == Some("private_work_item_key")
            );
            if let Some(r) = &out.batch_refusal {
                assert!(!r.detail.contains('\n') && !r.detail.contains("secret"));
                assert!(case != "shallow" || r.detail.contains("commit subjects may be missing"));
                assert!(forge.comment_listings.lock().unwrap().is_empty());
                assert!(forge.inline_posts.lock().unwrap().is_empty());
                if case == "limits" {
                    for key in ["PAY-6", "PAY-7", "PAY-900"] {
                        assert!(r.detail.contains(key), "missing {key}: {}", r.detail);
                    }
                }
            }
        }
        assert!(!dir.join("ran").exists(), "{case}: a tracker ran");
    }
}

#[test]
fn story_4170_body_cap_includes_marker() {
    let forge = RecordingForge::new();
    let body = "x".repeat(COMMENT_CAP - 2 - marker("0").len());
    let input = fixture(&[&body, &format!("{body}x"), "later"]);
    let out = publish(&batch(&forge), &input).unwrap();
    assert_eq!(states(&out), ["posted", "refused", "posted"]);
    assert_eq!(out.comments[1].reason, Some("body_too_large"));
    let err = write_output(&out, true, &mut [][..]).unwrap_err();
    assert!(err.to_string().contains("comments may have been posted"));
}

fn status_json(forge: &RecordingForge, fps: &[&str]) -> Value {
    let fps = fps.iter().map(|fp| fp.to_string()).collect::<Vec<_>>();
    let mut bytes = Vec::new();
    status(forge, 7, &fps, true, &mut bytes).unwrap();
    serde_json::from_slice(&bytes).unwrap()
}

#[test]
fn story_4170_p4_status_contract() {
    let mut forge = RecordingForge::new();
    forge.metadata_head = HEAD.into();
    for (id, author, body) in [
        ("10", "codex-bot", marker("found")),
        ("9", "CODEX-BOT", marker("found")),
        ("1", "other", marker("foreign")),
        ("2", "codex-bot", "edited".into()),
    ] {
        let comment = ForgeComment {
            id: id.into(),
            url: format!("https://example.test/{id}"),
            author: author.into(),
            body,
            kind: "review_thread",
        };
        forge.change_comments.lock().unwrap().push((7, comment));
    }
    let all = status_json(&forge, &[]);
    assert_eq!(keys(&all), "comments forge head_sha pr schema");
    assert_eq!(all["schema"], "aida.review.comments.status/v1");
    assert_eq!(all["head_sha"], HEAD);
    let posted = json!({"fingerprint":"found","state":"posted","kind":"review_thread",
        "id":"9","url":"https://example.test/9","copies":2});
    assert_eq!(all["comments"], json!([posted]));
    let selected = status_json(&forge, &["found", "unknown", "found"]);
    assert_eq!(
        selected["comments"],
        json!([posted, {"fingerprint":"unknown","state":"absent"}])
    );
    assert!(forge.inline_posts.lock().unwrap().is_empty());
}

#[test]
fn story_4170_p4_publish_agrees_with_status() {
    let mut forge = RecordingForge::new();
    forge.metadata_head = HEAD.into();
    let out = publish(&batch(&forge), &fixture(&["one", "two"])).unwrap();
    let status = status_json(&forge, &["0", "1"]);
    assert_eq!(out.counts.posted, 2);
    for (i, result) in out.comments.iter().enumerate() {
        let row = &status["comments"][i];
        assert_eq!(row["fingerprint"], result.fingerprint);
        assert_eq!(row["state"], result.state);
        assert_eq!(row["id"], json!(result.id));
        assert_eq!(row["url"], json!(result.url));
    }
}

const ORIGIN: &str = "https://gitlab.example.test/group/sub/proj.git";
const GLAB: &str = r#"#!/bin/sh
echo "$*" >> calls
project=projects/group%2Fsub%2Fproj/merge_requests/7
[ "$1 $2 $3 $5 $6 $7" = 'api -X GET --hostname gitlab.example.test --include' ] || exit 7
case "$4" in
  user) key=user; body='{"username":"me"}' ;;
  "$project") key=mr; body='{"title":"Topic","source_branch":"topic","target_branch":"main","sha":"abcdefabcdefabcdefabcdefabcdefabcdefabcd"}' ;;
  "$project/notes?sort=asc&order_by=created_at&per_page=100&page="*) key=${4##*=}; body='[]' ;;
  *) exit 7 ;;
esac
if [ -f "404-$key" ]; then code=404; else code=200; fi
printf 'HTTP/2.0 %s\r\n\r\n' "$code"
if [ -f "$key" ]; then cat "$key"; else echo "$body"; fi
"#;

fn gitlab(origin: &str, test: impl FnOnce(&Path)) {
    if crate::test_env::run_path_isolated_test() {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let git = crate::test_git::submodule::git;
    git(root, &["init", "-q"]);
    git(root, &["remote", "add", "origin", origin]);
    let bin = root.join("glab");
    crate::test_exec::write_executable(&bin, GLAB);
    let pins = [("AIDA_TEST_GLAB_BINARY", bin.to_str())];
    let _env = crate::test_env::AmbientGuard::hermetic_and(root, None, &pins);
    test(root);
}

fn gitlab_status(fingerprint: Vec<String>) -> (Result<()>, Vec<u8>) {
    let mut out = Vec::new();
    let cmd = Command::Status {
        pr: 7,
        fingerprint,
        json: true,
    };
    (handle(&cmd, &mut out), out)
}

#[test]
fn story_4170_p5a_origin() {
    for origin in [
        ORIGIN,
        "https://u:tok%20en@GitLab.example.test/group/sub/proj",
        "ssh://dev@gitlab.example.test:2222/group/sub/proj.git",
        "git@gitlab.example.test:group/sub/proj.git",
    ] {
        gitlab(origin, |_| gitlab_status(vec![]).0.unwrap());
    }
    for origin in [
        "https://gitlab.example.test:8443/group/sub/proj",
        "http://gitlab.example.test/group/sub/proj",
        "https://gitlab/group/sub/proj",
        "https://gitlab.example.test/proj",
        "https://u:secret@gitlab.example.test/group/../proj",
        "https://gitlab.example.test/group/sub%2Fproj",
    ] {
        gitlab(origin, |root| {
            let (result, out) = gitlab_status(vec![]);
            let err = result.unwrap_err();
            assert_eq!(exit(&err), 1);
            assert!(err.to_string().contains("set origin"));
            assert!(!err.to_string().contains("secret"));
            assert!(out.is_empty() && !root.join("calls").exists());
        });
    }
}

#[test]
fn story_4170_p5a_listing() {
    gitlab(ORIGIN, |root| {
        let note = |id, author, fp, system, kind| json!({"id":id,"author":{"username":author},"body":marker(fp),"system":system,"type":kind});
        let first = json!([
            note(1, "me", "system", true, "DiffNote"),
            note(2, "other", "foreign", false, "DiffNote"),
            note(3, "me", "thread", false, "DiffNote")
        ]);
        fs::write(root.join("1"), first.to_string()).unwrap();
        let second = json!([note(4, "me", "general", false, "Note")]);
        fs::write(root.join("2"), second.to_string()).unwrap();
        let (result, out) = gitlab_status(vec![]);
        result.unwrap();
        let value: Value = serde_json::from_slice(&out).unwrap();
        let expected = json!([
            {"fingerprint":"thread","state":"posted","kind":"review_thread","id":"3","url":"https://gitlab.example.test/group/sub/proj/-/merge_requests/7#note_3","copies":1},
            {"fingerprint":"general","state":"posted","kind":"mr_note","id":"4","url":"https://gitlab.example.test/group/sub/proj/-/merge_requests/7#note_4","copies":1}
        ]);
        assert_eq!(value["forge"], "gitlab");
        assert_eq!(value["comments"], expected);
        let calls = fs::read_to_string(root.join("calls")).unwrap();
        assert!(calls.lines().all(|line| line.starts_with("api -X GET ")));
        assert!(!root.join(".aida-store").exists());
    });
}

#[test]
fn story_4170_p5a_failures() {
    gitlab(ORIGIN, |root| {
        fs::write(root.join("1"), r#"[{"id":1}]"#).unwrap();
        for (file, body) in [("404-2", ""), ("404-user", ""), ("404-mr", ""), ("2", "{}")] {
            let path = root.join(file);
            fs::write(&path, body).unwrap();
            for fps in [vec![], vec!["missing".into()]] {
                let (result, out) = gitlab_status(fps);
                assert_eq!(exit(&result.unwrap_err()), 1);
                assert!(out.is_empty(), "{file}: {out:?}");
            }
            fs::remove_file(path).unwrap();
        }
    });
}

#[test]
fn story_4170_p5a_publish_refused() {
    gitlab(ORIGIN, |root| {
        let data = json!({"schema": INPUT_SCHEMA, "forge":"gitlab", "pr":7, "head_sha":HEAD,
            "external_work_items":[], "comments":[{"path":"a","line":1,"side":"RIGHT","body":"text","fingerprint":"f"}]});
        fs::write(root.join("input"), data.to_string()).unwrap();
        for (file, dry_run, message) in [
            ("input", false, "GitHub is required"),
            ("input", true, "GitHub is required"),
            ("missing\x1b[31m\n.json", false, "missing.json"),
        ] {
            let input = root.join(file);
            let cmd = Command::Publish {
                input,
                dry_run,
                json: true,
            };
            let err = handle(&cmd, Vec::new()).unwrap_err();
            assert_eq!(exit(&err), 1);
            assert!(err.to_string().contains(message));
            assert!(!err.to_string().chars().any(char::is_control));
            assert!(!root.join("calls").exists());
        }
    });
}

#[test]
fn story_4170_p5a_status_order_and_links() {
    let mut forge = RecordingForge::new();
    forge.metadata_head = HEAD.into();
    let mut comments = forge.change_comments.lock().unwrap();
    for (id, fp) in [("10", "alpha"), ("9", "zulu")] {
        let comment = ForgeComment {
            id: id.into(),
            url: id.into(),
            author: "codex-bot".into(),
            body: marker(fp),
            kind: "review_thread",
        };
        comments.push((7, comment));
    }
    drop(comments);
    let all = status_json(&forge, &[]);
    assert_eq!(all["comments"][0]["fingerprint"], "zulu");
    let selected = status_json(&forge, &["alpha", "zulu", "alpha"]);
    let rows = selected["comments"].as_array().unwrap();
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0]["fingerprint"], "alpha");
    assert_eq!(rows[1]["fingerprint"], "zulu");
    forge.change_comments.lock().unwrap()[0].1.url.clear();
    let mut out = Vec::new();
    let err = status(&forge, 7, &[], false, &mut out).unwrap_err();
    assert_eq!(err.to_string(), "the forge gave no link for a comment");
    assert!(out.is_empty());
}
