//! The operator's standing choice to start Antigravity uncontained is read
//! only from the pushed default-branch config, and never admits a contained
//! or headless launch.
// trace:STORY-HOME-1053 | ai:claude
use crate::agent_config::{contained_vendor_in_trusted_body, trusted_agy_uncontained_consent};
use std::path::Path;

fn git(root: &Path, args: &[&str]) -> String {
    let output = crate::test_git::git_command()
        .arg("-C")
        .arg(root)
        .args(args)
        .output()
        .unwrap();
    assert!(output.status.success(), "git {args:?}: {output:?}");
    String::from_utf8_lossy(&output.stdout).trim().to_owned()
}

/// Commit `vendors` as the `[contained.vendors]` table on local `main`, and
/// publish it as origin/main only when `publish` is set.
fn repo(vendors: &str, publish: bool) -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    git(root, &["init", "-q", "-b", "main"]);
    git(root, &["config", "user.name", "test"]);
    git(root, &["config", "user.email", "test@example.com"]);
    std::fs::create_dir_all(root.join(".aida")).unwrap();
    std::fs::write(
        root.join(".aida/config.toml"),
        format!("[contained.vendors]\n{vendors}\n"),
    )
    .unwrap();
    git(root, &["add", ".aida/config.toml"]);
    git(root, &["commit", "-q", "-m", "policy"]);
    if publish {
        // trace:STORY-4076 | ai:claude
        git(
            root,
            &["remote", "add", "origin", "/nonexistent/aida-origin"],
        );
        git(root, &["update-ref", "refs/remotes/origin/main", "HEAD"]);
        git(
            root,
            &[
                "symbolic-ref",
                "refs/remotes/origin/HEAD",
                "refs/remotes/origin/main",
            ],
        );
    }
    dir
}

// T1: only Antigravity may record "none", under either spelling.
#[test]
fn story_home_1053_parser_accepts_none_only_for_antigravity() {
    for (body, vendor) in [
        ("[contained.vendors]\nagy = \"none\"\n", "agy"),
        ("[contained.vendors]\nantigravity = \"none\"\n", "agy"),
        ("[contained.vendors]\nagy = \"none\"\n", "antigravity"),
        (
            "[contained.vendors]\nantigravity = \"none\"\n",
            "antigravity",
        ),
    ] {
        let parsed = contained_vendor_in_trusted_body(Some(body), vendor).unwrap();
        assert_eq!(parsed.as_deref(), Some("none"), "{body} / {vendor}");
    }
    for (body, vendor) in [
        ("[contained.vendors]\ncodex = \"none\"\n", "codex"),
        ("[contained.vendors]\nclaude = \"none\"\n", "claude"),
        ("[contained.vendors]\nagy = \"bogus\"\n", "agy"),
        ("[contained.vendors]\nantigravity = \"None\"\n", "agy"),
        ("[contained.vendors]\nagy = true\n", "agy"),
    ] {
        assert!(
            contained_vendor_in_trusted_body(Some(body), vendor).is_err(),
            "{body} / {vendor}"
        );
    }
}

// T1b: both spellings set is ambiguous and refuses, even with equal values.
#[test]
fn story_home_1053_both_antigravity_keys_refuse() {
    for body in [
        "[contained.vendors]\nagy = \"none\"\nantigravity = \"none\"\n",
        "[contained.vendors]\nagy = \"aida\"\nantigravity = \"none\"\n",
    ] {
        let error = contained_vendor_in_trusted_body(Some(body), "agy").unwrap_err();
        assert!(error.to_string().contains("sets both"), "{error}");
    }
}

// The pushed setting grants and records the origin/main commit it was read at.
#[test]
fn story_home_1053_consent_names_the_origin_commit() {
    for vendors in ["agy = \"none\"", "antigravity = \"none\""] {
        let dir = repo(vendors, true);
        let origin = git(dir.path(), &["rev-parse", "refs/remotes/origin/main"]);
        let consent = trusted_agy_uncontained_consent(dir.path())
            .unwrap()
            .unwrap();
        assert_eq!(consent.path, ".aida/config.toml");
        assert_eq!(consent.commit, origin);
    }
    for vendors in ["agy = \"aida\"", "codex = \"native\"", ""] {
        let dir = repo(vendors, true);
        assert_eq!(trusted_agy_uncontained_consent(dir.path()).unwrap(), None);
    }
    let dir = repo("agy = \"none\"\nantigravity = \"none\"", true);
    assert!(trusted_agy_uncontained_consent(dir.path()).is_err());
}

// T3: a worktree edit or an unpublished local commit grants nothing.
#[test]
fn story_home_1053_worktree_and_local_ref_are_ignored() {
    let dir = repo("codex = \"native\"", true);
    std::fs::write(
        dir.path().join(".aida/config.toml"),
        "[contained.vendors]\nagy = \"none\"\n",
    )
    .unwrap();
    assert_eq!(trusted_agy_uncontained_consent(dir.path()).unwrap(), None);
    git(dir.path(), &["commit", "-qam", "local only"]);
    assert_eq!(trusted_agy_uncontained_consent(dir.path()).unwrap(), None);

    let dir = repo("agy = \"none\"", false);
    // The general trusted reader would fall back to refs/heads/main here.
    assert!(crate::trusted_config::trusted_default_branch_sha(dir.path()).is_some());
    assert_eq!(trusted_agy_uncontained_consent(dir.path()).unwrap(), None);
}

// A replace ref that swaps in "none" for the published commit or its config
// blob leaves the origin ref and the audited SHA unchanged, and still grants
// nothing, even when the repository asks git to honour replacements.
#[test]
fn story_home_1053_replace_refs_cannot_grant() {
    for target in ["commit", "blob"] {
        let dir = repo("agy = \"aida\"", true);
        let root = dir.path();
        let origin = git(root, &["rev-parse", "refs/remotes/origin/main"]);
        let blob = git(
            root,
            &["rev-parse", "refs/remotes/origin/main:.aida/config.toml"],
        );
        std::fs::write(
            root.join(".aida/config.toml"),
            "[contained.vendors]\nagy = \"none\"\n",
        )
        .unwrap();
        git(root, &["commit", "-qam", "local swap"]);
        let (old, new) = match target {
            "commit" => (origin.clone(), git(root, &["rev-parse", "HEAD"])),
            _ => (blob, git(root, &["rev-parse", "HEAD:.aida/config.toml"])),
        };
        git(root, &["reset", "-q", "--hard", &origin]);
        git(root, &["replace", &old, &new]);
        git(root, &["config", "core.useReplaceRefs", "true"]);
        // The fixture is live: plain git now reads "none" at the origin commit.
        let swapped = git(root, &["show", &format!("{origin}:.aida/config.toml")]);
        assert!(swapped.contains("\"none\""), "{target}: {swapped}");
        assert_eq!(
            git(root, &["rev-parse", "refs/remotes/origin/main"]),
            origin
        );
        assert_eq!(
            trusted_agy_uncontained_consent(root).unwrap(),
            None,
            "{target}"
        );
    }
}

// Without origin/HEAD, only this repository's own origin names the default
// branch: a forge probe that an inherited GIT_DIR routes to another
// repository's remote grants nothing. Git variables are set only inside the
// one-test child process. trace:STORY-4076 | ai:claude
#[test]
fn story_4076_default_branch_only_from_this_repository() {
    if crate::test_env::run_path_isolated_test() {
        return;
    }
    let dir = repo("agy = \"aida\"", true);
    let root = dir.path();
    git(
        root,
        &["symbolic-ref", "--delete", "refs/remotes/origin/HEAD"],
    );
    let none = "[contained.vendors]\nagy = \"none\"\n";
    std::fs::write(root.join(".aida/config.toml"), none).unwrap();
    git(root, &["commit", "-qam", "release policy"]);
    git(root, &["update-ref", "refs/remotes/origin/release", "HEAD"]);
    let upstream = repo("agy = \"none\"", false);
    git(upstream.path(), &["branch", "-qm", "release"]);
    let url = upstream.path().to_str().unwrap();
    let other = repo("", false);
    git(other.path(), &["remote", "add", "origin", url]);
    let other_git = other.path().join(".git");
    {
        let gd = other_git.to_str().unwrap();
        let _env = crate::test_env::EnvVarsGuard::set(&[("GIT_DIR", gd)]);
        // The fixture is live: the forge probe follows GIT_DIR to "release".
        let probed = crate::forge::probe_default_branch(root);
        assert_eq!(probed.as_deref(), Some("release"));
        assert_eq!(trusted_agy_uncontained_consent(root).unwrap(), None);
    }
    assert_eq!(trusted_agy_uncontained_consent(root).unwrap(), None);
    // This repository's own origin names "release", but the local
    // origin/release policy is not the commit origin advertises: refused.
    git(root, &["remote", "set-url", "origin", url]);
    let advertised = git(upstream.path(), &["rev-parse", "HEAD"]);
    let local = git(root, &["rev-parse", "refs/remotes/origin/release"]);
    assert_ne!(local, advertised);
    assert_eq!(trusted_agy_uncontained_consent(root).unwrap(), None);
    // Once its object is here, the advertised commit grants under its own
    // SHA, even with the local tracking ref left elsewhere.
    git(root, &["fetch", "-q", "origin", "release"]);
    git(root, &["update-ref", "refs/remotes/origin/release", &local]);
    let consent = trusted_agy_uncontained_consent(root).unwrap().unwrap();
    assert_eq!(consent.commit, advertised);
}

// With no configured origin remote, a repository at ./origin is not the
// remote: nothing is discovered and nothing is granted. trace:STORY-4076 | ai:claude
#[test]
fn story_4076_no_configured_origin_grants_nothing() {
    let dir = repo("agy = \"none\"", false);
    let root = dir.path();
    git(root, &["update-ref", "refs/remotes/origin/main", "HEAD"]);
    let local = root.join("origin");
    git(root, &["init", "-q", "-b", "main", "origin"]);
    let id = ["-c", "user.name=t", "-c", "user.email=t@t"];
    git(
        &local,
        &[&id[..], &["commit", "-q", "--allow-empty", "-m", "x"]].concat(),
    );
    // The fixture is live: ls-remote reads ./origin as the remote.
    let advertised = git(root, &["ls-remote", "--symref", "origin", "HEAD"]);
    assert!(
        advertised.starts_with("ref: refs/heads/main"),
        "{advertised}"
    );
    assert_eq!(trusted_agy_uncontained_consent(root).unwrap(), None);
    let origin_head = "refs/remotes/origin/HEAD";
    git(
        root,
        &["symbolic-ref", origin_head, "refs/remotes/origin/main"],
    );
    assert_eq!(trusted_agy_uncontained_consent(root).unwrap(), None);
}

// A published policy with a byte that is not UTF-8 is unreadable, so it
// grants nothing; a lossy decode would still have read "none".
// trace:STORY-4076 | ai:claude
#[test]
fn story_4076_malformed_utf8_policy_is_unreadable() {
    let dir = repo("agy = \"none\"", true);
    let root = dir.path();
    let path = root.join(".aida/config.toml");
    let mut body = std::fs::read(&path).unwrap();
    body.extend_from_slice(b"# \xff\n");
    std::fs::write(&path, body).unwrap();
    git(root, &["commit", "-qam", "malformed byte"]);
    git(root, &["update-ref", "refs/remotes/origin/main", "HEAD"]);
    let error = trusted_agy_uncontained_consent(root).unwrap_err();
    assert!(
        format!("{error:#}").contains("not valid UTF-8"),
        "{error:#}"
    );
}

// A shared checkout trusted through a GIT_CONFIG_GLOBAL safe.directory still
// resolves the merge policy and the standing choice; the consent scrub keeps
// config variables. trace:STORY-4076 | ai:claude
#[test]
fn story_4076_global_safe_directory_still_applies() {
    if crate::test_env::run_path_isolated_test() {
        return;
    }
    use crate::trusted_config::{merge_default_branch_sha, read_config_at_sha_for_merge};
    let dir = repo("agy = \"none\"", true);
    let root = dir.path();
    let origin = git(root, &["rev-parse", "refs/remotes/origin/main"]);
    let global = tempfile::NamedTempFile::new().unwrap();
    std::fs::write(global.path(), "[safe]\n\tdirectory = *\n").unwrap();
    let _env = crate::test_env::EnvVarsGuard::set(&[
        ("GIT_TEST_ASSUME_DIFFERENT_OWNER", "1"),
        ("GIT_CONFIG_GLOBAL", global.path().to_str().unwrap()),
    ]);
    assert_eq!(merge_default_branch_sha(root), Ok(Some(origin.clone())));
    let body = read_config_at_sha_for_merge(root, &origin)
        .unwrap()
        .unwrap();
    assert!(body.contains("\"none\""), "{body}");
    let consent = trusted_agy_uncontained_consent(root).unwrap().unwrap();
    assert_eq!(consent.commit, origin);
    // Control: without that entry Git refuses the checkout as foreign-owned.
    std::fs::write(global.path(), "").unwrap();
    assert!(read_config_at_sha_for_merge(root, &origin).is_err());
    assert_eq!(trusted_agy_uncontained_consent(root).unwrap(), None);
}

// T7: the setting never admits a contained (headless) Antigravity launch.
#[test]
fn story_home_1053_headless_preflight_still_refuses_with_setting() {
    for vendors in ["agy = \"none\"", "antigravity = \"none\""] {
        let dir = repo(vendors, true);
        for vendor in ["agy", "antigravity"] {
            let error = crate::session::containment_posture_in(dir.path(), vendor, true)
                .unwrap_err()
                .to_string();
            assert!(error.contains("interactive operator start"), "{error}");
        }
    }
}

// Rows written before the field existed still read, without a config source.
#[test]
fn story_home_1053_old_uncontained_launch_row_deserializes() {
    let old = r#"{"event":"UncontainedLaunch","vendor":"v","operator_shell_name":"o","containment_debt":"d","cwd":"/w","failure":null}"#;
    let kind: crate::events::EventKind = serde_json::from_str(old).unwrap();
    assert!(matches!(
        kind,
        crate::events::EventKind::UncontainedLaunch {
            consent_source: None,
            ..
        }
    ));
}
