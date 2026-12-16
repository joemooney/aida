// trace:TASK-4367 | ai:codex
use crate::forge_lookup::{deadline_output, with_forge_lookup_deadline_at};
use aida_core::{exec_context::Environment, store_locate};
use anyhow::{ensure, Context, Result};
use std::cell::RefCell;
use std::ffi::OsStr;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

const BUDGET: Duration = Duration::from_secs(10);
const REFUSED: i32 = 78;
const SELECTORS: &[&str] = &[
    "GIT_DIR",
    "GIT_WORK_TREE",
    "GIT_COMMON_DIR",
    "GIT_INDEX_FILE",
    "GIT_OBJECT_DIRECTORY",
    "GIT_CEILING_DIRECTORIES",
    "GIT_DISCOVERY_ACROSS_FILESYSTEM",
];
const OVERLAYS: &[&str] = &["GIT_NAMESPACE", "GIT_ALTERNATE_OBJECT_DIRECTORIES"];

#[cfg_attr(test, derive(Default))]
struct Verified {
    project: PathBuf,
    main: PathBuf,
    roots: Vec<PathBuf>,
    check_deadline: Option<Instant>,
    // The store a burndown run verified at launch; its residual pass refreshes it.
    store: Option<PathBuf>,
}

thread_local! {
    static VERIFIED: RefCell<Option<Verified>> = const { RefCell::new(None) };
}

#[derive(PartialEq, Eq)]
enum Route {
    Land,
    Train,
    TrainPreview,
    Check(Duration),
    Burndown,
    Unarmed,
    // A release or dev release; true when it goes on to pull the store.
    Release(bool),
}

fn route(name: &str, top: &clap::ArgMatches) -> Option<Route> {
    let (sub, args) = top.subcommand().unwrap_or(("", top));
    let train = match (name, sub) {
        // trace:TASK-4367 | ai:claude
        ("release", sub) => return Some(Route::Release(sub != "check")),
        ("dev", "release" | "patch") => return Some(Route::Release(true)),
        ("land", "run") => false,
        ("pr", "train") => true,
        ("burndown", "run") => return Some(Route::Burndown),
        ("advisor", "loops") if args.subcommand_name() == Some("train-worker") => {
            return Some(Route::Unarmed);
        }
        ("land", "mode") if matches!(args.subcommand_name(), Some("set" | "reconcile")) => {
            return Some(Route::Unarmed);
        }
        ("dispatch", "run" | "serve" | "tick")
        | ("drain", "start" | "resume")
        | ("pr", "ship" | "ship-batch" | "emergency-land" | "review")
        | ("queue", "integrate" | "work")
        | ("do" | "integrate" | "ship" | "solo", _) => return Some(Route::Unarmed),
        _ => return None,
    };
    if train
        && (args.get_flag("status")
            || args.get_flag("sweep")
            || args.get_one::<String>("abandon").is_some()
            || args.get_many::<String>("prs").is_some_and(|mut prs| {
                prs.len() == 2 && matches!(prs.next().map(String::as_str), Some("hold" | "release"))
            }))
    {
        return None;
    }
    Some(if !train {
        Route::Land
    } else if args.get_flag("check") {
        Route::Check(Duration::from_secs(*args.get_one::<u64>("timeout")?))
    } else if args.get_flag("dry_run") {
        Route::TrainPreview
    } else {
        Route::Train
    })
}

pub(crate) fn run(command: &crate::Command) {
    let crate::Command::Registered(invocation) = command;
    let Some(route) = route(invocation.reg.name, &invocation.matches) else {
        return;
    };

    let env = Environment::capture();
    let keys = env.to_pairs();
    let overlay = OVERLAYS
        .iter()
        .copied()
        .find(|key| env.get(key).is_some_and(|v| !v.is_empty()));
    let selector = SELECTORS.iter().copied().find(|key| env.get(key).is_some());
    let config = keys.iter().map(|(key, _)| key).find(|key| {
        let key = key.as_encoded_bytes();
        matches!(key, b"GIT_CONFIG_COUNT" | b"GIT_CONFIG_PARAMETERS")
            || key.starts_with(b"GIT_CONFIG_KEY_")
            || key.starts_with(b"GIT_CONFIG_VALUE_")
    });
    let config_name = config.map(|key| key.to_string_lossy());
    let Some(trigger) = overlay.or(selector).or(config_name.as_deref()) else {
        return;
    };

    let budget = match route {
        Route::Check(timeout) => BUDGET.min(timeout),
        _ => BUDGET,
    };
    let deadline = Instant::now() + budget;
    let result = with_forge_lookup_deadline_at(Some(deadline), || {
        ensure!(overlay.is_none(), "{trigger} is set");
        // Command-scope keys are independent of cwd. Probe from / so Git
        // skips local repository config, which may be malformed.
        if route == Route::Unarmed && selector.is_none() {
            return Probe(&env).check_config(Path::new("/")).map(|()| None);
        }
        // A release works in the checkout it chose (AIDA_DEV_REPO outside one),
        // never the starting folder. trace:TASK-4367 | ai:claude
        let project = match route {
            Route::Release(_) => {
                crate::upgrade_release::release_repo_from(&std::env::current_dir()?)
                    .context("no release checkout")?
            }
            Route::Unarmed if invocation.reg.name == "drain" => invocation
                .matches
                .subcommand_matches("start")
                .and_then(|args| args.get_one::<String>("project"))
                .map(PathBuf::from)
                .map_or_else(crate::find_project_root, Ok)?,
            _ => crate::find_project_root()?,
        };
        let project = project.canonicalize()?;
        let probe = Probe(&env);
        // Fallible: a main root Git cannot name refuses, never falls back to `project`.
        let main = crate::review_watch::forge::main_root(&project)?;
        if config.is_some() {
            probe.check_config(&main)?;
        }
        let mut roots = vec![main.clone()];
        if route != Route::Land && project != main {
            roots.push(project.clone());
        }
        // trace:TASK-4367 | ai:codex
        if route == Route::Release(true) {
            let config = crate::config_init::config_path_for_project(&project);
            let body = match std::fs::read_to_string(&config) {
                Err(e) if e.kind() == std::io::ErrorKind::NotFound && !config.is_symlink() => {
                    String::new()
                }
                result => result.context("cannot read release store configuration")?,
            };
            let store = crate::detect_store_path(&project);
            ensure!(
                store.is_some() || store_locate::store_path_candidates(&body).is_empty(),
                "Git could not resolve the configured store"
            );
            roots.extend(store.map(|path| path.canonicalize()).transpose()?);
        }
        if matches!(route, Route::Train | Route::TrainPreview) && selector.is_some() {
            let attached = main.join(".aida-store");
            // A preview can read configured mandate evidence. Only a live train
            // also checks the unconfigured attachment used by store refresh.
            for store in store_locate::detect_distributed_store_from(&main)
                .into_iter()
                .chain(store_locate::detect_distributed_store_from(&project))
                .chain(store_locate::detect_distributed_store())
                .chain(
                    (route == Route::Train && attached.join(".git").exists()).then_some(attached),
                )
            {
                let store = store.canonicalize()?;
                if !roots.contains(&store) {
                    roots.push(store);
                }
            }
        }
        // Burndown, dry-run included, pulls the configured store of the source
        // checkout at startup and of the main checkout in its residual pass. An
        // unconfigured .aida-store is never discovered here.
        let mut store = None;
        if route == Route::Burndown {
            let [at_main, at_source] = [&main, &project].map(|root| {
                let found = store_locate::detect_distributed_store_from(root);
                found.map(|path| path.canonicalize()).transpose()
            });
            store = at_main?;
            for path in store.iter().chain(&at_source?) {
                if !roots.contains(path) {
                    roots.push(path.clone());
                }
            }
        }
        if selector.is_some() {
            for root in &roots {
                probe.check_identity(root).with_context(|| {
                    format!("Git repository identity differs at {}", root.display())
                })?;
            }
        }
        if selector.is_some() && matches!(route, Route::Unarmed | Route::Burndown) {
            remove_selectors(deadline)?;
        }
        Ok((route != Route::Unarmed).then_some(Verified {
            project,
            main,
            roots,
            check_deadline: matches!(route, Route::Check(_)).then_some(deadline),
            store,
        }))
    });
    let reason = match result {
        _ if Instant::now() >= deadline => format!(
            "Git did not answer within {} seconds while checking which repository {trigger} selects.",
            budget.as_secs()
        ),
        Ok(verified) => return VERIFIED.set(verified),
        Err(error) => format!("Cannot verify the landing repository with {trigger}: {error:#}."),
    };
    eprintln!("{reason} Nothing was fetched or written. Unset {trigger}, or try again.");
    // Exit 78 classifies a Git environment refusal before any CLI effects.
    std::process::exit(REFUSED);
}

// trace:TASK-4367 | ai:codex
fn remove_selectors(deadline: Instant) -> Result<()> {
    let flushed = crate::forge_calls::flush_until(deadline);
    ensure!(flushed, "recorder did not flush");
    ensure!(Instant::now() < deadline, "repository check timed out");
    // Safe before dispatch: the forge-call recorder has been flushed and is idle.
    // Probe pipe workers only move bytes and never touch the environment.
    for key in SELECTORS {
        std::env::remove_var(key);
    }
    Ok(())
}

#[test]
fn task_4367_recorder_flush_before_removal() {
    if crate::test_env::run_path_isolated_test() {
        return;
    }
    let keys = ["GIT_DIR", "GIT_INDEX_FILE"];
    let _env = crate::test_env::EnvVarsGuard::set(&keys.map(|key| (key, "selected")));
    let _caller = crate::forge_calls::scope("resume-exit-test");
    crate::forge_calls::record();
    let error = remove_selectors(Instant::now() + Duration::from_millis(20)).unwrap_err();
    assert_eq!(error.to_string(), "recorder did not flush");
    let present = |key| Environment::capture().get(key).is_some();
    assert!(keys.into_iter().all(present));
    crate::forge_calls::flush_on_exit();
    remove_selectors(Instant::now() + Duration::from_secs(2)).unwrap();
    assert!(!keys.into_iter().any(present));
}

pub(crate) fn require(root: &Path) -> Result<()> {
    VERIFIED.with_borrow(|verified| {
        if let Some(verified) = verified {
            ensure!(
                verified.roots.contains(&root.canonicalize()?),
                "Landing repository was not verified: {}",
                root.display()
            );
        }
        Ok(())
    })
}

pub(crate) fn armed() -> bool {
    VERIFIED.with_borrow(Option::is_some)
}

// trace:TASK-4367 | ai:codex
pub(crate) fn prepare_pull(command: &mut Command) {
    if armed() {
        crate::review_watch::forge::clear_routing(command);
    }
}

#[cfg(test)]
pub(crate) fn arm_for_test() {
    VERIFIED.set(Some(Verified::default()));
}

#[test]
fn task_4367_pull_environment() {
    let checkout = tempfile::tempdir().unwrap();
    let other = tempfile::tempdir().unwrap();
    crate::test_git::commit_fixture(checkout.path());
    crate::test_git::commit_fixture(other.path());
    for armed in [false, true] {
        let mut child = Command::new("sh");
        child
            .current_dir(checkout.path())
            .args(["-c", r#"printf '%s\n' "$AIDA_STORE"; git rev-parse --absolute-git-dir; git config --get test.injected"#])
            .env("GIT_DIR", other.path().join(".git"))
            .env("GIT_CONFIG_COUNT", "1")
            .env("GIT_CONFIG_KEY_0", "test.injected")
            .env("GIT_CONFIG_VALUE_0", "injected")
            .env("AIDA_STORE", "chosen-store");
        VERIFIED.set(armed.then(Verified::default));
        prepare_pull(&mut child);
        let out = child.output().unwrap();
        let root = if armed { checkout.path() } else { other.path() };
        let expected = format!(
            "chosen-store\n{}\n{}",
            root.join(".git").display(),
            if armed { "" } else { "injected\n" }
        );
        assert_eq!(String::from_utf8(out.stdout).unwrap(), expected);
    }
}

/// The store one burndown residual pass refreshes and reads: the store discovered
/// now, refused when it is not the one verified at launch.
pub(crate) fn residual_store(root: &Path) -> Result<Option<PathBuf>> {
    let current = store_locate::detect_distributed_store_from(root);
    VERIFIED.with_borrow(|verified| {
        let Some(verified) = verified else {
            return Ok(current);
        };
        let now = current.as_deref().map(Path::canonicalize).transpose()?;
        let show = |path: &Option<PathBuf>| path.clone().unwrap_or("no store".into());
        ensure!(
            now == verified.store,
            "Burndown store changed since launch: verified {}, now {}. Nothing was refreshed.",
            show(&verified.store).display(),
            show(&now).display()
        );
        Ok(current)
    })
}

pub(crate) fn verified_main(start: &Path) -> Option<PathBuf> {
    VERIFIED.with_borrow(|verified| {
        let v = verified.as_ref()?;
        (start.canonicalize().ok()? == v.project).then(|| v.main.clone())
    })
}

pub(crate) fn check_deadline() -> Option<Instant> {
    VERIFIED.with_borrow(|verified| verified.as_ref()?.check_deadline)
}

struct Probe<'a>(&'a Environment);

impl Probe<'_> {
    fn git(&self, root: &Path, args: &[&str], clean: bool) -> Result<Vec<u8>> {
        // raw-git-ok(BUG-1929): probe identity and config without running hooks or walking the tree.
        let mut git = Command::new("git");
        git.current_dir(root).args(args).env_remove("GIT_CONFIG");
        aida_core::store_locate::clear_git_tracing(&mut git, self.0);
        if clean {
            crate::review_watch::forge::clear_routing(&mut git);
        }
        let output = deadline_output(git, Command::output)?;
        ensure!(
            output.status.success(),
            "git {} failed ({})",
            args[0],
            output.status
        );
        Ok(output.stdout)
    }

    fn check_config(&self, root: &Path) -> Result<()> {
        let output = self.git(
            root,
            &["config", "--no-includes", "--list", "--show-scope", "-z"],
            false,
        )?;
        let output = String::from_utf8_lossy(&output);
        let mut fields = output.split_terminator('\0');
        while let Some(scope) = fields.next() {
            let entry = fields.next().context("invalid Git config output")?;
            if scope != "command" {
                continue;
            }
            let key = entry.split('\n').next().unwrap().to_ascii_lowercase();
            let section = key.split('.').next().unwrap();
            let routing = matches!(
                section,
                "include" | "includeif" | "remote" | "url" | "extensions"
            );
            ensure!(
                !routing && !matches!(key.as_str(), "core.worktree" | "core.bare"),
                "injected Git config key {key}"
            );
        }
        Ok(())
    }

    fn git_path(&self, root: &Path, flags: &[&str], clean: bool) -> Result<PathBuf> {
        let mut args = vec!["rev-parse", "--path-format=absolute"];
        args.extend_from_slice(flags);
        let bytes = self.git(root, &args, clean)?;
        let path = bytes
            .strip_suffix(b"\n")
            .context("invalid Git path output")?;
        let path = Path::new(OsStr::from_bytes(path));
        crate::contained_boundary::resolve_through_existing(path)
            .context("cannot canonicalize Git path")
    }

    fn check_identity(&self, root: &Path) -> Result<()> {
        let clean = self.git_path(root, &["--git-dir"], true)?;
        let selected = self.git_path(root, &["--git-dir"], false)?;
        let index = self
            .0
            .get("GIT_INDEX_FILE")
            .map(|_| &["--git-path", "index"][..]);
        let paths = [
            &["--git-common-dir"][..],
            &["--git-path", "objects"],
            &["--show-toplevel"],
        ];
        for flags in paths.into_iter().chain(index) {
            ensure!(
                self.git_path(root, flags, true)? == self.git_path(root, flags, false)?,
                "Git path differs for {}",
                flags.join(" ")
            );
        }
        if selected != clean {
            let common = self.git_path(root, &["--git-common-dir"], true)?;
            if selected != common {
                ensure!(
                    selected.parent() == Some(&common.join("worktrees")),
                    "Git worktree is outside the repository"
                );
                let backlink = aida_core::seat_clone_detect::read_regular_file_bytes(
                    &selected.join("gitdir"),
                )?;
                let path = backlink.strip_suffix(b"\n").unwrap_or(&backlink);
                let dot_git = selected.join(OsStr::from_bytes(path));
                let checkout = dot_git.parent().context("missing worktree checkout")?;
                ensure!(
                    dot_git.ends_with(".git")
                        && dot_git.is_file()
                        && self.git_path(checkout, &["--git-dir"], true)? == selected,
                    "Git worktree backlink does not match its checkout"
                );
            }
            ensure!(
                self.git(root, &["remote", "-v"], true)?
                    == self.git(root, &["remote", "-v"], false)?,
                "Git remote routing differs"
            );
        }
        Ok(())
    }
}

#[test]
fn require_refuses_a_root_outside_the_verified_set() {
    let fixture = tempfile::tempdir().unwrap();
    let main = fixture.path().canonicalize().unwrap();
    VERIFIED.set(Some(Verified {
        project: main.clone(),
        main: main.clone(),
        roots: vec![main.clone()],
        check_deadline: None,
        store: None,
    }));
    assert!(require(main.parent().unwrap()).is_err());
}

// trace:TASK-4367 | ai:codex
#[cfg(test)]
#[test]
fn task_4367_burndown_require_precedes_startup_pull() {
    if aida_testkit::test_env::run_path_isolated_test_in_scratch() {
        return;
    }
    use crate::test_git::submodule::git;
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().canonicalize().unwrap();
    let (project, store, origin) = (
        root.join("project"),
        root.join("project/store"),
        root.join("origin"),
    );
    git(&root, &["init", "-q", "origin"]);
    for message in ["one", "two"] {
        crate::test_git::submodule::git(&origin, &["commit", "-qm", message, "--allow-empty"]);
    }
    git(&root, &["clone", "-q", "origin", "project/store"]);
    git(&store, &["reset", "-q", "--hard", "HEAD~1"]);
    let before = git(&store, &["rev-parse", "HEAD"]);
    git(&project, &["init", "-q"]);
    std::fs::create_dir(project.join(".aida")).unwrap();
    std::fs::write(project.join(".aida/config.toml"), "store_path = 'store'\n").unwrap();
    std::env::set_current_dir(&project).unwrap();
    let cli = crate::TEST_CLI.try_parse_from(["aida", "burndown", "run"]);
    let _selector = aida_testkit::test_env::EnvVarGuard::set("GIT_DIR", ".git");
    run(&cli.unwrap().command);
    assert!(require(&origin).is_err());
    // The store was verified but the main checkout was not.
    let (main, roots, check_deadline) = (project.clone(), vec![store.clone()], None);
    VERIFIED.set(Some(Verified {
        project,
        main,
        roots,
        check_deadline,
        store: None,
    }));
    let refused = crate::burndown_run::handle_burndown_run(
        "approved", None, None, None, None, None, true, false, false, true, None, None, false,
    );
    assert!(format!("{:#}", refused.unwrap_err()).contains("not verified"));
    assert_eq!(git(&store, &["rev-parse", "HEAD"]), before);
}

// trace:TASK-4367 | ai:claude
#[cfg(test)]
#[test]
fn task_4367_dev_release_require_precedes_store_pull() {
    if aida_testkit::test_env::run_path_isolated_test_in_scratch() {
        return;
    }
    use crate::test_git::submodule::git;
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().canonicalize().unwrap();
    let (repo, store, origin) = (
        root.join("repo"),
        root.join("repo/store"),
        root.join("origin"),
    );
    git(&root, &["init", "-q", "origin"]);
    for message in ["one", "two"] {
        crate::test_git::submodule::git(&origin, &["commit", "-qm", message, "--allow-empty"]);
    }
    git(&root, &["clone", "-q", "origin", "repo/store"]);
    git(&store, &["reset", "-q", "--hard", "HEAD~1"]);
    let before = git(&store, &["rev-parse", "HEAD"]);
    git(&repo, &["init", "-q"]);
    let manifest = "[workspace]\nrepository = \"https://github.com/joemooney/aida\"\n";
    std::fs::write(repo.join("Cargo.toml"), manifest).unwrap();
    std::fs::create_dir_all(repo.join(".aida")).unwrap();
    std::fs::create_dir_all(repo.join("scripts")).unwrap();
    std::fs::write(repo.join("scripts/release.sh"), "").unwrap();
    std::fs::write(repo.join(".aida/config.toml"), "store_path = 'store'\n").unwrap();
    std::env::set_current_dir(&repo).unwrap();
    // Armed, but neither the checkout nor its store was verified.
    let (project, main) = (root.clone(), root.clone());
    VERIFIED.set(Some(Verified {
        project,
        main,
        roots: Vec::new(),
        check_deadline: None,
        store: None,
    }));
    let refused = crate::upgrade_release::handle_dev_release("patch");
    assert!(format!("{:#}", refused.unwrap_err()).contains("not verified"));
    assert_eq!(git(&store, &["rev-parse", "HEAD"]), before);
}

#[test]
fn task_4367_every_landing_command_has_a_row() {
    use crate::cmdkit::Handler;
    use crate::command_registry::REGISTRY;

    let covered = "land run|pr train 1|pr train --check 1|burndown run|release|release check|\
release --after-pr 1|dev release|dev release patch|dev patch|advisor loops train-worker|\
dispatch run 00000000-0000-0000-0000-000000000001|dispatch serve|dispatch tick|do TASK-1|drain resume TASK-1|drain start|\
integrate|integrate --run|integrate --watch|land mode reconcile|land mode set ci-gated|\
pr emergency-land 1|pr review 1|pr ship 1|pr ship-batch 1|queue integrate|queue work TASK-1|\
ship|solo run|solo --watch"
        .split('|');
    for shape in covered.clone() {
        let args = std::iter::once("aida").chain(shape.split_whitespace());
        let crate::Command::Registered(invocation) =
            crate::TEST_CLI.try_parse_from(args).unwrap().command;
        assert!(
            route(invocation.reg.name, &invocation.matches).is_some(),
            "{shape}"
        );
    }

    // The registry's golden help test pins nested shapes, including new subcommands.
    let paths = include_str!("tests/golden/cli_help_snapshot.txt")
        .lines()
        .filter_map(|line| line.strip_prefix("===== aida "));
    let families: Vec<_> = covered
        .map(|shape| shape.split_whitespace().next().unwrap())
        .collect();
    for reg in REGISTRY {
        assert!(
            paths.clone().any(|name| name == reg.name),
            "unclassified command {}",
            reg.name
        );
        for other in REGISTRY
            .iter()
            .filter(|other| other.name != reg.name && families.contains(&other.name))
        {
            let same = match (reg.run, other.run) {
                (Handler::Early(a), Handler::Early(b)) => std::ptr::fn_addr_eq(a, b),
                (Handler::Store(a), Handler::Store(b)) => std::ptr::fn_addr_eq(a, b),
                _ => false,
            };
            assert!(!same, "{} reuses landing handler {}", reg.name, other.name);
        }
    }
}
