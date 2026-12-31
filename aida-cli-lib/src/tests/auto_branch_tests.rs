use super::*;

use tempfile::TempDir;

// trace:STORY-4658 | ai:codex
fn pickup_pr_branch_with_retry(
    forge: &dyn crate::forge::Forge,
    spec: &str,
    branch: Option<&str>,
    retry: impl FnOnce(&str) -> bool,
) -> Result<Option<(u64, String)>> {
    super::pickup_pr_branch_with_retry(forge, spec, branch, |e| e, retry)
}

fn init_repo() -> TempDir {
    let tmp = TempDir::new().unwrap();
    crate::test_git::git_command()
        .arg("-C")
        .arg(tmp.path())
        .args(["init", "--initial-branch=main", "--quiet"])
        .status()
        .unwrap();
    // Need at least one commit so subsequent branch creates work.
    crate::test_git::git_command()
        .arg("-C")
        .arg(tmp.path())
        .args(["commit", "--allow-empty", "-m", "init", "--quiet"])
        .env("GIT_AUTHOR_NAME", "t")
        .env("GIT_AUTHOR_EMAIL", "t@t")
        .env("GIT_COMMITTER_NAME", "t")
        .env("GIT_COMMITTER_EMAIL", "t@t")
        .status()
        .unwrap();
    tmp
}

fn create_branch(repo: &std::path::Path, name: &str) {
    crate::test_git::git_command()
        .arg("-C")
        .arg(repo)
        .args(["branch", name])
        .status()
        .unwrap();
}

// First call returns the slug as-is. trace:STORY-65 | ai:claude
#[test]
fn auto_branch_slug_when_free() {
    let tmp = init_repo();
    let got = resolve_session_branch(tmp.path(), "epic-20", "auto").unwrap();
    assert_eq!(got, "epic-20");
}

// trace:BUG-2451 | ai:codex
#[test]
fn auto_branch_refuses_collision_without_allocating_suffix() {
    let tmp = init_repo();
    create_branch(tmp.path(), "epic-20");
    let err = resolve_session_branch(tmp.path(), "epic-20", "auto").unwrap_err();
    assert!(err.to_string().contains("pass --branch explicitly"));
    assert!(!branch_exists_anywhere(tmp.path(), "epic-20-2"));
}

// trace:BUG-2451 | ai:codex
#[test]
fn explicit_date_style_permits_collision_suffix() {
    let tmp = init_repo();
    let dated = format!("epic-20-{}", chrono::Local::now().format("%Y-%m-%d"));
    create_branch(tmp.path(), &dated);
    assert_eq!(
        resolve_session_branch(tmp.path(), "epic-20", "date").unwrap(),
        format!("{dated}-2")
    );
}

// trace:BUG-2451 | ai:codex
#[test]
fn bug_2451_pickup_pins_existing_pr_even_without_a_seat() {
    let tmp = init_repo();
    create_branch(tmp.path(), "original-pr");
    let mut forge = crate::forge::fake::RecordingForge::new();
    forge.open_for_spec = crate::forge::ChangeLookup::Found(crate::forge::ChangeRef {
        id: 42,
        url: "https://example.invalid/42".into(),
        branch: "original-pr".into(),
        base: "main".into(),
        title: None,
    });
    assert_eq!(
        pickup_pr_branch(&forge, "BUG-2451", None, |e| e).unwrap(),
        Some((42, "original-pr".into()))
    );
    assert!(pickup_pr_branch(&forge, "BUG-2451", Some("bug-2451-2"), |e| e).is_err());
    let holder = tmp.path().join("holder");
    let out = crate::test_git::git_command()
        .arg("-C")
        .arg(tmp.path())
        .args(["worktree", "add"])
        .arg(&holder)
        .arg("original-pr")
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let (_, branch) = pickup_pr_branch(&forge, "BUG-2451", None, |e| e)
        .unwrap()
        .unwrap();
    let err = crate::queue_cmd::preflight_queue_work_branch(tmp.path(), Some(&branch)).unwrap_err();
    assert!(err.to_string().contains(&holder.display().to_string()));
    assert!(!branch_exists_anywhere(tmp.path(), "bug-2451-2"));
}

// trace:BUG-2451 | ai:codex
#[test]
fn bug_2451_unknown_or_missing_head_never_allocates() {
    let mut forge = crate::forge::fake::RecordingForge::new();
    for lookup in [
        crate::forge::ChangeLookup::CliMissing,
        crate::forge::ChangeLookup::CliFailed("auth".into()),
        crate::forge::ChangeLookup::Unreachable("offline".into()),
        crate::forge::ChangeLookup::Found(crate::forge::ChangeRef {
            id: 42,
            url: String::new(),
            branch: String::new(),
            base: "main".into(),
            title: None,
        }),
    ] {
        forge.open_for_spec = lookup;
        assert!(pickup_pr_branch_with_retry(&forge, "BUG-2451", None, |_| true).is_err());
    }
    forge.open_for_spec = crate::forge::ChangeLookup::NoChange;
    assert_eq!(
        pickup_pr_branch(&forge, "BUG-2451", None, |e| e).unwrap(),
        None
    );
}

// trace:BUG-2825 | ai:codex
#[test]
fn bug_2825_pickup_retry() {
    use crate::forge::{fake::RecordingForge, ChangeLookup::*};
    let forge = RecordingForge::new();
    let timeout = Unreachable(crate::FORGE_LOOKUP_TIMED_OUT.into());
    for (first, second) in [
        (timeout.clone(), NoChange),
        (Unreachable("connection refused".into()), NoChange),
        (timeout.clone(), timeout),
    ] {
        *forge.spec_lookups.lock().unwrap() = [first, second.clone()].into();
        let mut noticed = false;
        let result = pickup_pr_branch_with_retry(&forge, "BUG-2825", None, |note| {
            assert!(note.ends_with("retrying once"));
            noticed = true;
            true
        });
        assert!(noticed);
        assert!(forge.spec_lookups.lock().unwrap().is_empty());
        if second == NoChange {
            assert_eq!(result.unwrap(), None);
        } else {
            let error = result.unwrap_err().to_string();
            assert!(
                error.ends_with("forge lookup timed out (retried once)"),
                "{error}"
            );
        }
    }
    for message in ["HTTP 401 Unauthorized", "HTTP 404 Not Found"] {
        *forge.spec_lookups.lock().unwrap() = [CliFailed(message.into()), NoChange].into();
        let error =
            pickup_pr_branch_with_retry(&forge, "BUG-2825", None, |_| panic!("unexpected retry"))
                .unwrap_err();
        assert!(error.to_string().contains(message));
        assert_eq!(forge.spec_lookups.lock().unwrap().len(), 1);
    }
}

// trace:BUG-2825 | ai:codex
#[test]
fn bug_2825_gitlab_http_error_is_not_retried() {
    if crate::test_env::run_path_isolated_test() {
        return;
    }
    let dir = TempDir::new().unwrap();
    let glab = dir.path().join("glab");
    let _binary =
        crate::test_env::EnvVarGuard::set("AIDA_TEST_GLAB_BINARY", glab.to_str().unwrap());
    crate::test_exec::write_executable(
        &glab,
        "#!/bin/sh\n[ \"$1\" = api ] || exit 0\necho lookup >> calls\n\
         case \" $* \" in *\" --include \"*) printf 'HTTP/2.0 404 Not Found\\n\\n';; esac\n\
         echo 'GET https://gitlab503.example/api/v4/projects/team%2Frepo/merge_requests: 404 Not Found' >&2\nexit 1\n",
    );
    let forge = crate::forge::GitLabForge::new(dir.path());
    let mut retried = false;
    let error = pickup_pr_branch_with_retry(&forge, "BUG-2825", None, |_| {
        retried = true;
        true
    })
    .unwrap_err();
    assert!(error.to_string().contains("404 Not Found"), "{error}");
    assert_eq!(
        std::fs::read_to_string(dir.path().join("calls")).unwrap(),
        "lookup\n"
    );
    assert!(!retried);
}

/// `--branch-style date` skips the slug attempt and goes straight to
// the dated form. trace:STORY-65 | ai:claude
#[test]
fn date_branch_style_uses_date_form_even_when_slug_free() {
    let tmp = init_repo();
    let got = resolve_session_branch(tmp.path(), "epic-20", "date").unwrap();
    let today = chrono::Local::now().format("%Y-%m-%d").to_string();
    assert_eq!(got, format!("epic-20-{}", today));
}

// Unknown style errors clearly. trace:STORY-65 | ai:claude
#[test]
fn unknown_branch_style_errors() {
    let tmp = init_repo();
    let err = resolve_session_branch(tmp.path(), "epic-20", "wat").unwrap_err();
    assert!(err.to_string().contains("unknown --branch-style"));
}

// trace:BUG-2451 | ai:codex
#[test]
fn bug_2451_pickup_refuses_two_found_changes_naming_both() {
    let mut forge = crate::forge::fake::RecordingForge::new();
    forge.all_for_spec = Some(
        [42, 43]
            .into_iter()
            .map(|id| crate::forge::ChangeRef {
                id,
                branch: format!("head-{id}"),
                url: String::new(),
                base: "main".into(),
                title: None,
            })
            .collect(),
    );
    let error = pickup_pr_branch(&forge, "BUG-2451", None, |e| e)
        .unwrap_err()
        .to_string();
    assert!(error.contains("#42") && error.contains("#43"), "{error}");
    for branch in ["head-42", "head-43"] {
        assert!(
            error.contains(&format!("--branch {branch} --force-claim")),
            "{error}"
        );
    }
    // trace:BUG-2656 | ai:codex
    for id in [42, 43] {
        let branch = format!("head-{id}");
        assert_eq!(
            pickup_pr_branch(&forge, "BUG-2451", Some(&branch), |e| e).unwrap(),
            Some((id, branch))
        );
    }
    assert!(pickup_pr_branch(&forge, "BUG-2451", Some("unrelated"), |e| e).is_err());
}
