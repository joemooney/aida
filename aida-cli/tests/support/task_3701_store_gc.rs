// trace:TASK-3701 | ai:codex
#[test]
fn bug_2686_gc_low_memory_sync_records_debug_event() {
    let fx = super::fixture();
    super::git(
        &fx.base,
        &["clone", "-qb", "aida-store", "origin.git", "aida-store"],
    );
    let store = fx.base.join("aida-store");
    let event_path = store.join(".aida/events.jsonl");
    std::fs::create_dir_all(event_path.parent().unwrap()).unwrap();
    std::fs::write(store.join(".git/info/exclude"), "/.aida/events.jsonl\n").unwrap();
    std::os::unix::fs::symlink("../metadata.yaml", &event_path).unwrap();
    std::fs::write(fx.base.join(".aida-workspace"), "name = 'test'\n").unwrap();
    std::fs::write(
        fx.repo.join(".aida/config.toml"),
        "[deployment]\nmode = 'distributed'\nstore_path = '../aida-store'\n",
    )
    .unwrap();
    for (prefix, log) in [
        (vec![], fx.repo.join(".aida/events.jsonl")),
        (
            vec!["--file", store.to_str().unwrap()],
            store.join(".git/aida-store-gc.jsonl"),
        ),
    ] {
        assert_sync_skip(&fx, prefix, &log);
    }
}

fn assert_sync_skip(fx: &super::Fx, mut args: Vec<&str>, log: &std::path::Path) {
    args.extend(["db", "sync", "--pull"]);
    let output = fx
        .cmd(&fx.repo, &args, false)
        .env("AIDA_STORE_GC_MIN_AVAILABLE_MIB", "1000000000")
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    let log = std::fs::read_to_string(log).unwrap_or_else(|err| {
        panic!(
            "missing skip record at {}: {err}; {output:?}",
            log.display()
        )
    });
    let events = serde_json::Deserializer::from_str(&log).into_iter::<serde_json::Value>();
    let skips = events
        .filter(|event| event.as_ref().unwrap()["kind"]["event"] == "StoreGcSkippedLowMemory");
    assert_eq!(skips.count(), 1, "{log}");
}
