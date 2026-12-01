use super::StoreGcProject;
use crate::exec_context::Environment;

// trace:TASK-3698 | ai:codex
#[test]
fn store_gc_project_limits_respect_host_ceilings() {
    let oversized = "[store.gc]\nwindow_memory_mib = 100_000 # MiB\nthreads = 64";
    let smaller = "[store.gc]\nwindow_memory_mib = 256\nthreads = 1";
    for (config, overrides, expected) in [
        ("", None, (512, 2)),
        (oversized, None, (512, 2)),
        (smaller, None, (256, 1)),
        (oversized, Some(("513", "3")), (512, 2)),
        (smaller, Some(("512", "2")), (256, 1)),
        (oversized, Some((" 128 ", "1")), (128, 1)),
        (oversized, Some(("0", "4294967296")), (512, 2)),
    ] {
        let settings: StoreGcProject = toml::from_str(config).unwrap();
        let environment =
            Environment::from_pairs(overrides.into_iter().flat_map(|(window, threads)| {
                [
                    ("AIDA_STORE_GC_WINDOW_MIB".into(), window.into()),
                    ("AIDA_STORE_GC_THREADS".into(), threads.into()),
                ]
            }));
        assert_eq!(
            settings.store.gc.effective_limits(&environment),
            expected,
            "config {config:?}, overrides {overrides:?}"
        );
    }
}
