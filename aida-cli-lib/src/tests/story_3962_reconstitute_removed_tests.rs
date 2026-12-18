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
    let file = dir.path().join("t-1-drain-x.json");
    let candidate = "A merged squash PR no longer counts as unshipped";
    std::fs::write(
        &file,
        serde_json::json!({
            "candidates": [{
                "kind": "ac",
                "text": candidate,
                "rationale": "Squash merges replace the branch commits.",
                "confidence": 0.95
            }]
        })
        .to_string(),
    )
    .unwrap();
    let mut store = aida_core::RequirementsStore::new();
    let req = aida_core::Requirement::new("Harvest fixture".into(), String::new());
    let spec = req.id.to_string();
    store.requirements.push(req);
    let aida = dir.path().join("aida");
    crate::test_exec::write_executable(
        &aida,
        "#!/bin/sh\n{ printf '%s\\n' \"$@\"; /bin/cat; } >> aida.calls\n",
    );
    let _aida = crate::kernel::test_aida_exe::set(aida);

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
    let calls = std::fs::read_to_string(dir.path().join("aida.calls")).unwrap();
    assert!(
        calls.starts_with("edit\n")
            && calls.contains(&format!(
                "--description\n## Acceptance\n- AC1. {candidate}\n"
            )),
        "harvest did not pass the candidate to aida edit"
    );
    assert!(consumed_marker_for(&file).is_some());
}
