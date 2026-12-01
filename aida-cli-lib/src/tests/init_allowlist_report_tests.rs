//! `aida init --report-allowlists`: detection and the per-agent report.
//! trace:STORY-2838 | ai:claude

use super::*;

fn git(root: &Path, args: &[&str]) {
    let status = crate::test_git::git_command()
        .arg("-C")
        .arg(root)
        .args(args)
        .output()
        .expect("git runs");
    assert!(status.status.success(), "git {args:?} failed: {status:?}");
}

fn claude_and_codex() -> AgentSelection {
    AgentSelection {
        claude: true,
        codex: true,
        antigravity: false,
    }
}

fn setting<'a>(report: &'a AllowlistReport, agent: &str, key: &str) -> &'a SettingEntry {
    report
        .agents
        .iter()
        .find(|a| a.agent == agent)
        .unwrap_or_else(|| panic!("agent {agent} reported"))
        .settings
        .iter()
        .find(|s| s.key == key)
        .unwrap_or_else(|| panic!("{agent} {key} reported"))
}

const GITHUB_HOSTS: [&str; 4] = [
    "api.github.com",
    "codeload.github.com",
    "github.com",
    "objects.githubusercontent.com",
];

/// Any token shaped like an internal spec ID (`ABC-123`).
fn has_spec_id(text: &str) -> bool {
    text.split(|c: char| !(c.is_ascii_alphanumeric() || c == '-'))
        .any(|tok| {
            tok.split_once('-').is_some_and(|(prefix, num)| {
                prefix.len() >= 2
                    && prefix.bytes().all(|b| b.is_ascii_uppercase())
                    && !num.is_empty()
                    && num.bytes().all(|b| b.is_ascii_digit())
            })
        })
}

#[test]
fn github_remote_with_claude_and_codex_names_github_hosts_per_agent() {
    let dir = tempfile::tempdir().unwrap();
    git(dir.path(), &["init", "-q"]);
    git(
        dir.path(),
        &[
            "remote",
            "add",
            "origin",
            "https://github.com/acme/widget.git",
        ],
    );
    git(
        dir.path(),
        &[
            "remote",
            "add",
            "mirror",
            "git@GitLab.Example.com:acme/widget.git",
        ],
    );

    let remotes = read_git_remotes(dir.path());
    let report = build_allowlist_report(claude_and_codex(), forge_hosts_from_remotes(&remotes));

    let hosts: Vec<&str> = report.forge_hosts.iter().map(|f| f.host.as_str()).collect();
    let mut expected: Vec<&str> = GITHUB_HOSTS.to_vec();
    expected.push("gitlab.example.com");
    expected.sort();
    assert_eq!(hosts, expected);
    let gh = report
        .forge_hosts
        .iter()
        .find(|f| f.host == "github.com")
        .unwrap();
    assert_eq!(gh.remotes, vec!["origin".to_string()]);

    let claude = setting(&report, "claude", "sandbox.network.allowedDomains");
    assert_eq!(claude.file, ".claude/settings.json");
    let codex = setting(&report, "codex", "contained.allowed_hosts");
    for host in GITHUB_HOSTS {
        assert!(
            claude.entries.iter().any(|h| h == host),
            "claude lacks {host}"
        );
        assert!(
            codex.entries.iter().any(|h| h == host),
            "codex lacks {host}"
        );
    }
    assert_eq!(
        setting(&report, "codex", "contained.vendors.codex").entries,
        vec!["native".to_string()]
    );
    assert!(report.agents.iter().all(|a| a.agent != "antigravity"));
    assert!(report.dry_run);

    let json = serde_json::to_value(&report).unwrap();
    assert_eq!(json["dry_run"], serde_json::json!(true));
    assert_eq!(json["agents"][0]["agent"], "claude");

    let human = render_allowlist_report(&report);
    assert!(human.contains("github.com  (origin)"), "{human}");
    assert!(human.contains("would set"), "{human}");
    assert!(!has_spec_id(&human), "internal ID in user text: {human}");
}

#[test]
fn no_remote_reports_no_forge_hosts() {
    let dir = tempfile::tempdir().unwrap();
    git(dir.path(), &["init", "-q"]);

    let report = build_allowlist_report(
        claude_and_codex(),
        forge_hosts_from_remotes(&read_git_remotes(dir.path())),
    );
    assert!(report.forge_hosts.is_empty());
    assert!(setting(&report, "claude", "sandbox.network.allowedDomains")
        .entries
        .is_empty());
    assert!(setting(&report, "codex", "contained.allowed_hosts")
        .entries
        .is_empty());
    let human = render_allowlist_report(&report);
    assert!(human.contains("none detected"), "{human}");
    assert!(!has_spec_id(&human), "internal ID in user text: {human}");
}

#[test]
fn local_and_malformed_remotes_contribute_no_hosts() {
    let remotes: Vec<(String, String)> = [
        ("local", "/srv/git/widget.git"),
        ("rel", "../widget"),
        ("file", "file:///srv/git/widget.git"),
        ("ip", "ssh://git@10.0.0.5/widget.git"),
        ("bare", "ssh://localhost/widget.git"),
        ("port", "ssh://git@git.example.org:2222/widget.git"),
    ]
    .iter()
    .map(|(n, u)| (n.to_string(), u.to_string()))
    .collect();
    let hosts = forge_hosts_from_remotes(&remotes);
    assert_eq!(
        hosts,
        vec![ForgeHost {
            host: "git.example.org".to_string(),
            remotes: vec!["port".to_string()],
        }]
    );
}

#[test]
fn spec_id_detector_flags_ids_only() {
    assert!(has_spec_id("see STORY-12 now"));
    assert!(!has_spec_id(
        "sandbox.network.allowedDomains api.github.com"
    ));
}

const USER_CONFIG: &str = "# my config\n[contained]\nallowed_hosts = [\"crates.io\"] # mine\n";
const USER_SETTINGS: &str =
    "{\"model\": \"x\", \"sandbox\": {\"network\": {\"allowedDomains\": [\"example.org\"]}}}\n";

/// A github-remote repo with a user's own config and Claude settings.
fn seeded_repo() -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    git(dir.path(), &["init", "-q"]);
    git(
        dir.path(),
        &["remote", "add", "origin", "git@github.com:acme/widget.git"],
    );
    std::fs::create_dir_all(dir.path().join(".aida")).unwrap();
    std::fs::create_dir_all(dir.path().join(".claude")).unwrap();
    std::fs::write(dir.path().join(".aida/config.toml"), USER_CONFIG).unwrap();
    std::fs::write(dir.path().join(".claude/settings.json"), USER_SETTINGS).unwrap();
    dir
}

fn read(dir: &Path, file: &str) -> String {
    std::fs::read_to_string(dir.join(file)).unwrap()
}

#[test]
fn write_adds_reported_entries_keeps_user_entries_and_is_idempotent() {
    let dir = seeded_repo();
    let root = dir.path();
    run_report_allowlists(root, Some("claude,codex"), false, true, false).unwrap();

    let settings: serde_json::Value =
        serde_json::from_str(&read(root, ".claude/settings.json")).unwrap();
    let domains = settings["sandbox"]["network"]["allowedDomains"]
        .as_array()
        .unwrap();
    assert_eq!(domains[0], "example.org", "user domain kept first");
    assert_eq!(settings["model"], "x", "other keys kept");
    let config = read(root, ".aida/config.toml");
    assert!(config.contains("# my config") && config.contains("# mine"));
    let parsed: toml::Value = toml::from_str(&config).unwrap();
    let hosts = parsed["contained"]["allowed_hosts"].as_array().unwrap();
    assert_eq!(hosts[0].as_str(), Some("crates.io"), "user host kept first");
    for host in GITHUB_HOSTS {
        assert!(domains.iter().any(|d| d == host), "claude lacks {host}");
        assert!(hosts.iter().any(|h| h.as_str() == Some(host)), "no {host}");
    }
    assert_eq!(hosts.len(), 1 + GITHUB_HOSTS.len(), "no duplicates");
    assert_eq!(
        parsed["contained"]["vendors"]["codex"].as_str(),
        Some("native")
    );

    // A second run plans nothing and leaves both files byte-identical.
    let (before_cfg, before_json) = (config, read(root, ".claude/settings.json"));
    let report = build_allowlist_report(
        claude_and_codex(),
        forge_hosts_from_remotes(&read_git_remotes(root)),
    );
    assert!(plan_allowlist_writes(root, &report).unwrap().is_empty());
    run_report_allowlists(root, Some("claude,codex"), false, true, false).unwrap();
    assert_eq!(read(root, ".aida/config.toml"), before_cfg);
    assert_eq!(read(root, ".claude/settings.json"), before_json);
}

#[test]
fn without_write_no_file_changes() {
    let dir = seeded_repo();
    let root = dir.path();
    let report = build_allowlist_report(
        claude_and_codex(),
        forge_hosts_from_remotes(&read_git_remotes(root)),
    );
    let edits = plan_allowlist_writes(root, &report).unwrap();
    assert!(!edits.is_empty(), "there is something to write");
    let diff = render_planned_edits(&edits);
    assert!(diff.contains("+ api.github.com"), "{diff}");
    assert!(!has_spec_id(&diff), "internal ID in user text: {diff}");
    // JSON output never prompts, so this is the non-interactive report path.
    run_report_allowlists(root, Some("claude,codex"), true, false, false).unwrap();
    assert_eq!(read(root, ".aida/config.toml"), USER_CONFIG);
    assert_eq!(read(root, ".claude/settings.json"), USER_SETTINGS);
}

#[test]
fn write_keeps_a_user_set_vendor_posture_and_skips_unselected_agents() {
    let dir = seeded_repo();
    let root = dir.path();
    let cfg = format!("{USER_CONFIG}\n[contained.vendors]\ncodex = \"aida\"\n");
    std::fs::write(root.join(".aida/config.toml"), &cfg).unwrap();
    run_report_allowlists(root, Some("antigravity,codex"), false, true, false).unwrap();
    let parsed: toml::Value = toml::from_str(&read(root, ".aida/config.toml")).unwrap();
    assert_eq!(
        parsed["contained"]["vendors"]["codex"].as_str(),
        Some("aida")
    );
    assert!(parsed["contained"]["allowed_hosts"]
        .as_array()
        .unwrap()
        .iter()
        .any(|h| h.as_str() == Some("github.com")));
    // Claude is not selected: its settings file is untouched.
    assert_eq!(read(root, ".claude/settings.json"), USER_SETTINGS);
}

#[test]
fn a_dir_nested_in_an_enclosing_repo_reports_no_remotes() {
    let dir = seeded_repo();
    let nested = dir.path().join("sub");
    std::fs::create_dir_all(&nested).unwrap();
    assert!(read_git_remotes(&nested).is_empty());
    assert!(!read_git_remotes(dir.path()).is_empty());
}

#[test]
fn write_refuses_before_any_change_when_a_target_is_unusable() {
    let dir = seeded_repo();
    let root = dir.path();
    std::fs::remove_file(root.join(".aida/config.toml")).unwrap();
    let err = run_report_allowlists(root, Some("claude"), false, true, false).unwrap_err();
    assert!(err.to_string().contains("aida init"), "{err}");
    assert_eq!(read(root, ".claude/settings.json"), USER_SETTINGS);
    assert!(!root.join(".aida/config.toml").exists());
}

#[cfg(unix)]
#[test]
fn write_refuses_a_linked_settings_folder_that_leads_outside() {
    let dir = seeded_repo();
    let root = dir.path();
    let outside = tempfile::tempdir().unwrap();
    std::fs::write(outside.path().join("settings.json"), USER_SETTINGS).unwrap();
    std::fs::remove_dir_all(root.join(".claude")).unwrap();
    std::os::unix::fs::symlink(outside.path(), root.join(".claude")).unwrap();
    let err = run_report_allowlists(root, Some("claude"), false, true, false).unwrap_err();
    assert!(err.to_string().contains("linked folder"), "{err}");
    assert!(
        !has_spec_id(&err.to_string()),
        "internal ID in user text: {err}"
    );
    assert_eq!(read(outside.path(), "settings.json"), USER_SETTINGS);
    assert_eq!(
        read(root, ".aida/config.toml"),
        USER_CONFIG,
        "refused before any change"
    );
}

#[cfg(unix)]
#[test]
fn write_keeps_the_users_key_order_and_replaces_the_file_atomically() {
    use std::os::unix::fs::MetadataExt;
    let dir = seeded_repo();
    let root = dir.path();
    let body = "{\"zeta\": 1, \"sandbox\": {\"network\": {\"allowedDomains\": []}, \
                \"enabled\": true}, \"alpha\": [{\"z\": 1, \"a\": 2}]}\n";
    std::fs::write(root.join(".claude/settings.json"), body).unwrap();
    let before = std::fs::metadata(root.join(".claude/settings.json"))
        .unwrap()
        .ino();
    run_report_allowlists(root, Some("claude"), false, true, false).unwrap();
    let after = read(root, ".claude/settings.json");
    let pos = |needle: &str| {
        after
            .find(needle)
            .unwrap_or_else(|| panic!("{needle}: {after}"))
    };
    assert!(pos("\"zeta\"") < pos("\"sandbox\"") && pos("\"sandbox\"") < pos("\"alpha\""));
    assert!(pos("\"network\"") < pos("\"enabled\"") && pos("\"z\"") < pos("\"a\""));
    assert!(after.contains("api.github.com"), "{after}");
    let ino = std::fs::metadata(root.join(".claude/settings.json"))
        .unwrap()
        .ino();
    assert_ne!(before, ino, "replaced by rename, not rewritten in place");
    let names: Vec<_> = std::fs::read_dir(root.join(".claude")).unwrap().collect();
    assert_eq!(names.len(), 1, "no staging file left behind");
}

#[cfg(unix)]
#[test]
fn write_aborts_on_an_unreadable_settings_file_and_leaves_it_untouched() {
    use std::os::unix::fs::PermissionsExt;
    let dir = seeded_repo();
    let path = dir.path().join(".claude/settings.json");
    let report = build_allowlist_report(
        claude_and_codex(),
        forge_hosts_from_remotes(&read_git_remotes(dir.path())),
    );
    let edits = plan_allowlist_writes(dir.path(), &report).unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o000)).unwrap();
    // Root reads a 0000 file anyway, so there is no read error to provoke.
    if std::fs::read(&path).is_err() {
        let err =
            run_report_allowlists(dir.path(), Some("claude"), false, true, false).unwrap_err();
        assert!(format!("{err:#}").contains("Permission denied"), "{err:#}");
        // Unreadable only once planned: the writer itself still refuses.
        let err = apply_allowlist_writes(dir.path(), &edits).unwrap_err();
        assert!(
            format!("{err:#}").contains("nothing was written"),
            "{err:#}"
        );
        let mode = std::fs::metadata(&path).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o000, "file not replaced");
    }
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
    assert_eq!(read(dir.path(), ".claude/settings.json"), USER_SETTINGS);
}

#[cfg(unix)]
#[test]
fn write_keeps_the_settings_mode_and_creates_a_new_file_0600() {
    use std::os::unix::fs::{MetadataExt, PermissionsExt};
    let dir = seeded_repo();
    let path = dir.path().join(".claude/settings.json");
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
    let uid = std::fs::metadata(&path).unwrap().uid();
    run_report_allowlists(dir.path(), Some("claude"), false, true, false).unwrap();
    let meta = std::fs::metadata(&path).unwrap();
    assert!(read(dir.path(), ".claude/settings.json").contains("api.github.com"));
    assert_eq!(meta.mode() & 0o7777, 0o600, "0600 kept, not widened");
    assert_eq!(meta.uid(), uid, "owner kept");

    std::fs::remove_file(&path).unwrap();
    run_report_allowlists(dir.path(), Some("claude"), false, true, false).unwrap();
    let mode = std::fs::metadata(&path).unwrap().mode();
    assert_eq!(mode & 0o7777, 0o600, "new settings file is owner-only");

    // A set-id original keeps its permission bits only. trace:STORY-2838 | ai:claude
    for (before, after) in [(0o4755, 0o755), (0o2644, 0o644)] {
        std::fs::write(&path, USER_SETTINGS).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(before)).unwrap();
        run_report_allowlists(dir.path(), Some("claude"), false, true, false).unwrap();
        let mode = std::fs::metadata(&path).unwrap().mode();
        assert_eq!(
            mode & 0o7777,
            after,
            "no set-id bit after rewriting {before:o}"
        );
    }
}

/// A wrong-shaped value in a later file is found while planning, before the
/// earlier file is touched. trace:STORY-2838 | ai:claude
#[test]
fn a_wrong_shaped_setting_is_refused_while_planning_and_nothing_is_written() {
    for (cfg, at) in [
        ("[contained]\nallowed_hosts = \"crates.io\"\n", "a list"),
        ("contained = 3\n", "a table"),
        ("[contained]\nvendors = \"native\"\n", "a table"),
    ] {
        let dir = seeded_repo();
        let root = dir.path();
        std::fs::write(root.join(".aida/config.toml"), cfg).unwrap();
        let err =
            run_report_allowlists(root, Some("claude,codex"), false, true, false).unwrap_err();
        let msg = format!("{err:#}");
        assert!(
            msg.contains(at) && msg.contains("nothing was written"),
            "{msg}"
        );
        assert!(!has_spec_id(&msg), "internal ID in user text: {msg}");
        assert_eq!(read(root, ".claude/settings.json"), USER_SETTINGS);
        assert_eq!(read(root, ".aida/config.toml"), cfg);
    }
    let dir = seeded_repo();
    let root = dir.path();
    std::fs::write(root.join(".claude/settings.json"), "{\"sandbox\": []}\n").unwrap();
    let err = run_report_allowlists(root, Some("claude"), false, true, false).unwrap_err();
    assert!(format!("{err:#}").contains("a table"), "{err:#}");
    assert_eq!(read(root, ".aida/config.toml"), USER_CONFIG);
}

/// Without --write, the [y/N] answer decides: yes writes, no (the default)
/// writes nothing, and JSON output never asks. trace:STORY-2838 | ai:claude
#[test]
fn the_interactive_confirm_writes_on_yes_and_nothing_on_no() {
    let dir = seeded_repo();
    let root = dir.path();
    let selection = parse_agent_selection("claude").unwrap();
    let mut asked = 0;
    run_report_allowlists_with(
        root,
        selection,
        false,
        false,
        true,
        false,
        None,
        &mut || {
            asked += 1;
            Ok(false)
        },
    )
    .unwrap();
    assert_eq!(asked, 1, "a terminal run asks once");
    assert_eq!(read(root, ".claude/settings.json"), USER_SETTINGS);
    assert_eq!(read(root, ".aida/config.toml"), USER_CONFIG);

    run_report_allowlists_with(
        root,
        selection,
        true,
        false,
        false,
        false,
        None,
        &mut || panic!("JSON output never prompts"),
    )
    .unwrap();
    assert_eq!(read(root, ".aida/config.toml"), USER_CONFIG);

    run_report_allowlists_with(
        root,
        selection,
        false,
        false,
        true,
        false,
        None,
        &mut || Ok(true),
    )
    .unwrap();
    assert!(read(root, ".claude/settings.json").contains("api.github.com"));
    assert!(read(root, ".aida/config.toml").contains("api.github.com"));

    // Nothing left to add: no question is asked.
    run_report_allowlists_with(
        root,
        selection,
        false,
        false,
        true,
        false,
        None,
        &mut || panic!("nothing to write, so no prompt"),
    )
    .unwrap();
}

/// The first-run offer reads only attached remotes, so a non-GitHub origin
/// (which `--github` would publish to) never yields GitHub hosts.
// trace:STORY-2838 | ai:claude
#[test]
fn init_first_run_offer_uses_attached_remotes_only() {
    let dir = seeded_repo();
    let root = dir.path();
    let origin = "https://gitlab.example.org/acme/widget.git";
    git(root, &["remote", "set-url", "origin", origin]);
    let selection = parse_agent_selection("claude").unwrap();
    run_report_allowlists_with(
        root,
        selection,
        false,
        false,
        true,
        false,
        None,
        &mut || Ok(true),
    )
    .unwrap();
    let written = read(root, ".claude/settings.json") + &read(root, ".aida/config.toml");
    assert!(written.contains("gitlab.example.org"), "{written}");
    assert!(!written.contains("github.com"), "{written}");
}

// trace:STORY-2838 | ai:codex
#[test]
fn init_declining_native_then_accepting_allowlists_keeps_native_unset() {
    let dir = seeded_repo();
    let root = dir.path();
    let selection = parse_agent_selection("codex").unwrap();
    assert!(!crate::config_cmd::offer_init_codex_native(root, true, true, || Ok(false)).unwrap());
    run_report_allowlists_with(root, selection, false, false, true, true, None, &mut || {
        Ok(true)
    })
    .unwrap();
    let config = read(root, ".aida/config.toml");
    assert!(config.contains("api.github.com"));
    assert!(!config.contains("native"));
}

// trace:STORY-2838 | ai:codex
#[test]
fn init_accepted_allowlists_are_in_the_scaffold_commit() {
    use super::super::{complete_init_scaffolding, InitScaffoldCommit, ScaffoldCommit};
    let dir = seeded_repo();
    let root = dir.path();
    git(root, &["config", "user.name", "test"]);
    git(root, &["config", "user.email", "test@example.org"]);
    std::fs::write(root.join("README.md"), "# Project\n").unwrap();
    git(root, &["add", "README.md"]);
    git(root, &["commit", "-qm", "existing project"]);
    crate::gitignore_entries::add_aida_gitignore_entries(root, ".aida-store").unwrap();
    let selection = parse_agent_selection("claude").unwrap();
    complete_init_scaffolding(
        root,
        &Default::default(),
        Some("claude"),
        false,
        true,
        true,
        false,
        root.join(".aida-store"),
        "test store",
        false,
        crate::cli::InitFootprint::Full,
        InitScaffoldCommit {
            mode: ScaffoldCommit::Commit,
            first_run: true,
            first_run_offer: Some(&|| {
                run_report_allowlists_with(
                    root,
                    selection,
                    false,
                    false,
                    true,
                    true,
                    None,
                    &mut || Ok(true),
                )
            }),
        },
    )
    .unwrap();
    for path in [".aida/config.toml", ".claude/settings.json"] {
        git(root, &["grep", "-q", "api.github.com", "HEAD", "--", path]);
    }
    let status = crate::test_git::git_command()
        .current_dir(root)
        .args(["status", "--porcelain"])
        .output()
        .unwrap();
    assert!(status.status.success());
    assert!(
        status.stdout.is_empty(),
        "{}",
        String::from_utf8_lossy(&status.stdout)
    );
}

/// Split a POSIX command using only the quoting `shell_quote` emits
/// (single quotes and the `'\''` escape).
fn split_hint_command(hint: &str) -> Vec<String> {
    let command = hint.split('`').nth(1).expect("hint carries a command");
    let (mut words, mut word, mut quoted, mut started) = (Vec::new(), String::new(), false, false);
    let mut chars = command.chars();
    while let Some(c) = chars.next() {
        match c {
            '\\' if !quoted => {
                word.extend(chars.next());
                started = true;
            }
            '\'' => (quoted, started) = (!quoted, true),
            ' ' if !quoted => {
                if started {
                    words.push(std::mem::take(&mut word));
                }
                started = false;
            }
            _ => {
                word.push(c);
                started = true;
            }
        }
    }
    if started {
        words.push(word);
    }
    words
}

/// After `aida init DIR`, the replay hint names DIR (shell-quoted), so a
/// parent shell sitting in another initialized project writes DIR's
/// allowlists, not its own. trace:STORY-2838 | ai:claude
#[test]
fn init_replay_hint_names_the_target_dir() {
    use clap::Parser;
    let selection = parse_agent_selection("claude").unwrap();
    assert!(apply_hint(selection, false, None).ends_with("--agent claude` to apply"));

    let parent = seeded_repo();
    let target_holder = tempfile::tempdir().unwrap();
    let target = target_holder.path().join("my proj's");
    std::fs::create_dir_all(&target).unwrap();
    for entry in [".aida", ".claude"] {
        std::fs::create_dir_all(target.join(entry)).unwrap();
    }
    git(&target, &["init", "-q"]);
    git(
        &target,
        &["remote", "add", "origin", "git@github.com:acme/other.git"],
    );
    std::fs::write(target.join(".aida/config.toml"), USER_CONFIG).unwrap();
    std::fs::write(target.join(".claude/settings.json"), USER_SETTINGS).unwrap();

    let typed = target.to_str().unwrap();
    let hint = apply_hint(selection, true, Some(typed));
    let argv = split_hint_command(&hint);
    assert_eq!(argv[0], "aida", "{hint}");
    let args = crate::init_cmd::InitArgs::try_parse_from(&argv[1..]).unwrap();
    assert!(
        args.report_allowlists && args.write && args.no_agent_config,
        "{hint}"
    );
    assert_eq!(args.dir.as_deref(), Some(typed), "{hint}");

    // Replaying from the parent project writes only DIR.
    let dir = std::path::PathBuf::from(args.dir.unwrap());
    run_report_allowlists(&dir, args.agent.as_deref(), false, true, true).unwrap();
    assert!(read(&target, ".claude/settings.json").contains("api.github.com"));
    assert_eq!(read(parent.path(), ".claude/settings.json"), USER_SETTINGS);
    assert_eq!(read(parent.path(), ".aida/config.toml"), USER_CONFIG);

    // A relative DIR starting with a dash stays the positional after `--`.
    // trace:STORY-2838 | ai:claude
    let hint = apply_hint(selection, true, Some("-proj dir"));
    assert!(hint.contains(" -- '-proj dir'"), "{hint}");
    let argv = split_hint_command(&hint);
    let args = crate::init_cmd::InitArgs::try_parse_from(&argv[1..]).unwrap();
    assert_eq!(args.dir.as_deref(), Some("-proj dir"), "{hint}");
    assert!(args.report_allowlists && args.write, "{hint}");
}

/// `aida init DIR` with a relative DIR: the replay names the resolved
/// absolute root init ran in (not the DIR as typed), so it resolves to the
/// same project from the original cwd and from inside DIR (where the shell
/// wrapper leaves the caller). trace:STORY-2838 | ai:claude
#[test]
fn init_replay_hint_renders_a_relative_dir_absolute() {
    use clap::Parser;
    let holder = tempfile::tempdir().unwrap();
    let typed = "my proj's";
    let root = holder.path().join(typed);
    std::fs::create_dir_all(&root).unwrap();
    // offer_first_run_allowlists renders this from the init root.
    let rendered = root.to_string_lossy();
    let hint = headless_first_run_hint(claude_and_codex(), Some(rendered.as_ref())).unwrap();
    let quoted = aida_core::work_binding::shell_quote(&rendered);
    assert!(hint.contains(&format!(" -- {quoted}`")), "{hint}");
    assert!(
        !hint.contains(&format!(
            " -- {}`",
            aida_core::work_binding::shell_quote(typed)
        )),
        "{hint}"
    );
    let argv = split_hint_command(&hint);
    let args = crate::init_cmd::InitArgs::try_parse_from(&argv[1..]).unwrap();
    let dir = std::path::PathBuf::from(args.dir.unwrap());
    assert!(dir.is_absolute(), "{hint}");
    for cwd in [holder.path(), root.as_path()] {
        assert_eq!(cwd.join(&dir), root, "{hint}");
    }
}

/// Headless first-run init with Codex selected and no opt-out flag prints a
/// replay that never writes native settings. trace:STORY-2838 | ai:claude
#[test]
fn init_headless_codex_replay_hint_keeps_native_opt_in() {
    use clap::Parser;
    let selection = parse_agent_selection("codex").unwrap();
    assert!(selection.codex);
    let hint = headless_first_run_hint(selection, Some("proj")).unwrap();
    assert!(hint.contains("--no-agent-config"), "{hint}");
    let argv = split_hint_command(&hint);
    let args = crate::init_cmd::InitArgs::try_parse_from(&argv[1..]).unwrap();
    assert!(args.no_agent_config, "{hint}");
}
