// trace:BUG-3116 | ai:codex
fn wait_for_free_lock(path: &Path, mut release: Option<std::sync::mpsc::Sender<()>>) {
    let file = std::fs::File::open(path).unwrap();
    let start = std::time::Instant::now();
    while let Err(error) = fs2::FileExt::try_lock_exclusive(&file) {
        assert!(aida_core::file_lock::is_lock_contended(&error), "{error}");
        // On the first busy probe, let the reaper close the child's stdin.
        drop(release.take());
        assert!(start.elapsed().as_secs() < 10, "lock stayed held");
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    // Closing is not enough: a child another test starts now has a copy too.
    fs2::FileExt::unlock(&file).unwrap();
}
