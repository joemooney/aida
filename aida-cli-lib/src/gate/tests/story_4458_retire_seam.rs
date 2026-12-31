//! STORY-4458: test seams of `aida mandate retire-grants`. Each hook is taken
//! out while it runs, so it may start another run.
// trace:STORY-4458 | ai:claude
use std::cell::{Cell, RefCell};

type Hook = RefCell<Option<Box<dyn FnMut(&str)>>>;

thread_local! {
    pub(crate) static ARCHIVE_DEV: Cell<Option<u64>> = const { Cell::new(None) };
    pub(crate) static LOCK_WAITS: Cell<Option<std::time::Duration>> = const { Cell::new(None) };
    pub(crate) static AFTER_LISTING: Hook = const { RefCell::new(None) };
    pub(crate) static BEFORE_LOCK: Hook = const { RefCell::new(None) };
    pub(crate) static BEFORE_RENAME: Hook = const { RefCell::new(None) };
}

fn fire(hook: &'static std::thread::LocalKey<Hook>, id: &str) {
    let Some(mut f) = hook.with(|h| h.borrow_mut().take()) else {
        return;
    };
    f(id);
    hook.with(|h| *h.borrow_mut() = Some(f));
}

pub(super) fn archive_dev(dev: u64) -> u64 {
    ARCHIVE_DEV.with(Cell::get).unwrap_or(dev)
}
pub(super) fn lock_waits(waits: std::time::Duration) -> std::time::Duration {
    LOCK_WAITS.with(Cell::get).unwrap_or(waits)
}
pub(super) fn after_listing() {
    fire(&AFTER_LISTING, "");
}
pub(super) fn before_lock(id: &str) {
    fire(&BEFORE_LOCK, id);
}
pub(super) fn before_rename(id: &str) {
    fire(&BEFORE_RENAME, id);
}

/// Clears every hook, also when a test panics.
pub(crate) struct ResetSeams;
impl Drop for ResetSeams {
    fn drop(&mut self) {
        ARCHIVE_DEV.with(|d| d.set(None));
        LOCK_WAITS.with(|d| d.set(None));
        for hook in [&AFTER_LISTING, &BEFORE_LOCK, &BEFORE_RENAME] {
            hook.with(|h| *h.borrow_mut() = None);
        }
    }
}
