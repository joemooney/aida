use super::*;
use clap::FromArgMatches;

// trace:STORY-3962 | ai:codex
#[test]
fn retired_command_is_absent_and_harvest_still_confirms_a_file() {
    assert!(
        crate::command_registry::lookup("reconstitute").is_none(),
        "reconstitute is still registered"
    );

    let dir = tempfile::tempdir().unwrap();
    let file = harvest_from_fixture(dir.path());
    let mut store = aida_core::RequirementsStore::new();
    let req = aida_core::Requirement::new("Harvest fixture".into(), String::new());
    let spec = req.id.to_string();
    store.requirements.push(req);
    let _aida = crate::kernel::test_aida_exe::set("/bin/true".into());

    let matches = crate::TEST_CLI
        .built_command()
        .try_get_matches_from([
            "aida",
            "harvest",
            &spec,
            "--from",
            file.to_str().unwrap(),
            "--yes-all",
        ])
        .unwrap();
    let args =
        HarvestArgs::from_arg_matches(matches.subcommand_matches("harvest").unwrap()).unwrap();
    handle_harvest_command(
        dir.path(),
        &store,
        &args.spec,
        HarvestOptions {
            from: args.from,
            yes_all: args.yes_all,
            ..Default::default()
        },
    )
    .unwrap();
    assert!(consumed_marker_for(&file).is_some());
}
