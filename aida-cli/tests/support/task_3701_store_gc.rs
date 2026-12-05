// trace:TASK-3701 | ai:claude
// A workspace inside an enclosing checkout logs to its own root's stream; an
// unwritable stream yields stderr only, with no file anywhere else.
#[test]
fn bug_2686_gc_low_memory_sync_records_debug_event() {
    let fx = super::fixture();
    super::git(&fx.base, &["init", "-q"]);
    let ws = fx.base.join("ws");
    let args = ["clone", "-qb", "aida-store", "origin.git", "ws/db/store"];
    super::git(&fx.base, &args);
    std::fs::create_dir_all(ws.join(".aida")).unwrap();
    let config = "[deployment]\nmode = 'distributed'\nstore_path = 'db/store'\n";
    std::fs::write(ws.join(".aida/config.toml"), config).unwrap();
    let log = ws.join(".aida/events.jsonl");
    let (stdout, _) = sync(&fx, &ws);
    assert_one_skip(&log, &stdout);
    assert!(
        !fx.base.join(".aida").exists(),
        "enclosing checkout got the event"
    );
    std::fs::remove_file(&log).unwrap();
    std::os::unix::fs::symlink("config.toml", &log).unwrap();
    let (stdout, stderr) = sync(&fx, &ws);
    assert_eq!(
        stderr
            .lines()
            .filter(|line| line.starts_with("Could not record low-memory store GC skip:"))
            .count(),
        1,
        "{stderr}"
    );
    assert!(!stdout.contains("GC skip"), "{stdout}");
    let full = std::fs::OpenOptions::new()
        .write(true)
        .open("/dev/full")
        .unwrap();
    let output = fx
        .cmd(&ws, &["db", "sync", "--pull"], false)
        .env("AIDA_STORE_GC_MIN_AVAILABLE_MIB", "1000000000")
        .stderr(full)
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    assert_eq!(
        std::fs::read_to_string(ws.join(".aida/config.toml")).unwrap(),
        config
    );
    assert!(!ws.join("db/store/.git/aida-store-gc.jsonl").exists());
    assert!(!fx.base.join(".aida").exists());

    let runtime = fx.store.join(".aida");
    std::fs::create_dir_all(&runtime).unwrap();
    let config = "[deployment]\nstore_path = \"\"\n";
    std::fs::write(runtime.join("config.toml"), config).unwrap();
    let (stdout, _) = sync(&fx, &fx.store);
    assert_one_skip(&runtime.join("events.jsonl"), &stdout);
}

fn assert_one_skip(log: &std::path::Path, stdout: &str) {
    let log_text = std::fs::read_to_string(log).expect(stdout);
    let events = serde_json::Deserializer::from_str(&log_text).into_iter::<serde_json::Value>();
    let skips =
        events.filter(|ev| ev.as_ref().unwrap()["kind"]["event"] == "StoreGcSkippedLowMemory");
    assert_eq!(skips.count(), 1, "{log_text}");
}

fn sync(fx: &super::Fx, cwd: &std::path::Path) -> (String, String) {
    let output = fx
        .cmd(cwd, &["db", "sync", "--pull"], false)
        .env("AIDA_STORE_GC_MIN_AVAILABLE_MIB", "1000000000")
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    let text = |b: &[u8]| String::from_utf8_lossy(b).into_owned();
    (text(&output.stdout), text(&output.stderr))
}
