// trace:BUG-3108 | ai:codex
use aida_core::seat_clone_detect::read_regular_file_result_with_limit;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::os::fd::AsRawFd;
use std::path::{Path, PathBuf};

type Timed<T> = (i64, T);
type Drift = (Option<String>, u32, u32, (usize, usize), bool);

#[derive(Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Kept {
    pub(super) root: PathBuf,
    pub(super) listing: Option<i64>,
    pub(super) drift: Option<Timed<Drift>>,
    pub(super) idle: Option<Timed<usize>>,
    pub(super) mail: BTreeMap<String, Timed<usize>>,
    #[serde(skip)]
    dirty: bool,
    #[serde(skip)]
    limit: i64,
}

const FILE: &str = "aida-cache/statusline-parts.json";

// Pin the directory through the read or atomic rename, even if it is replaced.
fn cache(common: &Path, create: bool) -> Option<(std::fs::File, PathBuf)> {
    let dir = crate::punt::seat_handshake_parent(common, &common.join(FILE), create).ok()??;
    let path = format!("/proc/self/fd/{}/statusline-parts.json", dir.as_raw_fd());
    Some((dir, path.into()))
}

#[cfg(test)]
thread_local! {
    pub(crate) static CLOCK: std::cell::Cell<Option<fn() -> i64>> = const { std::cell::Cell::new(None) };
}

pub(super) fn now() -> i64 {
    #[cfg(test)]
    if let Some(clock) = CLOCK.get() {
        return clock();
    }
    chrono::Utc::now().timestamp_millis()
}

impl Kept {
    pub(super) fn open(start: &Path, project: Option<&Path>) -> Option<Self> {
        let common = aida_core::mailbox_logical::common_git_of(start).ok()?;
        let root = common.parent()?;
        let limit = crate::statusline_root::keep_seconds(project?);
        if limit == 0 || common.file_name()? != ".git" || !root.join(".aida").is_dir() {
            return None;
        }
        let mut kept = cache(&common, false)
            .and_then(|(_dir, path)| read_regular_file_result_with_limit(&path, 65536).ok())
            .and_then(|s| serde_json::from_str::<Self>(&s).ok())
            .filter(|k| k.root == root)
            .unwrap_or_default();
        kept.root = root.into();
        kept.limit = limit;
        Some(kept)
    }

    fn window(&self) -> std::ops::RangeInclusive<i64> {
        let now = now();
        now - self.limit * 1000..=now
    }

    pub(super) fn fresh<T>(&self, item: Option<Timed<T>>) -> Option<T> {
        item.filter(|v| self.window().contains(&v.0)).map(|v| v.1)
    }

    pub(super) fn stamp<T>(&mut self, start: i64, value: T) -> Timed<T> {
        self.dirty = true;
        (start, value)
    }

    pub(super) fn save(mut self) {
        if !self.dirty || self.listing.is_none() {
            return;
        }
        let window = self.window();
        let fresh = |time| window.contains(&time);
        self.listing = self.listing.filter(|v| fresh(*v));
        self.drift = self.drift.take().filter(|v| fresh(v.0));
        self.idle = self.idle.take().filter(|v| fresh(v.0));
        self.mail.retain(|_, v| fresh(v.0));
        while self.mail.len() > 32 {
            let oldest = self.mail.iter().min_by_key(|(_, v)| v.0).unwrap().0.clone();
            self.mail.remove(&oldest);
        }
        let common = self.root.join(".git");
        if let Ok(bytes) = serde_json::to_vec(&self) {
            if let Some((_dir, path)) = cache(&common, true).filter(|_| bytes.len() <= 65536) {
                let _ = aida_core::fs_atomic::write_atomic_mode(&path, bytes, 0o600);
            }
        }
    }
}
