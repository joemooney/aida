use super::*;

// trace:BUG-2807 | ai:codex
#[test]
fn bug2807_final_train_ci_retries_or_keeps_the_green_train() {
    if crate::test_env::run_path_isolated_test() {
        return;
    }
    for (failures, stderr) in [
        (1, ""),
        (1, "gh: HTTP 500"),
        (4, "unexpected end of JSON input"),
    ] {
        let f = Fixture::new(true);
        let forge = GitHubForge::new(f.root());
        let mut live = f.live(&forge);
        let state_path = f.root().join("transport.json");
        let read =
            || serde_json::from_reader::<_, Value>(fs::File::open(&state_path).unwrap()).unwrap();
        let mut state = read();
        state["land_for_real"] = json!(true);
        state["bad_run_reads"] = json!(failures);
        state["bad_run_stderr"] = json!(stderr);
        save(f.root(), &state);
        let members = [11, 12]
            .into_iter()
            .map(|pr| live.gate(pr).unwrap())
            .collect();
        let dir = f.root().join(".aida/train-journal");
        fs::create_dir(&dir).unwrap();
        let mut rails = ForgeRails::new(&mut live, "bug-2807".into()).with_journal(&dir);
        let outcome = drive(&mut rails, members).unwrap();
        let merged = failures == 1;
        let state = read();
        assert_eq!(
            state["bad_run_reads"],
            failures - failures.min(3),
            "{outcome:?}"
        );
        assert_eq!(
            state["prs"]["77"]["state"],
            if merged { "MERGED" } else { "OPEN" }
        );
        assert_eq!(calls(f.root()).len(), usize::from(merged));
        assert_eq!(outcome.ci_runs, 1);
        assert!(outcome.ejected.is_empty(), "{outcome:?}");
        assert_eq!(outcome.landed.len(), if merged { 2 } else { 0 });
        if !merged {
            assert!(outcome.error.unwrap().contains("resume from journal"));
            assert!(journal::entries(&dir)
                .unwrap()
                .iter()
                .any(|e| e.step == journal::Step::Merge && e.matches(&[11, 12])));
            assert!(rails.warnings.iter().any(|w| w.contains("left open")));
        }
    }
}
