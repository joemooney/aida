use super::*;
use clap::CommandFactory;

fn invoke(agent: &str) -> Result<()> {
    let matches = InitArgs::command()
        .try_get_matches_from(["init", "--agent", agent])
        .unwrap();
    run_init(
        &matches,
        &crate::cmdkit::DispatchCtx {
            globals: None,
            store: None,
        },
    )
}

fn git(root: &std::path::Path, args: &[&str]) {
    let output = crate::test_git::git_command()
        .current_dir(root)
        .args(args)
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
}

// Exercise the outer dispatcher, not just distributed_init_footprint.
// An invalid local agent is a tripwire for reaching vendor resolution.
// trace:BUG-2513 | ai:codex
#[test]
fn run_init_adoption_precedes_local_choices() {
    if let Some(output) = crate::test_env::run_path_isolated_test_output() {
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(!stdout.contains("Setup style:"), "{stdout}");
        assert!(!stdout.contains("Scaffold agent support for:"), "{stdout}");
        return;
    }
    let previous = std::env::current_dir().unwrap();
    // Plane discovery leaves out the temporary folder itself, not a project
    // below it. A lane may not write into the source folder.
    // trace:BUG-3120 | ai:claude
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    git(root, &["init"]);
    git(root, &["commit", "--allow-empty", "-m", "product"]);
    git(root, &["checkout", "--orphan", "aida-store"]);
    std::fs::create_dir_all(root.join("adoption")).unwrap();
    // Adoption evidence is sufficient for routing even with invalid settings.
    std::fs::write(root.join("adoption/settings.toml"), "invalid [").unwrap();
    git(root, &["add", "."]);
    git(root, &["commit", "-m", "plane"]);
    git(root, &["checkout", "main"]);
    std::env::set_current_dir(root).unwrap();
    for projected in [false, true] {
        if projected {
            let manifest = root.join(aida_core::adoption_projection::MANIFEST);
            std::fs::create_dir_all(manifest.parent().unwrap()).unwrap();
            std::fs::write(manifest, "").unwrap();
        }
        assert!(adopted_init_route(root).unwrap());
        let error = format!("{:#}", invoke("invalid-local-agent").unwrap_err());
        assert!(!error.contains("Invalid --agent"), "{error}");
        assert!(!root.join(".aida/config.toml").exists());
        assert!(!root.join("AGENTS.md").exists());
    }
    std::env::set_current_dir(previous).unwrap();
}

// A parent footprint must not suppress full setup (and its vendor choice)
// in a fresh nested repository. The invalid agent proves run_init reached
// the child's full-setup selection before any storage writes.
// trace:BUG-2513 | ai:codex
#[test]
fn run_init_nested_repo_ignores_parent_choices() {
    if crate::test_env::run_path_isolated_test() {
        return;
    }
    let previous = std::env::current_dir().unwrap();
    let tmp = tempfile::tempdir().unwrap();
    let child = tmp.path().join("child");
    std::fs::create_dir_all(tmp.path().join(".aida")).unwrap();
    std::fs::create_dir_all(&child).unwrap();
    git(tmp.path(), &["init"]);
    git(&child, &["init"]);
    std::env::set_current_dir(&child).unwrap();
    for footprint in ["minimal", "memory-lane"] {
        std::fs::write(
            tmp.path().join(".aida/config.toml"),
            format!("[scaffold]\nfootprint = '{footprint}'\n[agents]\nvendor = 'codex'\nenabled = ['claude']\n"),
        ).unwrap();
        let error = format!("{:#}", invoke("invalid-local-agent").unwrap_err());
        assert!(error.contains("Invalid --agent"), "{error}");
        assert!(!child.join(".aida/config.toml").exists());
    }
    std::env::set_current_dir(previous).unwrap();
}

// trace:TASK-HOME-2195 | ai:codex
fn check_gate_branch_notes(has_main: bool, operator_entry: bool) {
    const GUIDANCE: &str = "Add these lines to ~/.aida/config.toml:\n[gate_branches]\n\"";
    if let Some(output) = crate::test_env::run_path_isolated_test_output() {
        let init = String::from_utf8_lossy(&output.stderr);
        let doctor = String::from_utf8_lossy(&output.stdout);
        let missing = !has_main && !operator_entry;
        let entry = "/project/.git\" = \"trunk\"";
        for (channel, output) in [("init stderr", init), ("doctor stdout", doctor)] {
            assert_eq!(output.contains(GUIDANCE), missing, "{channel}: {output}");
            assert_eq!(output.contains(entry), missing, "{channel}: {output}");
        }
        return;
    }

    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("project");
    git(tmp.path(), &["init", "-b", "trunk", "origin"]);
    let origin = tmp.path().join("origin");
    git(&origin, &["commit", "--allow-empty", "-m", "product"]);
    if has_main {
        git(&origin, &["branch", "main"]);
    }
    git(tmp.path(), &["clone", "origin", "project"]);
    let config = crate::aida_home_dir().unwrap().join(".aida/config.toml");
    let entry = operator_entry.then(|| {
        let refusal = crate::gate::mandate_gates::committed_tip(&root)
            .unwrap_err()
            .to_string();
        // Exactly the printed lines work in a config without the table.
        refusal.split_once('\n').unwrap().1.to_owned()
    });
    if let Some(entry) = &entry {
        std::fs::create_dir_all(config.parent().unwrap()).unwrap();
        std::fs::write(&config, entry).unwrap();
        crate::gate::mandate_gates::load_human_gates(&root).unwrap();
    }

    let previous = std::env::current_dir().unwrap();
    std::env::set_current_dir(&root).unwrap();
    let args =
        InitArgs::command().get_matches_from(["init", "--footprint", "memory-lane", "--no-hooks"]);
    let ctx = crate::cmdkit::DispatchCtx {
        globals: None,
        store: None,
    };
    run_init(&args, &ctx).unwrap();
    crate::output_format::set_output_format_override(Some(crate::OutputFormat::Human));
    let doctor = &crate::doctor_cmd::DOCTOR;
    let crate::cmdkit::Handler::Early(run) = doctor.run else {
        unreachable!()
    };
    run(&(doctor.command)().get_matches_from(["doctor"]), &ctx).unwrap();
    std::env::set_current_dir(previous).unwrap();
    assert_eq!(std::fs::read_to_string(config).ok(), entry);
}

#[test]
fn init_and_doctor_propose_missing_gate_branch() {
    check_gate_branch_notes(false, false);
}

#[test]
fn init_and_doctor_keep_quiet_with_origin_main() {
    check_gate_branch_notes(true, false);
}

#[test]
fn init_and_doctor_keep_quiet_with_operator_entry() {
    check_gate_branch_notes(false, true);
}

// trace:TASK-4405 | ai:codex
#[test]
fn gate_branch_note_replaces_existing_operator_tables() {
    if crate::test_env::run_path_isolated_test() {
        return;
    }
    let tmp = tempfile::tempdir().unwrap();
    let origin = tmp.path().join("origin");
    git(tmp.path(), &["init", "-b", "trunk", "origin"]);
    git(&origin, &["commit", "--allow-empty", "-m", "product"]);
    git(tmp.path(), &["clone", "origin", "project"]);
    let root = tmp.path().join("project");
    let config = crate::aida_home_dir().unwrap().join(".aida/config.toml");
    std::fs::create_dir_all(config.parent().unwrap()).unwrap();
    let table = "[gate_branches]\n'/existing.git' = 'main'\n";
    let human_gates = "[mandate.human_gates]\nops = ['ship']\n";
    // A quote, then 256 apostrophes: the TOML writer's quote counter overflows on it.
    let value = format!("\"{}", "'".repeat(256));
    let odd = format!("[gate_branches]\n'/existing.git' = \"\\{value}\"\n");
    let odd = (odd.as_str(), Some(value.as_str()));
    for (declaration, expected) in [("gate_branches = {}\n", None), (table, Some("main")), odd] {
        let original = format!("{declaration}{human_gates}");
        std::fs::write(&config, &original).unwrap();
        let note = crate::gate::mandate_gates::missing_gate_branch_note(&root).unwrap();
        let (guidance, paste) = note.split_once('\n').unwrap();
        let removes_declaration = guidance.contains("remove the entire gate_branches declaration");
        let before_first_table = guidance.contains("before the first table header");
        assert!(removes_declaration && before_first_table, "{note}");
        let remaining = original.strip_prefix(declaration).unwrap();
        let updated = format!("{paste}\n{remaining}");
        std::fs::write(&config, &updated).unwrap();
        let gates = crate::gate::mandate_gates::load_human_gates(&root).unwrap();
        assert_eq!(gates.describe(), "ship (committed gates from origin/trunk)");
        let parsed: toml::Table = toml::from_str(&updated).unwrap();
        let previous = parsed["gate_branches"].get("/existing.git");
        assert_eq!(previous.and_then(toml::Value::as_str), expected);
    }
    // A trailing-slash alias of the Git directory is refused with its line, never a panic.
    let alias = format!("{}/", root.join(".git").canonicalize().unwrap().display());
    std::fs::write(
        &config,
        format!("[gate_branches]\n\"{alias}\" = \"\\{value}\"\n"),
    )
    .unwrap();
    let err = format!(
        "{:#}",
        crate::gate::mandate_gates::load_human_gates(&root).unwrap_err()
    );
    assert!(
        err.contains("must use the path of the Git directory"),
        "{err}"
    );
}
