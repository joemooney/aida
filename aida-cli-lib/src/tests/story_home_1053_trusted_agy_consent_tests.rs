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
