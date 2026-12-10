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
    stores: Vec<(PathBuf, Option<PathBuf>)>,
    check_deadline: Option<Instant>,
}

thread_local! {
    // Explicit CLI routes arm this scope. S3 covers in-process landing routes.
    static VERIFIED: RefCell<Option<Verified>> = const { RefCell::new(None) };
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Route {
    Land,
    Train { refresh: bool },
    Check(Duration),
    Burndown { dry_run: bool },
}

fn route(name: &str, sub: &str, args: &clap::ArgMatches) -> Option<Route> {
    match (name, sub) {
        ("land", "run") => Some(Route::Land),
        ("burndown", "run") => Some(Route::Burndown {
            dry_run: args.get_flag("dry_run"),
        }),
        ("pr", "train") => {
            if args.get_flag("status")
                || args.get_flag("sweep")
                || args.get_one::<String>("abandon").is_some()
                || args.get_many::<String>("prs").is_some_and(|mut prs| {
                    prs.len() == 2
                        && matches!(prs.next().map(String::as_str), Some("hold" | "release"))
                })
            {
                return None;
            }
            if args.get_flag("check") {
                let timeout = *args.get_one::<u64>("timeout").expect("clap default");
                return Some(Route::Check(Duration::from_secs(timeout)));
            }
            Some(Route::Train {
                refresh: !args.get_flag("dry_run"),
            })
        }
        _ => None,
    }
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

    let start = Instant::now();
    let (budget, check_deadline) = match route {
        Route::Check(timeout) => (BUDGET.min(timeout), start.checked_add(timeout)),
        _ => (BUDGET, None),
    };
    let deadline = start + budget;
    let result = with_forge_lookup_deadline_at(Some(deadline), || {
        ensure!(overlay.is_none(), "{trigger} is set");
        let project = crate::find_project_root()?.canonicalize()?;
        let probe = Probe(&env);
        let main = crate::review_watch::forge::main_root(&project)?;
        let mut roots = vec![main.clone()];
        if route != Route::Land && project != main {
            roots.push(project.clone());
        }
        if config.is_some() {
            for root in &roots {
                probe.check_config(root)?;
            }
        }

        let store_sources = match route {
            Route::Train { refresh: true } => vec![main.clone()],
            Route::Burndown { dry_run: true } => vec![project.clone()],
            Route::Burndown { dry_run: false } => roots.clone(),
            _ => Vec::new(),
        };
        let mut stores = Vec::new();
        for source in store_sources {
            let store = store_locate::detect_distributed_store_from(&source)
                .map(|path| path.canonicalize())
                .transpose()?;
            if let Some(path) = store.as_ref() {
                roots.push(path.clone());
            }
            stores.push((source, store));
        }
        // Live trains reconcile landed specs through the attached checkout
        // even when pre-pass refresh uses another store. trace:TASK-4367 | ai:codex
        if route == (Route::Train { refresh: true }) && crate::db_reconcile::auto_bump_enabled() {
            let attached = main.join(".aida-store");
            if attached.is_dir() {
                roots.push(attached.canonicalize()?);
            }
        }
        roots.sort_unstable();
        roots.dedup();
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
            stores,
            check_deadline,
        })
    });
    let reason = match result {
        _ if Instant::now() >= deadline => format!(
            "Git did not answer within {} seconds while checking which repository {trigger} selects.",
            BUDGET.as_secs()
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

pub(crate) fn armed() -> bool {
    VERIFIED.with_borrow(Option::is_some)
}

pub(crate) fn store_for(root: &Path) -> Result<Option<PathBuf>> {
    VERIFIED.with_borrow(|verified| {
        let Some(verified) = verified.as_ref() else {
            return Ok(store_locate::detect_distributed_store_from(root));
        };
        let root = root.canonicalize()?;
        verified
            .stores
            .iter()
            .find(|(source, _)| *source == root)
            .map(|(_, store)| store.clone())
            .context("store discovery was not verified for this checkout")
    })
}

// Abort a wave if its refresh and the ordinary project lookups would diverge.
pub(crate) fn unchanged_store(root: &Path) -> Result<Option<PathBuf>> {
    let pinned = store_for(root)?;
    if armed() {
        let current = store_locate::detect_distributed_store_from(root)
            .map(|path| path.canonicalize())
            .transpose()?;
        ensure!(pinned == current, "Burndown store changed during the wave");
    }
    Ok(pinned)
}

// Post-landing pulls use the verified store where one was configured. Strip
// selectors for legacy discovery and for the pull's separate code leg.
pub(crate) fn route_post_landing_pull(pull: &mut Command, root: &Path) -> Result<()> {
    if armed() {
        if let Some(store) = store_for(root)? {
            pull.arg("--file").arg(store);
        }
        for key in SELECTORS.iter().chain(OVERLAYS) {
            pull.env_remove(key);
        }
    }
    Ok(())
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
        stores: Vec::new(),
        check_deadline: None,
    }));
    assert!(require(main.parent().unwrap()).is_err());
}

#[test]
fn task_4367_every_landing_command_has_a_row() {
    use crate::cmdkit::Handler;
    use crate::command_registry::REGISTRY;

    let covered = [
        "land run",
        "pr train 1",
        "pr train --check 1",
        "burndown run",
    ];
    for shape in covered {
        let args = std::iter::once("aida").chain(shape.split_whitespace());
        let crate::Command::Registered(invocation) =
            crate::TEST_CLI.try_parse_from(args).unwrap().command;
        let (sub, args) = invocation.matches.subcommand().unwrap();
        assert!(route(invocation.reg.name, sub, args).is_some(), "{shape}");
    }

    // S2: release (including --check and --after-pr) and the two dev forms.
    let s2 = ["release", "dev release", "dev patch"];
    // S3: other landing routes from the audit, including the train worker.
    let s3 = "advisor loops train-worker | dispatch run | dispatch serve | dispatch tick |
drain resume | drain start | land mode reconcile | land mode set |
pr emergency-land | pr review | pr ship | pr ship-batch | queue integrate | queue work | ship";

    // The registry's golden help test pins nested shapes, including new subcommands.
    let paths = include_str!("tests/golden/cli_help_snapshot.txt")
        .lines()
        .filter_map(|line| line.strip_prefix("===== aida "));
    let landing = covered
        .into_iter()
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
