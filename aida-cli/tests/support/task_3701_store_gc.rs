// trace:TASK-3701 | ai:codex
#[test]
fn bug_2686_gc_low_memory_sync_records_debug_event() {
    let fx = super::fixture();
    let output = fx
        .cmd(&fx.repo, &["db", "sync", "--pull"], false)
        .env("AIDA_STORE_GC_MIN_AVAILABLE_MIB", "1000000000")
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    let log = std::fs::read_to_string(fx.repo.join(".aida/events.jsonl")).unwrap();
    let events = serde_json::Deserializer::from_str(&log).into_iter::<serde_json::Value>();
    let skips = events
        .filter(|event| event.as_ref().unwrap()["kind"]["event"] == "StoreGcSkippedLowMemory");
    assert_eq!(skips.count(), 1, "{log}");
}
