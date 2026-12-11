//! Advisory post-Build timings for the last landed train. The run lock serializes
//! publication. Keep this receipt separate from strict, versioned recovery intent.
// trace:BUG-2584 | ai:codex
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use std::{cell::RefCell, collections::BTreeMap, path::Path, time::Instant};

const RECEIPT: &str = "last-merge.phases";
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct Phase {
    name: String,
    start: DateTime<Utc>,
    end: DateTime<Utc>,
    duration_ms: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct Report {
    train_pr: u64,
    phases: Vec<Phase>,
}

impl Report {
    pub(super) fn summary(&self) -> String {
        let mut totals = BTreeMap::new();
        for phase in &self.phases {
            let total = totals.entry(&phase.name).or_insert(0u64);
            *total = total.saturating_add(phase.duration_ms);
        }
        let durations = totals
            .into_iter()
            .map(|(name, ms)| format!("{name} {ms}ms"))
            .collect::<Vec<_>>();
        format!(
            "Train #{} merge phases: {}",
            self.train_pr,
            durations.join(", ")
        )
    }

    fn persist(&self, dir: &Path) -> std::io::Result<()> {
        let mut tmp = tempfile::NamedTempFile::new_in(dir)?;
        serde_json::to_writer(&mut tmp, self)?;
        tmp.as_file().sync_all()?;
        tmp.persist(dir.join(RECEIPT))?;
        Ok(())
    }

    pub(super) fn latest(dir: &Path) -> Option<Self> {
        let body = aida_core::seat_clone_detect::read_regular_file_result_with_limit(
            &dir.join(RECEIPT),
            4 * 1024 * 1024,
        )
        .ok()?;
        serde_json::from_str(&body).ok()
    }
}

struct Clock {
    report: Report,
    name: &'static str,
    wall: DateTime<Utc>,
    started: Instant,
}

impl Clock {
    fn switch(&mut self, name: &'static str) -> &'static str {
        let end = Utc::now();
        let now = Instant::now();
        self.report.phases.push(Phase {
            name: self.name.into(),
            start: self.wall,
            end,
            duration_ms: now.duration_since(self.started).as_millis() as u64,
        });
        self.wall = end;
        self.started = now;
        std::mem::replace(&mut self.name, name)
    }
}

thread_local! {
    static CLOCK: RefCell<Option<Clock>> = const { RefCell::new(None) };
    pub(super) static BUILD_END: std::cell::Cell<Option<DateTime<Utc>>> = const { std::cell::Cell::new(None) };
}

pub(crate) struct PhaseScope(Option<&'static str>);
pub(crate) fn phase(name: &'static str) -> PhaseScope {
    PhaseScope(CLOCK.with_borrow_mut(|c| c.as_mut().map(|clock| clock.switch(name))))
}
impl Drop for PhaseScope {
    fn drop(&mut self) {
        if let Some(previous) = self.0 {
            CLOCK.with_borrow_mut(|c| {
                if let Some(clock) = c {
                    clock.switch(previous);
                }
            });
        }
    }
}

/// Also keeps the parsed store objects of the landing: its gates read the
/// whole store about 30 times per member, nearly always unchanged.
// trace:BUG-2936 | ai:claude
pub(super) struct LandingClock {
    _parsed: aida_core::object_store::ParseScope,
}
impl LandingClock {
    pub(super) fn start(pr: u64, green: DateTime<Utc>, build: Option<DateTime<Utc>>) -> Self {
        let wall = Utc::now();
        let mut phases = Vec::new();
        for (name, start, end) in [
            ("Build completion to green observation", build, green),
            ("green observation to landing", Some(green), wall),
        ] {
            if let Some(start) = start.filter(|s| *s <= end) {
                phases.push(Phase {
                    name: name.into(),
                    start,
                    end,
                    duration_ms: (end - start).num_milliseconds() as u64,
                });
            }
        }
        crate::gate::dispatch_deps::STORE_LOOKUP_TIMER
            .set(Some(|| Box::new(phase("store refresh (lookup)"))));
        CLOCK.with_borrow_mut(|c| {
            *c = Some(Clock {
                report: Report {
                    train_pr: pr,
                    phases,
                },
                name: "final gate re-check",
                wall,
                started: Instant::now(),
            })
        });
        let _parsed = aida_core::object_store::ParseScope::enter();
        Self { _parsed }
    }

    pub(super) fn recorded(dir: Option<&Path>) {
        if let Some(mut clock) = CLOCK.with_borrow_mut(Option::take) {
            clock.switch("recorded");
            println!("{}", clock.report.summary());
            if let Some(dir) = dir {
                if let Err(error) = clock.report.persist(dir) {
                    eprintln!("could not journal train merge phases: {error}");
                }
            }
        }
    }
}
impl Drop for LandingClock {
    fn drop(&mut self) {
        crate::gate::dispatch_deps::STORE_LOOKUP_TIMER.set(None);
        CLOCK.with_borrow_mut(Option::take);
    }
}
