//! Fail-closed confirmation for supervised launches that disable tool prompts.
// trace:TASK-1500 | ai:codex

use std::path::Path;

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct ConfirmBypass {
    pub on: bool,
    pub source: String,
    pub project_config_error: Option<&'static str>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum BypassSource {
    Configured,
    Explicit,
    Background,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum Decision {
    Proceed,
    Prompt,
    DowngradeNative,
    Refuse,
}

pub(crate) fn load(project_root: &Path) -> ConfirmBypass {
    // trace:STORY-4100 | ai:codex
    use crate::trusted_config::{local_policy_default_sha, read_local_policy_at_sha};
    load_with(
        project_root,
        local_policy_default_sha,
        read_local_policy_at_sha,
    )
}

pub(crate) fn load_for_bypass(project_root: &Path) -> ConfirmBypass {
    use crate::trusted_config::{read_config_at_sha_for_merge, trusted_default_branch_sha};
    load_with(
        project_root,
        trusted_default_branch_sha,
        read_config_at_sha_for_merge,
    )
}

fn load_with(
    project_root: &Path,
    resolve_sha: impl FnOnce(&Path) -> Option<String>,
    read: impl FnOnce(&Path, &str) -> Result<Option<String>, String>,
) -> ConfirmBypass {
    let user_path = crate::aida_home_dir().map(|h| h.join(".aida/config.toml"));
    let user_value = user_path.as_deref().and_then(read_value);
    // trace:TASK-HOME-2162 trace:TASK-4369 | ai:codex
    let project_text = match resolve_sha(project_root) {
        Some(sha) => match read(project_root, &sha) {
            Ok(body) => body,
            Err(_) => return require_confirmation("trusted project config is unreadable"),
        },
        None => {
            return require_confirmation("the trusted default-branch commit could not be resolved")
        }
    };
    let project_malformed = project_text
        .as_deref()
        .is_some_and(|body| body.parse::<toml::Value>().is_err());
    let project_value = project_text.as_deref().and_then(parse_value);
    // A project may require consent, but cannot revoke the human's choice.
    // The trusted-config fallback to a local default branch is acceptable: this
    // project scope only tightens the consent requirement. trace:TASK-1500
    resolve(user_value, project_value, project_malformed)
}

fn resolve(
    user_value: Option<bool>,
    project_value: Option<bool>,
    project_malformed: bool,
) -> ConfirmBypass {
    if project_malformed {
        return require_confirmation("trusted project config is malformed");
    }
    let on = user_value != Some(false) || project_value == Some(true);
    let source = if project_value == Some(true) {
        "trusted project require".to_string()
    } else if user_value == Some(false) {
        "user config".to_string()
    } else if user_value == Some(true) {
        "user config".to_string()
    } else if project_value == Some(false) {
        "project false ignored".to_string()
    } else {
        "default".to_string()
    };
    ConfirmBypass {
        on,
        source,
        project_config_error: None,
    }
}

fn require_confirmation(cause: &'static str) -> ConfirmBypass {
    ConfirmBypass {
        on: true,
        source: cause.to_string(),
        project_config_error: Some(cause),
    }
}

fn read_value(path: &Path) -> Option<bool> {
    let body = std::fs::read_to_string(path).ok()?;
    parse_value(&body)
}

fn parse_value(body: &str) -> Option<bool> {
    let doc: toml::Value = body.parse().ok()?;
    doc.get("agents")?.get("confirm_bypass")?.as_bool()
}

pub(crate) fn has_user_setting(body: &str) -> bool {
    body.parse::<toml::Value>()
        .ok()
        .and_then(|doc| {
            doc.get("agents")
                .and_then(|a| a.get("confirm_bypass"))
                .cloned()
        })
        .is_some()
}

pub(crate) fn decide(bypass: bool, source: BypassSource, confirm: bool, tty: bool) -> Decision {
    if !bypass || !confirm {
        return Decision::Proceed;
    }
    if tty {
        Decision::Prompt
    } else if matches!(source, BypassSource::Explicit | BypassSource::Background) {
        Decision::Refuse
    } else {
        Decision::DowngradeNative
    }
}

pub(crate) fn prompt(agent: &str) -> bool {
    use std::io::Write as _;
    eprint!(
        "  {agent} will launch with permission prompts turned off. Continue with bypass? [y/N] "
    );
    let _ = std::io::stderr().flush();
    let mut answer = String::new();
    std::io::BufRead::read_line(&mut std::io::stdin().lock(), &mut answer).is_ok()
        && matches!(answer.trim().to_ascii_lowercase().as_str(), "y" | "yes")
}

/// Indices carrying a load-bearing bypass spelling, shared by detection and stripping.
// trace:BUG-1720 | ai:codex
pub(crate) fn bypass_arg_indices(args: &[String]) -> Vec<usize> {
    let mut indices = Vec::new();
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--permission-mode" if args.get(i + 1).is_some_and(|v| v == "bypassPermissions") => {
                indices.extend([i, i + 1]);
                i += 2;
            }
            "--permission-mode=bypassPermissions"
            | "--dangerously-bypass-approvals-and-sandbox"
            | "--dangerously-skip-permissions" => {
                indices.push(i);
                i += 1;
            }
            _ => i += 1,
        }
    }
    indices
}

pub(crate) fn args_have_bypass(args: &[String]) -> bool {
    !bypass_arg_indices(args).is_empty()
}

pub(crate) fn strip_bypass_flags(args: &mut Vec<String>) {
    // trace:TASK-206 | ai:codex
    let bypass_indices = bypass_arg_indices(args);
    let mut index = 0;
    args.retain(|_| {
        let keep = !bypass_indices.contains(&index);
        index += 1;
        keep
    });
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    pub(crate) fn remove_loose_object(root: &Path, revision: &str) {
        let object = git(root, &["rev-parse", revision]);
        let (fanout, filename) = object.split_at(2);
        std::fs::remove_file(root.join(".git/objects").join(fanout).join(filename)).unwrap();
        let out = crate::test_git::git_command()
            .current_dir(root)
            .args(["cat-file", "-e", &object])
            .output()
            .unwrap();
        assert!(!out.status.success(), "object {object} is still readable");
    }

    fn git(root: &Path, args: &[&str]) -> String {
        let out = crate::test_git::git_command()
            .current_dir(root)
            .args(args)
            .output()
            .unwrap();
        assert!(out.status.success(), "git {args:?}: {out:?}");
        String::from_utf8(out.stdout).unwrap().trim().to_owned()
    }

    pub(crate) fn project(body: Option<&str>) -> tempfile::TempDir {
        let root = tempfile::tempdir().unwrap();
        crate::test_git::commit_fixture(root.path());
        if let Some(body) = body {
            write_config(root.path(), body);
            git(root.path(), &["add", ".aida/config.toml"]);
            git(
                root.path(),
                &[
                    "-c",
                    "user.name=fixture",
                    "-c",
                    "user.email=fixture@example.invalid",
                    "commit",
                    "-qm",
                    "project config",
                ],
            );
        }
        git(
            root.path(),
            &["update-ref", "refs/remotes/origin/main", "HEAD"],
        );
        git(
            root.path(),
            &[
                "symbolic-ref",
                "refs/remotes/origin/HEAD",
                "refs/remotes/origin/main",
            ],
        );
        root
    }

    fn write_config(root: &Path, body: &str) {
        std::fs::create_dir_all(root.join(".aida")).unwrap();
        std::fs::write(root.join(".aida/config.toml"), body).unwrap();
    }

    #[test]
    fn task_2162_confirm_bypass_with_a_private_user_opt_out() {
        if crate::test_env::run_path_isolated_test() {
            return;
        }
        let home = tempfile::tempdir().unwrap();
        write_config(home.path(), "[agents]\nconfirm_bypass = false");
        let _home = crate::test_env::EnvVarGuard::set("AIDA_HOME", home.path());

        let required = project(Some("[agents]\nconfirm_bypass = true # required"));
        assert!(load(required.path()).on);
        remove_loose_object(required.path(), "HEAD:.aida/config.toml");
        let unreadable = load(required.path());
        assert!(
            unreadable.on,
            "unreadable project config must require confirmation: {unreadable:?}"
        );
        assert!(unreadable.source.contains("trusted project config"));

        let malformed = project(Some("[agents"));
        let setting = load(malformed.path());
        assert!(setting.on);
        assert!(setting.source.contains("trusted project config"));

        for root in [project(None), project(Some("[agents]"))] {
            let setting = load(root.path());
            assert!(!setting.on, "{setting:?}");
            assert_eq!(setting.source, "user config");
        }
    }

    #[test]
    fn task_4369_unreadable_bypass_requires_confirmation_with_user_opt_out() {
        if crate::test_env::run_path_isolated_test() {
            return;
        }
        let home = tempfile::tempdir().unwrap();
        write_config(home.path(), "[agents]\nconfirm_bypass = false");
        let _home = crate::test_env::EnvVarGuard::set("AIDA_HOME", home.path());

        let unresolved = tempfile::tempdir().unwrap();
        let setting = load(unresolved.path());
        assert!(setting.on, "{setting:?}");
        assert_eq!(
            setting.project_config_error,
            Some("the trusted default-branch commit could not be resolved")
        );
        assert!(!load(project(None).path()).on);
    }

    #[test]
    fn task_2162_agent_bypass_gate_with_unreadable_project_config() {
        if let Some(output) = crate::test_env::run_path_isolated_test_output() {
            let stderr = String::from_utf8(output.stderr).unwrap();
            assert_eq!(
                stderr
                    .lines()
                    .filter(|line| line.contains("trusted project config"))
                    .count(),
                2,
                "{stderr}"
            );
            return;
        }
        assert!(!crate::authority_stdin_is_terminal());
        let home = tempfile::tempdir().unwrap();
        write_config(home.path(), "[agents]\nconfirm_bypass = false");
        let _home = crate::test_env::EnvVarGuard::set("AIDA_HOME", home.path());
        let root = project(Some("[agents]\nconfirm_bypass = true"));
        remove_loose_object(root.path(), "HEAD:.aida/config.toml");

        let gate = |args: &mut Vec<String>, explicit| {
            crate::launch_defaults::gate_agent_bypass(root.path(), "agent", args, false, explicit)
        };
        let mut args = vec![
            "--permission-mode=bypassPermissions".into(),
            "prompt".into(),
        ];
        let error = gate(&mut args, true).unwrap_err().to_string();
        assert!(
            error.contains("bypass needs confirmation at a terminal"),
            "{error}"
        );
        assert!(!error.contains("confirm_bypass = false"), "{error}");
        assert!(args_have_bypass(&args));

        gate(&mut args, false).unwrap();
        assert_eq!(args, ["prompt"]);
        gate(&mut args, true).unwrap();
        assert_eq!(args, ["prompt"]);
    }

    #[test]
    fn detects_equals_bypass_permission_mode() {
        let args = vec!["--permission-mode=bypassPermissions".into()];
        assert!(
            args_have_bypass(&args),
            "equals-form bypass must trigger confirmation"
        );
    }

    #[test]
    fn detects_only_paired_bare_bypass_permission_mode() {
        let positional = vec!["bypassPermissions".into()];
        assert!(
            !args_have_bypass(&positional),
            "bare positional token is not a bypass flag"
        );
        let pair = vec!["--permission-mode".into(), "bypassPermissions".into()];
        assert!(
            args_have_bypass(&pair),
            "permission-mode pair must trigger confirmation"
        );
    }

    #[test]
    fn bypass_detection_and_stripping_are_symmetric() {
        let cases = [
            vec!["--permission-mode=bypassPermissions".into()],
            vec!["--permission-mode".into(), "bypassPermissions".into()],
            vec!["--dangerously-bypass-approvals-and-sandbox".into()],
            vec!["--dangerously-skip-permissions".into()],
            vec![
                "bypassPermissions".into(),
                "--permission-mode".into(),
                "acceptEdits".into(),
            ],
            vec![
                "prefix".into(),
                "--permission-mode".into(),
                "bypassPermissions".into(),
                "tail".into(),
            ],
        ];
        for mut args in cases {
            if args_have_bypass(&args) {
                strip_bypass_flags(&mut args);
                assert!(
                    !args_have_bypass(&args),
                    "stripping detected bypass args must clear detection"
                );
            }
        }
    }

    #[test]
    fn confirm_bypass_decision_matrix() {
        assert_eq!(
            decide(false, BypassSource::Configured, true, false),
            Decision::Proceed
        );
        assert_eq!(
            decide(true, BypassSource::Configured, false, false),
            Decision::Proceed
        );
        assert_eq!(
            decide(true, BypassSource::Configured, true, true),
            Decision::Prompt
        );
        assert_eq!(
            decide(true, BypassSource::Configured, true, false),
            Decision::DowngradeNative
        );
        assert_eq!(
            decide(true, BypassSource::Explicit, true, false),
            Decision::Refuse
        );
        assert_eq!(
            decide(true, BypassSource::Background, true, false),
            Decision::Refuse
        );
    }

    #[test]
    fn project_false_does_not_disable_confirmation() {
        assert!(resolve(None, Some(false), false).on);
        assert_eq!(
            resolve(None, Some(false), false).source,
            "project false ignored"
        );
        assert!(resolve(Some(false), Some(true), false).on);
        assert!(!resolve(Some(false), Some(false), false).on);
        assert!(!resolve(Some(false), None, false).on);
    }

    #[test]
    fn absent_and_unreadable_config_fail_closed() {
        assert!(resolve(None, None, false).on);
        assert!(resolve(Some(false), None, true).on);
    }

    #[test]
    fn strips_only_bypass_permission_mode_pair() {
        // trace:TASK-206 | ai:codex
        let mut args = vec![
            "before".into(),
            "--permission-mode".into(),
            "bypassPermissions".into(),
            "after".into(),
        ];
        strip_bypass_flags(&mut args);
        assert_eq!(args, ["before", "after"]);
    }

    #[test]
    fn preserves_non_bypass_permission_mode_values() {
        // trace:TASK-206 | ai:codex
        let mut args = vec![
            "--permission-mode".into(),
            "acceptEdits".into(),
            "next".into(),
        ];
        strip_bypass_flags(&mut args);
        assert_eq!(args, ["--permission-mode", "acceptEdits", "next"]);
    }

    #[test]
    fn strips_equals_bypass_and_preserves_equals_non_bypass() {
        // trace:TASK-206 | ai:codex
        let mut args = vec![
            "--permission-mode=bypassPermissions".into(),
            "--permission-mode=acceptEdits".into(),
        ];
        strip_bypass_flags(&mut args);
        assert_eq!(args, ["--permission-mode=acceptEdits"]);
    }

    #[test]
    fn strips_dangerous_flags_wherever_they_appear() {
        // trace:TASK-206 | ai:codex
        let mut args = vec![
            "--dangerously-skip-permissions".into(),
            "one".into(),
            "--dangerously-bypass-approvals-and-sandbox".into(),
            "two".into(),
        ];
        strip_bypass_flags(&mut args);
        assert_eq!(args, ["one", "two"]);
    }

    #[test]
    fn preserves_unpaired_bypass_tokens_and_trailing_permission_flag() {
        // trace:TASK-206 | ai:codex
        let mut args = vec![
            "bypassPermissions".into(),
            "--permission-mode".into(),
            "bypassPermissionsExtra".into(),
            "tail".into(),
            "--permission-mode".into(),
        ];
        strip_bypass_flags(&mut args);
        assert_eq!(
            args,
            [
                "bypassPermissions",
                "--permission-mode",
                "bypassPermissionsExtra",
                "tail",
                "--permission-mode"
            ]
        );
    }
}
