// The scaffold commit and its hint never stage the backup of the user's
// earlier Codex settings. trace:STORY-3315 | ai:claude
use super::*;

const BAK: &str = ".codex/config.toml.bak";

fn git(root: &std::path::Path, args: &[&str]) -> String {
    let mut git = crate::test_git::git_command();
    let out = git.current_dir(root).args(args).output().unwrap();
    String::from_utf8_lossy(&out.stdout).into_owned()
}

/// A repository with one commit, a Codex config and a backup holding `secret`.
fn repo(case: &str) -> tempfile::TempDir {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    for args in ["init -q", "config user.email t@t", "config user.name t"] {
        git(root, &args.split(' ').collect::<Vec<_>>());
    }
    std::fs::create_dir_all(root.join(".codex")).unwrap();
    if case == "tracked" {
        std::fs::write(root.join(BAK), "old").unwrap();
        git(root, &["add", BAK]);
    }
    if case == "reincluded" {
        std::fs::write(root.join(".gitignore"), "*.bak\n").unwrap();
        std::fs::write(root.join(".codex/.gitignore"), "!config.toml.bak\n").unwrap();
    }
    git(root, &["commit", "--allow-empty", "-q", "-m", "root"]);
    std::fs::write(root.join(".codex/config.toml"), "new").unwrap();
    std::fs::write(root.join(BAK), "secret").unwrap();
    tmp
}

fn commit(root: &std::path::Path) -> bool {
    let _env = crate::test_env::EnvVarGuard::set("AIDA_INIT_COMMIT_SCAFFOLD", "1");
    commit_init_scaffolding(root, crate::cli::InitFootprint::Full, false, false, false).unwrap()
}

#[test]
fn story_3315_the_scaffold_commit_never_holds_the_backup() {
    let leaks = ["new", "tracked", "reincluded"].into_iter().filter(|case| {
        let tmp = repo(case);
        let show = |file: &str| git(tmp.path(), &["show", &format!("HEAD:{file}")]);
        !commit(tmp.path()) || show(".codex/config.toml") != "new" || show(BAK) == "secret"
    });
    assert_eq!(leaks.collect::<Vec<_>>(), Vec::<&str>::new());
}

#[cfg(unix)]
#[test]
fn story_3315_the_printed_hint_does_not_stage_the_backup() {
    let tmp = repo("new");
    let paths = init_scaffold_commit_paths(tmp.path(), crate::cli::InitFootprint::Full, false);
    let hint = format!("git add {}", git_add_hint_paths(&paths));
    let mut sh = std::process::Command::new("sh");
    let status = sh.args(["-c", &hint]).current_dir(tmp.path()).status();
    assert!(status.unwrap().success(), "{hint}");
    let staged = git(tmp.path(), &["diff", "--cached", "--name-only"]);
    let codex = staged.contains(".codex/config.toml\n");
    assert!(codex && !staged.contains(BAK), "{staged}");
}

#[test]
fn story_3315_a_backup_the_user_staged_does_not_stop_init() {
    let tmp = repo("new");
    git(tmp.path(), &["add", BAK]);
    assert!(commit(tmp.path()));
}

#[test]
fn story_3315_a_backup_staged_behind_inits_back_is_named() {
    let tmp = repo("new");
    git(tmp.path(), &["add", BAK]);
    assert!(backup_staged_since(tmp.path(), Some(&[])).is_some_and(|w| w.starts_with(BAK)));
    assert_eq!(
        backup_staged_since(tmp.path(), Some(&[BAK.to_string()])),
        None
    );
}

#[cfg(unix)]
#[test]
fn story_3315_the_force_add_hint_does_not_stage_the_backup() {
    let tmp = repo("new");
    std::fs::write(tmp.path().join(".gitignore"), ".codex\n").unwrap();
    let (_, ignored) = partition_scaffold_paths_by_gitignore(tmp.path(), &[".codex".into()]);
    let hint = force_add_hint(&ignored);
    let mut sh = std::process::Command::new("sh");
    let status = sh.args(["-c", &hint]).current_dir(tmp.path()).status();
    assert!(status.unwrap().success(), "{hint}");
    let staged = git(tmp.path(), &["diff", "--cached", "--name-only"]);
    assert!(staged == ".codex/config.toml\n", "{staged}");
}

#[test]
fn story_3315_a_failing_git_is_no_empty_list() {
    let tmp = tempfile::tempdir().unwrap();
    assert_eq!(staged_backups(tmp.path()), None);
    let why = backup_staged_since(tmp.path(), Some(&[]));
    assert!(why.is_some_and(|w| w.contains("could not check")));
}
