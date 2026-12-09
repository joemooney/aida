// trace:TASK-4367 | ai:codex
use crate::forge_lookup::{deadline_output, with_forge_lookup_deadline};
use aida_core::exec_context::Environment;
use anyhow::{ensure, Context, Result};
use std::cell::RefCell;
use std::ffi::OsStr;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

const LANDING_PREFLIGHT_BUDGET: Duration = Duration::from_secs(10);
const LANDING_PREFLIGHT_REFUSED: i32 = 78;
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

type MainRoot = fn(&Path) -> Result<PathBuf>;
const MAIN: MainRoot = crate::review_watch::forge::main_root;
#[rustfmt::skip]
const ROWS: &[(&str, &str, MainRoot, bool)] = &[
    ("land", "run", MAIN, false),
    ("pr", "train", MAIN, true),
    ("burndown", "run", MAIN, false),
];

#[derive(Debug)]
pub(crate) struct PreflightRefusal(String);

impl std::fmt::Display for PreflightRefusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for PreflightRefusal {}

struct Verified {
    project: PathBuf,
    main: PathBuf,
    both: bool,
    check_end: Option<Instant>,
}

thread_local! {
    // Only explicit CLI landings arm S1. S3 owns in-process train entry points.
    static VERIFIED: RefCell<Option<Verified>> = const { RefCell::new(None) };
}

pub(crate) fn run(command: &crate::Command) {
    let crate::Command::Registered(invocation) = command;
    let Some((sub, args)) = invocation.matches.subcommand() else {
        return;
    };
    let name = invocation.reg.name;
    let Some(&(_, _, main_root, both)) = ROWS.iter().find(|row| (row.0, row.1) == (name, sub))
    else {
        return;
    };
    let train = name == "pr";
    if train
        && (args.get_flag("status")
            || args.get_flag("sweep")
            || args.get_one::<String>("abandon").is_some()
            || args.get_many::<String>("prs").is_some_and(|mut prs| {
                prs.len() == 2 && matches!(prs.next().map(String::as_str), Some("hold" | "release"))
            }))
    {
        return;
    }
    let timeout = (train && args.get_flag("check"))
        .then(|| Duration::from_secs(*args.get_one::<u64>("timeout").unwrap()));

    let env = Environment::capture();
    let selector = SELECTORS.iter().copied().find(|key| env.get(key).is_some());
    let overlay = OVERLAYS
        .iter()
        .copied()
        .find(|key| env.get(key).is_some_and(|v| !v.is_empty()));
    let config = env.to_pairs().into_iter().map(|(key, _)| key).find(|key| {
        let key = key.as_encoded_bytes();
        matches!(key, b"GIT_CONFIG_COUNT" | b"GIT_CONFIG_PARAMETERS")
            || key.starts_with(b"GIT_CONFIG_KEY_")
            || key.starts_with(b"GIT_CONFIG_VALUE_")
    });
    let config_name = config.as_deref().map(OsStr::to_string_lossy);
    let Some(trigger) = overlay.or(selector).or(config_name.as_deref()) else {
        return;
    };

    let started = Instant::now();
    let budget = timeout
        .unwrap_or(LANDING_PREFLIGHT_BUDGET)
        .min(LANDING_PREFLIGHT_BUDGET);
    let result = with_forge_lookup_deadline(budget, || {
        ensure!(overlay.is_none(), "{trigger} is set");
        let project = crate::find_project_root()?.canonicalize()?;
        let main = main_root(&project)?;
        for root in [&main]
            .into_iter()
            .chain((both && main != project).then_some(&project))
        {
            if config.is_some() {
                check_config(root)?;
            }
            if let Some(selector) = selector {
                check_identity(root, selector, env.get("GIT_INDEX_FILE").is_some())?;
            }
        }
        let check_end = timeout.and_then(|timeout| started.checked_add(timeout));
        Ok(Verified {
            project,
            main,
            both,
            check_end,
        })
    });
    let reason = if started.elapsed() >= budget {
        format!("Git did not answer within {} seconds while checking which repository {trigger} selects.", budget.as_secs())
    } else {
        match result {
            Ok(verified) => return VERIFIED.set(Some(verified)),
            Err(error) => format!("Cannot verify the landing repository with {trigger}: {error}."),
        }
    };
    let refusal = PreflightRefusal(format!(
        "{reason} Nothing was fetched or written. Unset {trigger}, or try again."
    ));
    eprintln!("{refusal}");
    // Exit 78 classifies a Git environment refusal before any CLI effects.
    std::process::exit(LANDING_PREFLIGHT_REFUSED);
}

pub(crate) fn require(root: &Path) -> Result<(), PreflightRefusal> {
    VERIFIED.with_borrow(|verified| {
        if verified.as_ref().is_some_and(|v| {
            !root
                .canonicalize()
                .is_ok_and(|root| root == v.main || (v.both && root == v.project))
        }) {
            return Err(PreflightRefusal(format!(
                "Landing repository was not verified: {}",
                root.display()
            )));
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

pub(crate) fn check_end() -> Option<Instant> {
    VERIFIED.with_borrow(|verified| verified.as_ref().and_then(|v| v.check_end))
}

fn git(root: &Path, args: &[&str], clean: bool) -> Result<Vec<u8>> {
    let mut git = Command::new("git");
    git.current_dir(root).args(args).env_remove("GIT_CONFIG");
    if clean {
        SELECTORS.iter().for_each(|key| {
            git.env_remove(key);
        });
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

fn check_config(root: &Path) -> Result<()> {
    let output = git(root, &["config", "--list", "--show-scope", "-z"], false)?;
    let fields: Vec<_> = output
        .strip_suffix(b"\0")
        .context("invalid Git config output")?
        .split(|&b| b == 0)
        .collect();
    ensure!(fields.len() % 2 == 0, "invalid Git config output");
    for row in fields.chunks_exact(2).filter(|row| row[0] == b"command") {
        let raw = String::from_utf8_lossy(row[1]);
        let key = raw.split('\n').next().unwrap().to_ascii_lowercase();
        let section = key.split('.').next().unwrap();
        ensure!(
            !matches!(
                section,
                "include" | "includeif" | "remote" | "url" | "extensions"
            ) && !matches!(key.as_str(), "core.worktree" | "core.bare"),
            "injected Git config key {key}"
        );
    }
    Ok(())
}

fn check_identity(root: &Path, selector: &str, index: bool) -> Result<()> {
    #[rustfmt::skip]
    let mut args = vec!["rev-parse", "--path-format=absolute", "--git-dir", "--git-common-dir",
                        "--git-path", "objects", "--show-toplevel"];
    if index {
        args.extend(["--git-path", "index"]);
    }
    let read = |clean| -> Result<Vec<PathBuf>> {
        let bytes = git(root, &args, clean)?;
        let paths: Vec<_> = bytes
            .strip_suffix(b"\n")
            .context("invalid Git repository identity")?
            .split(|&b| b == b'\n')
            .map(|line| Path::new(OsStr::from_bytes(line)))
            .collect();
        ensure!(
            paths.len() == 4 + usize::from(index),
            "invalid Git repository identity"
        );
        paths
            .into_iter()
            .enumerate()
            .map(|(i, path)| {
                ensure!(path.is_absolute(), "Git returned a non-absolute path");
                if i == 4 {
                    return crate::contained_boundary::resolve_through_existing(path)
                        .context("cannot resolve Git index");
                }
                Ok(path.canonicalize()?)
            })
            .collect()
    };
    let clean = read(true)?;
    let selected = read(false)?;
    let worktrees = clean[1].join("worktrees");
    let linked = selected[0].parent() == Some(&worktrees) && selected[0].join("gitdir").is_file();
    ensure!(
        selected[1..] == clean[1..]
            && (selected[0] == clean[0] || selected[0] == clean[1] || linked),
        "{selector} selects another repository"
    );
    Ok(())
}

#[cfg(test)]
#[test]
fn task_4367_every_landing_command_has_a_row() {
    // Direct calls are inventoried separately so adding a merge caller requires
    // classifying its registered entry points below.
    let source = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    let mut files = Vec::new();
    crate::criteria::collect_rust_files(&source, &mut files);
    files.sort();
    let mut callers = Vec::new();
    for path in &files {
        let code = std::fs::read_to_string(path).unwrap();
        let count = code
            .lines()
            .filter(|line| {
                line.contains(concat!("landing_merge::", "land("))
                    && !line.contains('"')
                    && !line.trim_start().starts_with("//")
            })
            .count();
        callers.extend(std::iter::repeat_n(
            path.strip_prefix(&source).unwrap().to_str().unwrap(),
            count,
        ));
    }
    #[rustfmt::skip]
    let expected = ["burndown_run.rs", "phase_driver_trait.rs", "pr_cmd/mod.rs",
                    "pr_train.rs", "upgrade_release.rs"];
    assert_eq!(callers, expected);

    let required = [("land", "run"), ("pr", "train"), ("burndown", "run")];
    // S2 owns release-script and post-PR release entry points.
    let release = ["release", "dev release", "dev patch"];
    // S3 owns the remaining merge and indirect orchestration entry points.
    #[rustfmt::skip]
    let orchestration = ["ship", "pr ship", "pr ship-batch", "pr emergency-land", "review",
        "land mode set", "land mode reconcile", "drain start", "drain resume",
        "queue work", "dispatch tick", "dispatch serve", "advisor loops train-worker"];
    for (name, sub) in required {
        assert!(ROWS.iter().any(|row| (row.0, row.1) == (name, sub)));
    }
    for path in
        release
            .into_iter()
            .chain(orchestration)
            .chain(["land run", "pr train", "burndown run"])
    {
        let mut words = path.split_whitespace();
        let name = words.next().unwrap();
        let reg = crate::command_registry::REGISTRY
            .iter()
            .find(|reg| reg.name == name)
            .unwrap();
        let cli = (reg.command)();
        words.fold(&cli, |cli, sub| {
            cli.find_subcommand(sub)
                .unwrap_or_else(|| panic!("unregistered: {path}"))
        });
    }
}
