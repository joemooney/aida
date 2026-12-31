//! Command-registry migration guards. The golden help snapshot pins every
//! command's `--help` text and the full command catalog, so moving a command
//! from the legacy enum into the registry must be byte-identical. Regenerate
//! with `AIDA_UPDATE_SNAPSHOTS=1 cargo test --profile agent -p aida-cli-lib
//! help_surface_matches_golden_snapshot`, then review the diff.
// trace:STORY-1728 | ai:claude

use super::*;
use crate::cmdkit::{CmdPolicy, Handler, StoreCtx};
use crate::stakeholder_role::StakeholderAction;
use std::fmt::Write as _;

/// The exact command that regenerates the golden file; every failure names it.
/// trace:TASK-B6B1278890774EF993D2EBC327862470-125 | ai:claude
const UPDATE_GOLDEN_CMD: &str = "AIDA_UPDATE_SNAPSHOTS=1 cargo test --profile agent -p aida-cli-lib help_surface_matches_golden_snapshot";

fn golden_path() -> std::path::PathBuf {
    std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src/tests/golden/cli_help_snapshot.txt")
}

/// Every runnable command path below the root, depth-first in display order,
/// skipping clap's generated `help` subcommands.
fn collect_paths(cmd: &clap::Command, prefix: &[String], out: &mut Vec<Vec<String>>) {
    for sub in cmd.get_subcommands() {
        if sub.get_name() == "help" {
            continue;
        }
        let mut path = prefix.to_vec();
        path.push(sub.get_name().to_string());
        out.push(path.clone());
        collect_paths(sub, &path, out);
    }
}

fn render_help_snapshot() -> String {
    let mut root = crate::TEST_CLI
        .built_command()
        .term_width(100)
        .color(clap::ColorChoice::Never);
    root.build();
    let mut paths = vec![Vec::new()];
    collect_paths(&root, &[], &mut paths);
    let mut out = String::new();
    for path in &paths {
        let mut argv = vec!["aida".to_string()];
        argv.extend(path.iter().cloned());
        argv.push("--help".to_string());
        let text = match root.clone().try_get_matches_from(&argv) {
            Err(err) => err.render().to_string(),
            Ok(_) => "<--help did not short-circuit>\n".to_string(),
        };
        let _ = writeln!(out, "===== aida {}", path.join(" "));
        out.push_str(&text);
    }
    // `aida help all`'s inventory, minus its PATH-dependent extension section.
    let _ = writeln!(out, "===== help all (command groups)");
    for (group, cmds) in crate::help::command_groups() {
        let _ = writeln!(out, "{group}");
        for (name, desc) in *cmds {
            let _ = writeln!(out, "  {name:<14} {desc}");
        }
    }
    let _ = writeln!(out, "===== catalog (hidden included)");
    let rows = crate::help_catalog::catalog_rows(true);
    out.push_str(&serde_json::to_string_pretty(&rows).expect("catalog serializes"));
    out.push('\n');
    out
}

// The golden file is the whole help surface.
// trace:STORY-1728.ac5ac281 | ai:claude
#[test]
fn help_surface_matches_golden_snapshot() {
    let actual = render_help_snapshot();
    let path = golden_path();
    if std::env::var_os("AIDA_UPDATE_SNAPSHOTS").is_some() {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, &actual).unwrap();
        return;
    }
    let expected = std::fs::read_to_string(&path).unwrap_or_else(|_| {
        panic!(
            "missing snapshot {}; regenerate it with:\n  {UPDATE_GOLDEN_CMD}",
            path.display()
        )
    });
    if expected != actual {
        let first = expected
            .lines()
            .zip(actual.lines())
            .position(|(e, a)| e != a)
            .unwrap_or_else(|| expected.lines().count().min(actual.lines().count()));
        let show = |s: &str| {
            s.lines()
                .skip(first.saturating_sub(3))
                .take(12)
                .collect::<Vec<_>>()
                .join("\n")
        };
        panic!(
            "help surface differs from {} at line {}\n--- expected ---\n{}\n--- actual ---\n{}\n\n\
             If the change is intended, regenerate the golden file, review its diff, and commit it:\n  \
             {UPDATE_GOLDEN_CMD}",
            path.display(),
            first + 1,
            show(&expected),
            show(&actual)
        );
    }
}

/// Top-level commands still on the legacy `Command` enum. It may only go down:
/// a new command registers in `command_registry::REGISTRY` instead, and each
/// migration slice lowers this number in the same change.
const LEGACY_TOP_LEVEL_COMMANDS: usize = 0;

// trace:STORY-1728.aca82bf2 | ai:claude
#[test]
fn legacy_command_enum_only_shrinks() {
    let count = Cli::command().get_subcommands().count();
    assert!(
        count <= LEGACY_TOP_LEVEL_COMMANDS,
        "the legacy `Command` enum grew to {count} top-level commands \
         (ratchet {LEGACY_TOP_LEVEL_COMMANDS}); add new commands to \
         command_registry::REGISTRY instead of cli.rs"
    );
    assert_eq!(
        count, LEGACY_TOP_LEVEL_COMMANDS,
        "the legacy `Command` enum shrank to {count}: lower \
         LEGACY_TOP_LEVEL_COMMANDS to match"
    );
}

// trace:STORY-1728.ac394c52 | ai:claude
#[test]
fn registry_is_sorted_unique_and_self_consistent() {
    let names: Vec<&str> = REGISTRY.iter().map(|reg| reg.name).collect();
    let mut sorted = names.clone();
    sorted.sort_unstable();
    sorted.dedup();
    assert_eq!(
        names, sorted,
        "REGISTRY must be sorted by name with no duplicates"
    );
    for reg in REGISTRY {
        assert_eq!(
            (reg.command)().get_name(),
            reg.name,
            "registration name must match the clap name it builds"
        );
    }
}

// Every top-level name resolves to exactly one owner, so a command cannot be
// both legacy and registered, and every registration's help anchor exists.
// trace:STORY-1728.aca82bf2 | ai:claude
#[test]
fn every_top_level_name_has_exactly_one_owner() {
    let legacy: Vec<String> = Cli::command()
        .get_subcommands()
        .map(|sub| sub.get_name().to_string())
        .collect();
    let built = crate::TEST_CLI.built_command();
    for sub in built.get_subcommands() {
        let name = sub.get_name();
        let owners = legacy.iter().filter(|n| *n == name).count()
            + REGISTRY.iter().filter(|reg| reg.name == name).count();
        assert_eq!(owners, 1, "`aida {name}` has {owners} owners");
    }
    for reg in REGISTRY.iter().filter(|reg| !reg.help_after.is_empty()) {
        assert!(
            built
                .get_subcommands()
                .any(|sub| sub.get_name() == reg.help_after),
            "`{}` follows unknown command `{}`",
            reg.name,
            reg.help_after
        );
    }
    assert_eq!(
        REGISTRY
            .iter()
            .filter(|reg| reg.help_after.is_empty())
            .count(),
        1,
        "exactly one command comes first (`help_after: \"\"`)"
    );
}

// Every registered command's policy answers for its bare invocation, so the
// gates in `run()` never see an unclassified registered command.
// trace:STORY-1728.aca82bf2 | ai:claude
#[test]
fn every_registered_command_parses_through_the_registry_path() {
    for (argv, name) in [
        (vec!["aida", "gc", "--json"], "gc"), // trace:TASK-4324 | ai:claude
        (vec!["aida", "away"], "away"),
        (vec!["aida", "home"], "home"),
        (vec!["aida", "_bg-fetch", "fixture-store"], "_bg-fetch"),
    ] {
        let cli = crate::TEST_CLI
            .try_parse_from(&argv)
            .unwrap_or_else(|err| panic!("{argv:?}: {err}"));
        let Command::Registered(invocation) = &cli.command;
        assert_eq!(invocation.reg.name, name);
        let policy = invocation.policy();
        if name == "gc" {
            assert_eq!(policy.stakeholder, StakeholderAction::Read);
        }
    }
    // Every registration is reachable by name; `--help` short-circuits any
    // required arguments.
    for reg in REGISTRY {
        let err = crate::TEST_CLI
            .try_parse_from(["aida", reg.name, "--help"])
            .expect_err("help exits");
        assert_eq!(
            err.kind(),
            clap::error::ErrorKind::DisplayHelp,
            "`aida {} --help`",
            reg.name
        );
    }
}

// The presence verbs and the fetch worker keep their legacy policy answers.
// trace:STORY-1728.ac394c52 | ai:claude
#[test]
fn migrated_commands_keep_their_legacy_policy() {
    for argv in [
        vec!["aida", "away"],
        vec!["aida", "home"],
        vec!["aida", "_bg-fetch", "fixture-store"],
    ] {
        let cli = crate::TEST_CLI.try_parse_from(&argv).unwrap();
        assert_eq!(
            crate::stakeholder_cli_action(&cli.command),
            StakeholderAction::Write,
            "{argv:?}"
        );
        assert!(!crate::command_triggers_per_write_auto_push(&cli.command));
        assert!(!crate::role::role_restore_prompt_should_skip(&cli.command));
    }
}

// trace:STORY-1728 | ai:claude
#[test]
fn bg_fetch_handler_receives_its_positional() {
    let cli = crate::TEST_CLI
        .try_parse_from(["aida", "_bg-fetch", "fixture-store"])
        .unwrap();
    let Command::Registered(invocation) = &cli.command;
    let args = <crate::session_misc_cmd::BgFetchArgs as FromArgMatches>::from_arg_matches(
        &invocation.matches,
    )
    .unwrap();
    assert_eq!(args.store_path, std::path::PathBuf::from("fixture-store"));
    assert!(crate::TEST_CLI
        .try_parse_from(["aida", "_bg-fetch"])
        .is_err());
}

// Top-level options reach both dispatch paths, before or after the command.
// trace:STORY-1728.aca82bf2 | ai:claude
#[test]
fn global_args_reach_registered_and_legacy_commands() {
    use crate::cli::OutputFormat;
    for argv in [
        vec!["aida", "--format", "toon", "away"],
        vec!["aida", "away", "--format", "toon"],
    ] {
        let cli = crate::TEST_CLI.try_parse_from(&argv).unwrap();
        assert!(matches!(cli.command, Command::Registered(_)), "{argv:?}");
        assert!(
            matches!(cli.globals.format, Some(OutputFormat::Toon)),
            "{argv:?}"
        );
    }
    let cli = crate::TEST_CLI
        .try_parse_from(["aida", "-p", "demo", "--format", "json", "list"])
        .unwrap();
    assert!(matches!(
        cli.command
            .registered::<crate::requirements_cli::ListArgs>(),
        crate::requirements_cli::ListArgs { .. }
    ));
    assert!(matches!(cli.globals.format, Some(OutputFormat::Json)));
    assert_eq!(cli.globals.project.as_deref(), Some("demo"));
    let cli = crate::TEST_CLI
        .try_parse_from(["aida", "--file", "r.yaml", "home"])
        .unwrap();
    assert_eq!(cli.globals.file.as_deref(), Some("r.yaml"));
}

// A migrated built-in still shadows an `aida-<name>` extension on PATH.
// trace:STORY-1728.aca82bf2 | ai:claude
#[test]
fn registered_commands_shadow_path_extensions() {
    let names = crate::user_alias::real_subcommand_names();
    for reg in REGISTRY {
        assert!(
            names.contains(reg.name),
            "`{}` is not a real subcommand",
            reg.name
        );
    }
    let shadowed = crate::external_cmd::shadowed_names();
    let argv = vec!["aida".to_string(), "away".to_string()];
    assert_eq!(crate::external_cmd::dispatch_name(&argv, &shadowed), None);

    let dir = tempfile::tempdir().unwrap();
    let stub = dir.path().join("aida-away");
    crate::test_exec::write_executable(&stub, "#!/bin/sh\nexit 0\n");
    let installed = crate::external_cmd::discover_in(Some(dir.path().as_os_str()), &shadowed);
    assert!(
        installed.iter().all(|ext| ext.name != "away"),
        "a PATH `aida-away` must not be offered over the built-in"
    );
}

/// Production code reaches the clap tree through the injected support, so no
/// consumer can miss a registered command. Test modules may still use the
/// derived `Cli` parser directly.
// trace:STORY-1728.aca82bf2 | ai:claude
#[test]
fn production_code_uses_only_the_built_command_tree() {
    const FORBIDDEN: &[&str] = &[
        "Cli::command(",
        "Cli::parse(",
        "Cli::parse_from(",
        "Cli::try_parse",
        "Cli::from_arg_matches",
        "Cli as clap::CommandFactory",
        "Cli as CommandFactory",
        "<Cli as clap::Parser>",
        "Cli as Parser",
    ];
    let src = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    let mut hits = Vec::new();
    for path in production_sources(&src) {
        let name = path.strip_prefix(&src).unwrap().display().to_string();
        if name == "command_registry.rs" {
            continue;
        }
        let text = std::fs::read_to_string(&path).unwrap();
        for (line_no, line) in production_lines(&text) {
            if FORBIDDEN.iter().any(|pat| line.contains(pat)) {
                hits.push(format!("{name}:{line_no}: {}", line.trim()));
            }
        }
    }
    assert!(
        hits.is_empty(),
        "use crate::CLI_SUPPORT for the registered tree and parser:\n{}",
        hits.join("\n")
    );
}

/// The cmdkit framework names. They live in `cmdkit`; `command_registry`
/// must neither re-export them nor be the path consumers import them through,
/// or the main SCC regrows (TASK-3448).
const CMDKIT_FRAMEWORK: &[&str] = &[
    "OutputFormat",
    "StakeholderAction",
    "GlobalArgs",
    "Handler",
    "Flow",
    "returned",
    "StoreCtx",
    "CmdPolicy",
    "DispatchCtx",
    "CommandReg",
    "Invocation",
    "CliSupport",
];

/// Boundary violations in one production source: a framework re-export from
/// `command_registry.rs`, or any file naming a framework item through a
/// `command_registry::` path (single item or brace group, across lines).
// trace:TASK-3448.acf4f519 | ai:claude
fn cmdkit_boundary_violations(name: &str, text: &str) -> Vec<String> {
    let is_framework = |item: &str| {
        let item = item.split(" as ").next().unwrap_or("").trim();
        CMDKIT_FRAMEWORK.contains(&item)
    };
    let mut hits = Vec::new();
    let lines = production_lines(text);
    if name == "command_registry.rs" {
        for (line_no, line) in &lines {
            let t = line.trim_start();
            if (t.starts_with("pub use") || t.starts_with("pub(crate) use"))
                && (t.contains("cmdkit") || CMDKIT_FRAMEWORK.iter().any(|n| t.contains(n)))
            {
                hits.push(format!("{name}:{line_no}: re-export {}", t.trim()));
            }
        }
    }
    let body: String = lines.iter().map(|(_, l)| *l).collect::<Vec<_>>().join("\n");
    let mut rest = body.as_str();
    while let Some(at) = rest.find("command_registry::") {
        rest = &rest[at + "command_registry::".len()..];
        let items: Vec<&str> = if let Some(group) = rest.strip_prefix('{') {
            group.split('}').next().unwrap_or("").split(',').collect()
        } else {
            let end = rest
                .find(|c: char| !(c.is_alphanumeric() || c == '_'))
                .unwrap_or(rest.len());
            vec![&rest[..end]]
        };
        for item in items.into_iter().filter(|i| is_framework(i)) {
            hits.push(format!("{name}: command_registry::{}", item.trim()));
        }
    }
    hits
}

/// Consumers import the framework from `cmdkit`; `command_registry` keeps
/// only its own registry items and the root callback injection.
// trace:TASK-3448.acf4f519 | ai:claude
#[test]
fn cmdkit_framework_never_routes_through_command_registry() {
    let src = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    let hits: Vec<String> = production_sources(&src)
        .into_iter()
        .flat_map(|path| {
            let name = path.strip_prefix(&src).unwrap().display().to_string();
            let text = std::fs::read_to_string(&path).unwrap();
            cmdkit_boundary_violations(&name, &text)
        })
        .collect();
    assert!(
        hits.is_empty(),
        "import cmdkit framework types from crate::cmdkit, never via command_registry:\n{}",
        hits.join("\n")
    );
}

// trace:TASK-3448.acf4f519 | ai:claude
#[test]
fn cmdkit_boundary_guard_rejects_restored_reexport_and_consumer_import() {
    let reexport = "use crate::cmdkit::{CommandReg, Flow};\npub use crate::cmdkit::{DispatchCtx, Flow};\npub fn registry() {}\n";
    assert_eq!(
        cmdkit_boundary_violations("command_registry.rs", reexport).len(),
        1
    );
    let single = "use crate::command_registry::Flow;\n";
    assert_eq!(cmdkit_boundary_violations("pr_cmd.rs", single).len(), 1);
    let grouped = "use crate::command_registry::{\n    REGISTRY,\n    DispatchCtx as Ctx,\n};\n";
    assert_eq!(cmdkit_boundary_violations("pr_cmd.rs", grouped).len(), 1);
    // Registry functions/statics and the private cmdkit import stay legal.
    let legit = "use crate::cmdkit::{CommandReg, DispatchCtx, Flow, Invocation};\nuse crate::command_registry::{REGISTRY, lookup};\nfn f() { crate::command_registry::dispatch(); }\n";
    assert!(cmdkit_boundary_violations("command_registry.rs", legit).is_empty());
    assert!(cmdkit_boundary_violations("main_dispatch.rs", legit).is_empty());
}

/// Every `.rs` file below `dir`, recursively, except test modules (a
/// `tests/` directory, `tests.rs`, or `*_tests.rs`).
fn production_sources(dir: &std::path::Path) -> Vec<std::path::PathBuf> {
    let mut out = Vec::new();
    let mut entries: Vec<_> = std::fs::read_dir(dir)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .collect();
    entries.sort();
    for path in entries {
        let name = path.file_name().unwrap().to_string_lossy().to_string();
        if path.is_dir() {
            if name != "tests" {
                out.extend(production_sources(&path));
            }
        } else if name.ends_with(".rs") && name != "tests.rs" && !name.ends_with("_tests.rs") {
            out.push(path);
        }
    }
    out
}

/// Non-comment lines outside inline `#[cfg(test)] mod … { … }` blocks.
fn production_lines(text: &str) -> Vec<(usize, &str)> {
    let lines: Vec<&str> = text.lines().collect();
    let mut out = Vec::new();
    let mut i = 0;
    while i < lines.len() {
        let line = lines[i];
        if line.trim() == "#[cfg(test)]" {
            if let Some(next) = lines.get(i + 1) {
                if next.trim_start().starts_with("mod ") && next.trim_end().ends_with('{') {
                    let indent = next.len() - next.trim_start().len();
                    let close = format!("{}}}", " ".repeat(indent));
                    i += 2;
                    while i < lines.len() && lines[i].trim_end() != close {
                        i += 1;
                    }
                    i += 1;
                    continue;
                }
            }
        }
        if !line.trim_start().starts_with("//") {
            out.push((i + 1, line));
        }
        i += 1;
    }
    out
}

// Commands whose read-only verbs stay open to guest stakeholders keep the
// legacy per-verb answers once registered.
// trace:STORY-1728.ac394c52 | ai:claude
#[test]
fn per_verb_stakeholder_policy_matches_the_legacy_table() {
    use StakeholderAction::*;
    for (argv, want) in [
        (vec!["aida", "plan", "verify", "p.md"], Read),
        (vec!["aida", "plan", "verify", "p.md", "--fix"], Write),
        (vec!["aida", "plan", "helpers", "TASK-1"], Read),
        (vec!["aida", "role", "list"], Read),
        (vec!["aida", "role", "active"], Read),
        (vec!["aida", "role", "enter", "advisor"], Role),
        (vec!["aida", "session", "leases"], Read),
        (vec!["aida", "session", "end"], Session),
        (vec!["aida", "worker", "directives"], Read),
        (vec!["aida", "worker", "gc"], Write),
        (vec!["aida", "punts", "list"], Read),
        (vec!["aida", "punts", "analyze"], Write),
    ] {
        let cli = crate::TEST_CLI
            .try_parse_from(&argv)
            .unwrap_or_else(|err| panic!("{argv:?}: {err}"));
        assert_eq!(
            crate::stakeholder_cli_action(&cli.command),
            want,
            "{argv:?}"
        );
    }
    let cli = crate::TEST_CLI
        .try_parse_from(["aida", "role", "list"])
        .unwrap();
    assert!(crate::role::role_restore_prompt_should_skip(&cli.command));
}

// trace:TASK-4437 | ai:claude
#[test]
fn task_4437_only_the_brief_answer_skips_the_role_question() {
    for (flags, skips) in [
        (&["--json", "--brief"][..], true),
        (&["--json"], false),
        (&["--line"], false),
        (&[], false),
    ] {
        let argv = [&["aida", "mandate", "status"], flags].concat();
        let cli = crate::TEST_CLI.try_parse_from(&argv).unwrap();
        assert_eq!(
            crate::role::role_restore_prompt_should_skip(&cli.command),
            skips,
            "{argv:?}"
        );
    }
}

// A real `mailbox retention prune` removes Git worktree registrations, so a
// read-only seat is refused it; its dry run stays a read.
// trace:TASK-b6b1278890774ef993d2ebc327862470-118 | ai:claude
#[test]
fn task118_retention_prune_is_a_write_and_its_dry_run_a_read() {
    use crate::stakeholder_role::stakeholder_action_allowed;
    let action = |argv: &[&str]| {
        let cli = crate::TEST_CLI
            .try_parse_from(argv)
            .unwrap_or_else(|err| panic!("{argv:?}: {err}"));
        crate::stakeholder_cli_action(&cli.command)
    };
    for argv in [
        &["aida", "mailbox", "retention", "prune"][..],
        &["aida", "mailbox", "retention", "prune", "--include-locked"][..],
    ] {
        let want = action(argv);
        assert_eq!(want, StakeholderAction::Write, "{argv:?}");
        for role in ["guest", "requester"] {
            assert!(!stakeholder_action_allowed(role, want), "{role} {argv:?}");
        }
    }
    let dry = action(&[
        "aida",
        "mailbox",
        "retention",
        "prune",
        "--include-locked",
        "--dry-run",
    ]);
    assert_eq!(dry, StakeholderAction::Read);
    assert!(stakeholder_action_allowed("guest", dry));
}

thread_local! {
    /// What each synthetic handler saw: `(handler, had_store)`.
    static SEEN: std::cell::RefCell<Vec<(&'static str, bool)>> =
        const { std::cell::RefCell::new(Vec::new()) };
}

fn synthetic_reg(run: Handler) -> &'static CommandReg {
    Box::leak(Box::new(CommandReg {
        name: "synthetic",
        help_after: "",
        command: || clap::Command::new("synthetic"),
        policy: |_| CmdPolicy {
            stakeholder: StakeholderAction::Read,
            per_write_auto_push: false,
            skip_role_restore_prompt: false,
            team_identity_write: false,
        },
        run,
    }))
}

fn synthetic_invocation(run: Handler) -> Invocation {
    let reg = synthetic_reg(run);
    Invocation {
        initialize_aliases: crate::spec_arg::ensure_alias_map,
        reg,
        matches: (reg.command)().get_matches_from(["synthetic"]),
    }
}

// Advisor condition (a): an Early handler runs exactly once, at the early
// point, with no store, and always finishes there; it can never reach a
// storage dispatcher. A store-phase handler that defers at the early point
// sees no store there and runs again only when a dispatcher hands it one.
// trace:STORY-1728.ac394c52 | ai:claude
#[test]
fn early_handlers_run_without_a_store_and_continue_reaches_the_store_phase() {
    let globals = crate::TEST_CLI
        .try_parse_from(["aida", "status"])
        .unwrap()
        .globals;
    SEEN.with(|seen| seen.borrow_mut().clear());

    let early = synthetic_invocation(Handler::Early(|_, ctx| {
        SEEN.with(|seen| seen.borrow_mut().push(("early", ctx.store.is_some())));
        Ok(())
    }));
    assert_eq!(early.run_early(&globals).unwrap(), Flow::Return);
    let store_path = std::path::Path::new("fixture-store");
    let reached_store = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let store = StoreCtx::Distributed {
            store_path,
            project_root_hint: None,
        };
        early.run_store(store, Some(&globals))
    }));
    assert!(
        reached_store.is_err(),
        "an Early handler must never run inside a storage dispatcher"
    );
    SEEN.with(|seen| assert_eq!(*seen.borrow(), vec![("early", false)]));

    SEEN.with(|seen| seen.borrow_mut().clear());
    let store = synthetic_invocation(Handler::Store(|_, ctx| {
        SEEN.with(|seen| seen.borrow_mut().push(("store", ctx.store.is_some())));
        Ok(if ctx.store.is_some() {
            Flow::Return
        } else {
            Flow::Continue
        })
    }));
    assert_eq!(store.run_early(&globals).unwrap(), Flow::Continue);
    let ctx = StoreCtx::Distributed {
        store_path,
        project_root_hint: None,
    };
    assert_eq!(store.run_store(ctx, None).unwrap(), Flow::Return);
    SEEN.with(|seen| {
        assert_eq!(*seen.borrow(), vec![("store", false), ("store", true)]);
    });
}

/// The body of `fn run()` in `cli_entry.rs`, up to its closing brace.
fn run_fn_body() -> String {
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src/cli_entry.rs");
    let text = std::fs::read_to_string(path).unwrap();
    // Match the function name without coupling this invariant to its parameters.
    // trace:BUG-2505 | ai:codex
    let start = text
        .find("\npub(crate) fn run(")
        .expect("cli_entry.rs defines run()");
    let end = start + text[start..].find("\n}\n").expect("run() closes");
    text[start..end].to_string()
}

// Advisor condition (a), dispatcher side: `run()` reaches the early dispatch
// point before it resolves or opens any store, so no Early handler runs with
// storage, the cache or the graph initialised; and each storage stage has
// exactly one dispatch site, so a `Flow::Continue` from the early point is
// served by one store dispatch (legacy or git-backend, with the distributed
// pre-backend stage only a pass-through seam in front of the latter).
// trace:STORY-1728.ac394c52 | ai:claude
#[test]
fn run_dispatches_early_handlers_before_any_store_is_opened() {
    const STORE_INIT: &[&str] = &[
        "requirements_path",
        "Storage::new(",
        "run_on_distributed_store(",
        "handle_git_backend_command(",
        "CachedGitBackend",
        "find_project_root(",
        "open_store",
        "ensure_cache",
    ];
    let body = run_fn_body();
    let early = body
        .find("invocation.run_early(")
        .expect("run() has the early dispatch point");
    let prelude: Vec<&str> = body[..early]
        .lines()
        .filter(|line| !line.trim_start().starts_with("//"))
        .filter(|line| STORE_INIT.iter().any(|pat| line.contains(pat)))
        .collect();
    assert!(
        prelude.is_empty(),
        "run() touches storage before the early dispatch point:\n{}",
        prelude.join("\n")
    );
    assert_eq!(
        body.matches("invocation.run_early(").count(),
        1,
        "run() has exactly one early dispatch point"
    );

    let src = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    let mut sites = Vec::new();
    for path in production_sources(&src) {
        let name = path.strip_prefix(&src).unwrap().display().to_string();
        if name == "command_registry.rs" {
            continue;
        }
        let text = std::fs::read_to_string(&path).unwrap();
        for (_, line) in production_lines(&text) {
            if line.contains("invocation.run_early(") && name != "cli_entry.rs" {
                sites.push(format!("{name}: early"));
            }
            if line.contains("invocation.run_store(") {
                sites.push(name.clone());
            }
        }
    }
    sites.sort();
    assert_eq!(
        sites,
        ["cli_entry.rs", "git_backend_cmd.rs", "store_sync.rs"],
        "one store dispatch per stage: git-backend, legacy, distributed"
    );
    let store_sync =
        std::fs::read_to_string(src.join("store_sync.rs")).expect("store_sync.rs reads");
    let seam = store_sync
        .find("invocation.run_store(")
        .expect("distributed dispatch site");
    let tail = &store_sync[seam..];
    let next_fn = tail.find("\n}\n").expect("run_on_distributed_store closes");
    assert!(
        tail[..next_fn].contains("handle_git_backend_command(store_path, command)"),
        "a Continue at the distributed seam falls through to the git-backend dispatcher"
    );
}

/// `is_write_command` on main before the registry (origin/main a27fe3fc76,
/// status_awaiting.rs:1407, the base the policy fixture was captured at): the
/// commands the team-identity guard refuses under a shared `default` identity
/// when `AIDA_TEAM_REQUIRE_USER=1`. Every verb of these commands counted;
/// every other command was a read.
const MAIN_TEAM_IDENTITY_WRITES: &[&str] = &[
    "add",
    "archive",
    "brief",
    "comment",
    "defer",
    "do",
    "edit",
    "queue",
    "session",
    "unarchive",
    "undefer",
];

// Advisor condition (c), two-seat 5(b) identity: `team_identity_write` comes
// from each command's registration, and for every registered command and
// every one of its verbs it equals main's `is_write_command`. Any divergence
// changes which commands write under team identity, so it fails here.
// trace:STORY-1728.ac394c52 | ai:claude
#[test]
fn team_identity_write_matches_mains_is_write_command_for_every_verb() {
    let mut checked = 0;
    let mut diverged = Vec::new();
    for reg in REGISTRY {
        let want = MAIN_TEAM_IDENTITY_WRITES.contains(&reg.name);
        let mut paths = vec![Vec::new()];
        collect_paths(&(reg.command)(), &[], &mut paths);
        for path in paths {
            let mut argv = vec![reg.name.to_string()];
            argv.extend(path.iter().cloned());
            // Required arguments are absent; policies answer for an
            // unparseable invocation too (fail-closed).
            let matches = (reg.command)()
                .ignore_errors(true)
                .try_get_matches_from(&argv)
                .unwrap_or_else(|err| panic!("`aida {}`: {err}", argv.join(" ")));
            checked += 1;
            if (reg.policy)(&matches).team_identity_write != want {
                diverged.push(format!("aida {} (main: {want})", argv.join(" ")));
            }
        }
    }
    assert!(
        diverged.is_empty(),
        "team_identity_write diverges from main's is_write_command:\n{}",
        diverged.join("\n")
    );
    assert!(checked > REGISTRY.len(), "verbs were enumerated");
    for name in MAIN_TEAM_IDENTITY_WRITES {
        assert!(
            lookup(name).is_some(),
            "`{name}` is registered, so the parity above covered it"
        );
    }

    // The guard itself reads the registry answer for real argv.
    for (argv, want) in [
        (vec!["aida", "queue", "list"], true),
        (vec!["aida", "comment", "add", "TASK-1", "note"], true),
        (vec!["aida", "edit", "TASK-1", "--status", "approved"], true),
        (vec!["aida", "session", "leases"], true),
        (vec!["aida", "show", "TASK-1"], false),
        (vec!["aida", "rework", "TASK-1"], false),
        (vec!["aida", "status"], false),
        (vec!["aida", "team"], false),
    ] {
        let cli = crate::TEST_CLI
            .try_parse_from(&argv)
            .unwrap_or_else(|err| panic!("{argv:?}: {err}"));
        assert_eq!(
            crate::status_awaiting::is_write_command(&cli.command),
            want,
            "{argv:?}"
        );
    }
}

// The team-identity guard's exemptions keep main's classification: `aida
// team` and the machine-readable `aida status --json` stay silent.
// trace:STORY-1728.ac394c52 | ai:claude
#[test]
fn team_identity_guard_exemptions_match_main() {
    let team = parse_command(["aida", "team"]);
    assert_eq!(team.name(), "team");
    let status = parse_command(["aida", "status", "--json"]);
    assert!(status
        .args::<crate::status_cmd::StatusArgs>()
        .is_some_and(|args| args.json));
    let plain = parse_command(["aida", "status"]);
    assert!(!plain
        .args::<crate::status_cmd::StatusArgs>()
        .is_some_and(|args| args.json));
    assert!(team.args::<crate::status_cmd::StatusArgs>().is_none());
}

fn ordering_reg(name: &'static str, help_after: &'static str) -> &'static CommandReg {
    Box::leak(Box::new(CommandReg {
        name,
        help_after,
        command: || clap::Command::new("ordering"),
        policy: |_| CmdPolicy {
            stakeholder: StakeholderAction::Read,
            per_write_auto_push: false,
            skip_role_restore_prompt: false,
            team_identity_write: false,
        },
        run: Handler::Store(|_, _| Ok(Flow::Return)),
    }))
}

// A help_after cycle among registered commands is rejected by name, never
// appended silently at the end of help.
// trace:STORY-1728.ac5ac281 | ai:claude
#[test]
fn help_after_cycle_is_rejected() {
    let a = ordering_reg("cyc-a", "cyc-b");
    let b = ordering_reg("cyc-b", "cyc-a");
    let err = help_order(&["status"], &[a, b]).expect_err("a cycle never resolves");
    assert!(
        err.contains("`cyc-a` (help_after `cyc-b`)")
            && err.contains("`cyc-b` (help_after `cyc-a`)"),
        "{err}"
    );
    let unknown = ordering_reg("orphan", "no-such-command");
    let err = help_order(&["status"], &[unknown]).expect_err("an unknown anchor is an error");
    assert!(
        err.contains("`orphan` (help_after `no-such-command`)"),
        "{err}"
    );
}

// Entries sharing one anchor land right after it in name order, whatever the
// input order, and chained anchors resolve across rounds.
// trace:STORY-1728.ac5ac281 | ai:claude
#[test]
fn shared_help_after_anchor_places_entries_in_name_order() {
    let alpha = ordering_reg("alpha", "list");
    let beta = ordering_reg("beta", "list");
    let gamma = ordering_reg("gamma", "list");
    let child = ordering_reg("child", "beta");
    let want = vec!["add", "list", "alpha", "beta", "child", "gamma", "show"];
    for regs in [
        [alpha, beta, gamma, child],
        [gamma, child, alpha, beta],
        [child, beta, gamma, alpha],
    ] {
        assert_eq!(
            help_order(&["add", "list", "show"], &regs).unwrap(),
            want,
            "input order {:?}",
            regs.iter().map(|reg| reg.name).collect::<Vec<_>>()
        );
    }
    // `help_after: ""` is the first command, and those siblings sort too.
    let first = ordering_reg("first", "");
    let front = ordering_reg("front", "");
    assert_eq!(
        help_order(&["add", "list"], &[front, alpha, first]).unwrap(),
        vec!["first", "front", "add", "list", "alpha"]
    );
    assert!(
        help_order(&built_legacy_names(), REGISTRY).is_ok(),
        "every real registration resolves"
    );
}

fn built_legacy_names() -> Vec<&'static str> {
    Cli::command()
        .get_subcommands()
        .map(|sub| &*Box::leak(sub.get_name().to_string().into_boxed_str()))
        .collect()
}

/// The files criterion 4 keeps a new flag out of.
fn is_hot_file(name: &str) -> bool {
    matches!(
        name,
        "cli.rs"
            | "cmdkit.rs"
            | "lib.rs"
            | "command_registry.rs"
            | "git_backend_cmd.rs"
            | "stakeholder_role.rs"
            | "role.rs"
    ) || (name.starts_with("lib_part") && name.ends_with(".rs"))
}

/// Every clap-derived type outside the hot files: `(name, is_enum)`.
fn command_clap_types(src: &std::path::Path) -> Vec<(String, bool)> {
    let item = regex::Regex::new(r"^\s*pub(\([^)]*\))?\s+(enum|struct)\s+(\w+)").unwrap();
    let mut out = Vec::new();
    // trace:TASK-3783 | ai:codex
    let cmdkit_src = src
        .parent()
        .unwrap()
        .parent()
        .unwrap()
        .join("aida-cmdkit/src");
    let mut sources = production_sources(src);
    sources.extend(production_sources(&cmdkit_src));
    for path in sources {
        let name = path.file_name().unwrap().to_string_lossy().to_string();
        // Scan cmdkit declarations too; only GlobalArgs is exempt below.
        // Keep cmdkit hot so it cannot grow command-specific flag handling.
        // trace:TASK-3425 | ai:codex
        if path.parent() == Some(src) && is_hot_file(&name) && name != "cmdkit.rs" {
            continue;
        }
        let text = std::fs::read_to_string(&path).unwrap();
        let lines: Vec<&str> = text.lines().collect();
        let mut i = 0;
        while i < lines.len() {
            if lines[i].trim_start().starts_with("#[derive(") {
                let mut derive = lines[i].to_string();
                while !derive.contains(")]") && i + 1 < lines.len() {
                    i += 1;
                    derive.push_str(lines[i]);
                }
                let clap = ["Parser", "Args", "Subcommand"].iter().any(|d| {
                    derive.contains(&format!("::{d}"))
                        || derive.contains(&format!("({d}"))
                        || derive.contains(&format!(" {d}"))
                });
                if clap {
                    if let Some(caps) = lines[i + 1..].iter().find_map(|line| item.captures(line)) {
                        // Only the shared root options may live outside a command module.
                        // trace:TASK-3425 | ai:codex
                        if (path.parent() == Some(src)
                            || path.parent() == Some(cmdkit_src.as_path()))
                            && name == "cmdkit.rs"
                            && &caps[3] == "GlobalArgs"
                            && &caps[2] == "struct"
                        {
                            i += 1;
                            continue;
                        }
                        out.push((caps[3].to_string(), &caps[2] == "enum"));
                    }
                }
            }
            i += 1;
        }
    }
    out.sort();
    out.dedup();
    out
}

/// The last `n` characters of `text`, cut on a char boundary.
fn last_chars(text: &str, n: usize) -> &str {
    let from = text
        .char_indices()
        .rev()
        .nth(n.saturating_sub(1))
        .map_or(0, |(at, _)| at);
    &text[from..]
}

/// The offset just past the bracket closing the one opened before `from`.
fn close_of(bytes: &[u8], from: usize) -> usize {
    let (mut end, mut depth) = (from, 1);
    while depth > 0 && end < bytes.len() {
        depth += match bytes[end] {
            b'{' | b'(' | b'[' => 1,
            b'}' | b')' | b']' => -1,
            _ => 0,
        };
        end += 1;
    }
    end
}

/// The offset of the innermost bracket still open at `at`.
fn enclosing_open(bytes: &[u8], at: usize) -> Option<usize> {
    let mut depth = 0;
    for at in (0..at).rev() {
        match bytes[at] {
            b'}' | b')' | b']' => depth += 1,
            b'{' | b'(' | b'[' if depth == 0 => return Some(at),
            b'{' | b'(' | b'[' => depth -= 1,
            _ => {}
        }
    }
    None
}

/// `text` with every bracketed group below the top level removed.
fn top_level(text: &str) -> String {
    let mut out = String::new();
    let mut depth = 0;
    for ch in text.chars() {
        match ch {
            '{' | '(' | '[' => depth += 1,
            '}' | ')' | ']' => depth -= 1,
            _ if depth == 0 => out.push(ch),
            _ => {}
        }
    }
    out
}

/// Each arm's pattern (guard included) in a match block's `body`. An arm's
/// expression ends at a top-level `,`, or at a closed `{…}` block that no
/// `else`, `.`, `?` or `,` continues. trace:TASK-1954 trace:TASK-1982 | ai:claude
fn match_arm_patterns(body: &str) -> Vec<&str> {
    let bytes = body.as_bytes();
    let mut out = Vec::new();
    let mut at = 0;
    while at < bytes.len() {
        let start = at;
        let mut depth = 0i32;
        let mut arrow = None;
        while at < bytes.len() {
            match bytes[at] {
                b'{' | b'(' | b'[' => depth += 1,
                b'}' | b')' | b']' => depth -= 1,
                b'=' if depth == 0 && bytes.get(at + 1) == Some(&b'>') => {
                    arrow = Some(at);
                    break;
                }
                _ => {}
            }
            at += 1;
        }
        let Some(arrow) = arrow else { break };
        out.push(&body[start..arrow]);
        at = arrow + 2;
        let mut depth = 0i32;
        while at < bytes.len() {
            match bytes[at] {
                b'{' | b'(' | b'[' => depth += 1,
                b'}' | b')' | b']' => {
                    depth -= 1;
                    if depth == 0 && bytes[at] == b'}' {
                        let rest = body[at + 1..].trim_start();
                        let continued =
                            rest.starts_with("else") || rest.starts_with(['.', '?', ',']);
                        if !continued {
                            at += 1;
                            break;
                        }
                    }
                }
                b',' if depth == 0 => {
                    at += 1;
                    break;
                }
                _ => {}
            }
            at += 1;
        }
    }
    out
}

// The arm splitter behind the hot-file guard reads only arm patterns, so an
// `else if` inside an unbraced arm body and a lowercase guard ident are not
// mistaken for a catch-all arm. trace:TASK-1954 trace:TASK-1982 | ai:claude
#[test]
fn match_arm_patterns_reads_patterns_not_bodies_or_guards() {
    let body = "
        X::A if verbose => run(),
        X::B => if a { 1 } else if b { 2 } else { 3 }
        X::C => { other => 1, },
        X::D(x) => x.go()?,
    ";
    let patterns: Vec<_> = match_arm_patterns(body).iter().map(|p| p.trim()).collect();
    assert_eq!(patterns, ["X::A if verbose", "X::B", "X::C", "X::D(x)"]);
    let with_wildcard = "X::A => 1, _ if late => 2, other => 3";
    let patterns: Vec<_> = match_arm_patterns(with_wildcard)
        .iter()
        .map(|p| p.trim())
        .collect();
    assert_eq!(patterns, ["X::A", "_ if late", "other"]);
}

/// Command enums whose variants a use item imports, regardless of path prefix.
// trace:TASK-1954 trace:TASK-1983 | ai:codex
fn imported_command_verbs(item: &str, enums: &[String]) -> Vec<String> {
    // Consume only each path segment and its separator. Consuming the next
    // segment too would hide the enum behind a crate/module prefix.
    let segment = regex::Regex::new(r"\b(\w+)\s*::\s*").unwrap();
    let verbs = regex::Regex::new(r"^(\*|\{[^}]*\}|[A-Z]\w*)").unwrap();
    segment
        .captures_iter(item)
        .filter(|caps| enums.iter().any(|name| name == &caps[1]))
        .filter_map(|caps| {
            let tail = &item[caps.get(0).unwrap().end()..];
            let imported = verbs.find(tail)?.as_str();
            (imported.trim_matches(['{', '}']).trim() != "self").then(|| caps[1].to_string())
        })
        .collect()
}

// trace:TASK-1954 trace:TASK-1983 | ai:codex
#[test]
fn imported_command_verbs_checks_each_qualified_enum_segment() {
    let enums = vec!["FooCommand".to_string()];
    for prefix in ["", "crate::", "crate::cli::", "super::", "super::cli::"] {
        for shape in ["*", "{A, B}", "{self, *}", "A as X"] {
            let item = format!("use {prefix}FooCommand::{shape};");
            assert_eq!(imported_command_verbs(&item, &enums), enums, "{item}");
        }
        let item = format!("use {prefix}FooCommand::{{self}};");
        assert!(imported_command_verbs(&item, &enums).is_empty(), "{item}");
    }
    assert!(imported_command_verbs("use OtherCommand::*;", &enums).is_empty());
    assert!(imported_command_verbs("use crate::FooCommand;", &enums).is_empty());
}

// Criterion 4, enforced: no hot file holds a per-verb dispatcher for a
// command's subcommand enum (a fn taking one, or a match over its variants
// with no catch-all arm), or a `{ … }` or tuple pattern over a command's clap
// type or variant without `..`. Any of these means a new flag or verb on
// that command must edit the hot file. Renaming imports (`use X as Y`) are
// followed, and any import of a command's verbs (glob, `{A, B}` group, or a
// single variant) is refused outright, since bare variants would slip past
// every check.
// trace:STORY-1728.ac245f28 | ai:claude
#[test]
fn adding_a_flag_to_a_command_cannot_require_a_hot_file_edit() {
    let src = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    let types = command_clap_types(&src);
    assert!(
        types.len() > 100,
        "clap types were collected: {}",
        types.len()
    );
    let decl = regex::Regex::new(r"(enum|struct|impl|for|fn)\s+$").unwrap();
    let comment = regex::Regex::new(r"//[^\n]*").unwrap();
    let use_item = regex::Regex::new(r"\buse\s+[^;]*;").unwrap();
    let rename = regex::Regex::new(r"\b(\w+)\s+as\s+(\w+)\b").unwrap();
    let fn_open = regex::Regex::new(r"\bfn\s+(\w+)\s*(<[^>]*>)?\s*\(").unwrap();
    let param_type = regex::Regex::new(r":\s*&?(?:mut\s+)?(?:[\w:]*::)?(\w+)").unwrap();
    // A guarded wildcard can still require editing this match for a new verb.
    // trace:TASK-3111 trace:TASK-2855 | ai:codex
    // Only an unconditional wildcard or binding covers every new verb.
    let catch_all =
        regex::Regex::new(r"(?s)^\s*\|?\s*(?:ref\s+)?(?:mut\s+)?(_|[a-z_]\w*)\s*(?:@\s*_\s*)?$")
            .unwrap();
    for pattern in [
        "_ if cond",
        "value if cond",
        "ref value if cond",
        "value @ _ if cond",
    ] {
        assert!(!catch_all.is_match(pattern), "{pattern}");
    }
    for pattern in ["_", "value", "ref value", "mut value", "value @ _"] {
        assert!(catch_all.is_match(pattern), "{pattern}");
    }
    let arm_follow = regex::Regex::new(r"^\s*(=>|\||if\s)").unwrap();
    let match_kw = regex::Regex::new(r"\bmatch\b").unwrap();
    let mut violations = Vec::new();
    let mut entries: Vec<_> = std::fs::read_dir(&src)
        .unwrap()
        .map(|e| e.unwrap().path())
        .collect();
    entries.sort();
    for path in entries {
        let name = path.file_name().unwrap().to_string_lossy().to_string();
        if !is_hot_file(&name) {
            continue;
        }
        let raw = std::fs::read_to_string(&path).unwrap();
        // Blank comments in place so offsets still map to lines.
        let text = comment.replace_all(&raw, |caps: &regex::Captures| " ".repeat(caps[0].len()));
        let bytes = text.as_bytes();
        let line_of = |at: usize| text[..at].matches('\n').count() + 1;

        // This file's spellings of each clap type: its own name, plus any
        // `use … as` rename.
        let mut names: Vec<String> = types.iter().map(|(name, _)| name.clone()).collect();
        let mut enums: Vec<String> = types
            .iter()
            .filter(|(_, is_enum)| *is_enum)
            .map(|(name, _)| name.clone())
            .collect();
        for item in use_item.find_iter(&text) {
            for caps in rename.captures_iter(item.as_str()) {
                if names.contains(&caps[1].to_string()) {
                    names.push(caps[2].to_string());
                    if enums.contains(&caps[1].to_string()) {
                        enums.push(caps[2].to_string());
                    }
                }
            }
        }
        // After every rename is known, so `use X as Y; use Y::A;` is caught.
        for item in use_item.find_iter(&text) {
            for enum_name in imported_command_verbs(item.as_str(), &enums) {
                violations.push(format!(
                    "{name}:{} imports `{enum_name}` verbs; name them through the enum",
                    line_of(item.start()),
                ));
            }
        }
        // A variant segment is capitalised; `Type::method(…)` is a call.
        let group =
            regex::Regex::new(&format!(r"\b({})(::[A-Z]\w*)?\s*[{{(]", names.join("|"))).unwrap();
        let variant = regex::Regex::new(&format!(r"\b({})::[A-Z]\w*\b", enums.join("|"))).unwrap();

        for found in group.find_iter(&text) {
            if decl.is_match(last_chars(&text[..found.start()], 12)) {
                continue;
            }
            let end = close_of(bytes, found.end());
            // Only this level's own fields: drop nested groups.
            let fields = top_level(&text[found.end()..end - 1]);
            let listed = if found.as_str().ends_with('{') {
                !fields.trim().is_empty()
            } else {
                // One tuple field binds the whole payload; two or more
                // spell the variant out.
                fields.trim().trim_end_matches(',').contains(',')
            };
            if listed && !fields.contains("..") {
                violations.push(format!(
                    "{name}:{} `{}` lists every field; add `..`",
                    line_of(found.start()),
                    found.as_str().trim_end_matches(['{', '(']).trim()
                ));
            }
        }

        for found in fn_open.captures_iter(&text) {
            let open = found.get(0).unwrap().end();
            let params = &text[open..close_of(bytes, open) - 1];
            for ty in param_type.captures_iter(params) {
                if enums.contains(&ty[1].to_string()) {
                    violations.push(format!(
                        "{name}:{} fn {} dispatches `{}` verbs; move it into the command's module",
                        line_of(found.get(0).unwrap().start()),
                        &found[1],
                        &ty[1]
                    ));
                }
            }
        }

        // A match arm over a command's verbs, in a match with no catch-all.
        let mut seen_blocks = std::collections::BTreeSet::new();
        for found in variant.find_iter(&text) {
            let mut after = found.end();
            if matches!(bytes.get(after), Some(b'{' | b'(')) {
                after = close_of(bytes, after + 1);
            } else if let Some(gap) = text[after..].find(|ch: char| !ch.is_whitespace()) {
                if matches!(bytes.get(after + gap), Some(b'{' | b'(')) {
                    after = close_of(bytes, after + gap + 1);
                }
            }
            if !arm_follow.is_match(&text[after..]) {
                continue;
            }
            // The innermost unclosed bracket before the arm must be a `{`
            // opening a match (an unclosed `(` is `matches!` or a call).
            let Some(open) = enclosing_open(bytes, found.start()) else {
                continue;
            };
            if bytes[open] != b'{' {
                continue;
            }
            let head = &text[..open];
            let head = &head[head.rfind([';', '{', '}']).map_or(0, |at| at + 1)..];
            if !match_kw.is_match(head) || !seen_blocks.insert(open) {
                continue;
            }
            // Judge each arm's own pattern, so an `else if` in an arm body or
            // a lowercase guard (`X::A if verbose =>`) is not read as a
            // catch-all. trace:TASK-1954 trace:TASK-1982 | ai:claude
            let block = &text[open + 1..close_of(bytes, open + 1) - 1];
            let caught = match_arm_patterns(block).iter().any(|pattern| {
                catch_all
                    .captures(pattern)
                    .is_some_and(|caps| !matches!(&caps[1], "true" | "false"))
            });
            if !caught {
                violations.push(format!(
                    "{name}:{} matches every `{}` verb with no catch-all arm",
                    line_of(found.start()),
                    found.as_str().split("::").next().unwrap()
                ));
            }
        }
    }
    assert!(
        violations.is_empty(),
        "a new flag or verb on these commands would have to edit a hot file:\n{}",
        violations.join("\n")
    );
}
