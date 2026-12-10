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

struct Verified {
    project: PathBuf,
    main: PathBuf,
    roots: Vec<PathBuf>,
    check_deadline: Option<Instant>,
}

thread_local! {
    // Explicit CLI routes arm this scope. S3 covers in-process landing routes.
    static VERIFIED: RefCell<Option<Verified>> = const { RefCell::new(None) };
}

#[derive(PartialEq, Eq)]
enum Route {
    Land,
    Train,
    TrainPreview,
    Check(Duration),
}

fn route(name: &str, sub: &str, args: &clap::ArgMatches) -> Option<Route> {
    let train = match (name, sub) {
        ("land", "run") => false,
        ("pr", "train") => true,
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
    let Some((sub, args)) = invocation.matches.subcommand() else {
        return;
    };
    let Some(route) = route(invocation.reg.name, sub, args) else {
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
        let project = crate::find_project_root()?.canonicalize()?;
        let probe = Probe(&env);
        let main = crate::review_watch::forge::main_root(&project)?;
        if config.is_some() {
            probe.check_config(&main)?;
        }
        let mut roots = vec![main.clone()];
        if route != Route::Land && project != main {
            roots.push(project.clone());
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
        if selector.is_some() {
            for root in &roots {
                probe.check_identity(root).with_context(|| {
                    format!("Git repository identity differs at {}", root.display())
                })?;
            }
        }
        Ok(Verified {
            project,
            main,
            roots,
            check_deadline: matches!(route, Route::Check(_)).then_some(deadline),
        })
    });
    let reason = match result {
        _ if Instant::now() >= deadline => format!(
            "Git did not answer within {} seconds while checking which repository {trigger} selects.",
            budget.as_secs()
        ),
        Ok(verified) => return VERIFIED.set(Some(verified)),
        Err(error) => format!("Cannot verify the landing repository with {trigger}: {error:#}."),
    };
    eprintln!("{reason} Nothing was fetched or written. Unset {trigger}, or try again.");
    // Exit 78 classifies a Git environment refusal before any CLI effects.
    std::process::exit(REFUSED);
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
    }));
    assert!(require(main.parent().unwrap()).is_err());
}

#[test]
fn task_4367_every_landing_command_has_a_row() {
    use crate::cmdkit::Handler;
    use crate::command_registry::REGISTRY;

    let covered = ["land run", "pr train 1", "pr train --check 1"];
    for shape in covered {
        let args = std::iter::once("aida").chain(shape.split_whitespace());
        let crate::Command::Registered(invocation) =
            crate::TEST_CLI.try_parse_from(args).unwrap().command;
        let (sub, args) = invocation.matches.subcommand().unwrap();
        assert!(route(invocation.reg.name, sub, args).is_some(), "{shape}");
    }

    // S1b-2: burndown wave admission. S1b-3: train post-landing and reconcile roots.
    let pending_wave = ["burndown run"];
    // S2: release (including --check and --after-pr) and the two dev forms.
    let s2 = ["release", "dev release", "dev release patch", "dev patch"];
    // S3: other landing routes from the audit, including the train worker.
    let s3 = "advisor loops train-worker | dispatch run | dispatch serve | dispatch tick |
do | drain resume | drain start | integrate --run | integrate --watch | land mode reconcile |
land mode set | pr emergency-land | pr review | pr ship | pr ship-batch | queue integrate |
queue work | ship | solo run | solo --watch";

    // The registry's golden help test pins nested shapes, including new subcommands.
    let paths = include_str!("tests/golden/cli_help_snapshot.txt")
        .lines()
        .filter_map(|line| line.strip_prefix("===== aida "));
    let landing = covered
        .into_iter()
        .chain(pending_wave)
        .chain(s2)
        .chain(s3.split('|').map(str::trim));
    let families: Vec<_> = landing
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
