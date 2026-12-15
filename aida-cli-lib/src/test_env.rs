// trace:TASK-3784 | ai:codex
pub(crate) use crate::agent_registry::test_support::AgentSessionIsolation;
pub(crate) use aida_testkit::test_env::*;
use std::ffi::{OsStr, OsString};
use std::path::Path;

// trace:BUG-2842 | ai:codex
pub(crate) fn write_launch_profile_fixture(project: &Path) {
    use aida_core::scaffolding::launch_profile::{PROFILE_PATH, RECIPE};
    std::fs::write(project.join(PROFILE_PATH), RECIPE).unwrap();
}

pub(crate) struct EnvVarsGuard(aida_testkit::test_env::EnvVarsGuard);
impl EnvVarsGuard {
    pub(crate) fn apply(pairs: &[(&'static str, Option<&str>)]) -> Self {
        let inner = aida_testkit::test_env::EnvVarsGuard::apply(pairs);
        crate::session::test_support::forget_contained_export(pairs.iter().map(|(key, _)| *key));
        Self(inner.with_cleanup(cleanup))
    }
    pub(crate) fn set(pairs: &[(&'static str, &str)]) -> Self {
        Self::apply(
            &pairs
                .iter()
                .map(|(key, value)| (*key, Some(*value)))
                .collect::<Vec<_>>(),
        )
    }
    pub(crate) fn snapshot(keys: &[&'static str]) -> Self {
        Self(aida_testkit::test_env::EnvVarsGuard::snapshot(keys).with_cleanup(cleanup))
    }
    pub(crate) fn set_key(&mut self, key: &'static str, value: impl AsRef<OsStr>) {
        self.0.set_key(key, value);
    }
    pub(crate) fn unset_key(&mut self, key: &'static str) {
        self.0.unset_key(key);
    }
}
fn cleanup(keys: &[(&'static str, Option<OsString>)]) {
    crate::session::test_support::forget_contained_export(keys.iter().map(|(key, _)| *key));
}
#[cfg(test)]
mod tests {
    use super::*;
    /// TASK-1532 acceptance 2: A source-scan test fails on any raw
    /// set_var/remove_var in test code outside the helpers.
    // trace:TASK-1532 | ai:agy
    #[test]
    fn no_raw_env_writes_in_test_code() {
        let manifest_dir = Path::new(env!("CARGO_MANIFEST_DIR"));
        let mut offenders = scan_raw_env_writes_in_dir(&manifest_dir.join("src"));
        if manifest_dir.join("tests").is_dir() {
            offenders.extend(scan_raw_env_writes_in_dir(&manifest_dir.join("tests")));
        }
        // trace:TASK-3784 | ai:codex
        let testkit = manifest_dir.join("../aida-testkit");
        for directory in [testkit.join("src"), testkit.join("tests")] {
            if directory.is_dir() {
                offenders.extend(scan_raw_env_writes_in_dir(&directory));
            }
        }
        assert!(
            offenders.is_empty(),
            "found raw env::set_var / remove_var in test code outside helpers:\n{}",
            offenders.join("\n")
        );
    }

    /// General test-isolation hygiene discovered during BUG-2118:
    /// `std::env::set_current_dir` mutates the process-wide cwd across all
    /// libtest threads; any test that calls `set_current_dir(` directly must
    /// isolate in a one-test child via `run_path_isolated_test()`.
    ///
    /// Scope limitation: this source scanner checks literal `set_current_dir(`
    /// calls inside test files (`src/tests/**`, `tests/**`) and `#[cfg(...test...)]`
    /// blocks. Indirect cwd mutation through production code
    /// (`queue_cmd/work.rs::handle_queue_work`,
    /// `session_start.rs:2516`, `agent_launch.rs`, `reconstitute.rs`,
    /// `lib_part1.rs`, `session_end.rs`, ...) is not detected; tests reaching
    /// those production paths in-process must opt into `run_path_isolated_test()`
    /// explicitly.
    // trace:TASK-1970 | ai:antigravity
    #[test]
    fn no_unisolated_set_current_dir_in_test_code() {
        let manifest_dir = Path::new(env!("CARGO_MANIFEST_DIR"));
        let mut offenders = scan_unisolated_set_current_dir_in_dir(&manifest_dir.join("src"));
        if manifest_dir.join("tests").is_dir() {
            offenders.extend(scan_unisolated_set_current_dir_in_dir(
                &manifest_dir.join("tests"),
            ));
        }
        // trace:TASK-3784 | ai:codex
        let testkit = manifest_dir.join("../aida-testkit");
        for directory in [testkit.join("src"), testkit.join("tests")] {
            if directory.is_dir() {
                offenders.extend(scan_unisolated_set_current_dir_in_dir(&directory));
            }
        }
        assert!(
            offenders.is_empty(),
            "found set_current_dir in test code without run_path_isolated_test():\n{}",
            offenders.join("\n")
        );
    }
}
// trace:BUG-1994 | ai:codex
#[cfg(test)]
#[path = "tests/bug_1994_path_isolation_tests.rs"]
mod bug_1994_path_isolation_tests;

#[cfg(test)]
mod documentation_tests {
    // Check the attributes Rust actually attaches to each item, so the const
    // cannot silently take the isolation helper's rustdoc again.
    // trace:TASK-2189 | ai:codex
    #[test]
    fn path_isolation_rustdoc_belongs_to_the_function() {
        let source = syn::parse_file(include_str!("../../aida-testkit/src/test_env.rs")).unwrap();
        let docs = |attrs: &[syn::Attribute]| {
            attrs
                .iter()
                .filter_map(|attr| {
                    if !attr.path().is_ident("doc") {
                        return None;
                    }
                    let syn::Meta::NameValue(meta) = &attr.meta else {
                        return None;
                    };
                    let syn::Expr::Lit(expr) = &meta.value else {
                        return None;
                    };
                    let syn::Lit::Str(value) = &expr.lit else {
                        return None;
                    };
                    Some(value.value())
                })
                .collect::<Vec<_>>()
                .join("\n")
        };
        let function = source
            .items
            .iter()
            .find_map(|item| match item {
                syn::Item::Fn(item) if item.sig.ident == "run_path_isolated_test" => {
                    Some(docs(&item.attrs))
                }
                _ => None,
            })
            .unwrap();
        let constant = source
            .items
            .iter()
            .find_map(|item| match item {
                syn::Item::Const(item) if item.ident == "REQUIRE_BWRAP_LIVE_ENV" => {
                    Some(docs(&item.attrs))
                }
                _ => None,
            })
            .unwrap();
        assert!(
            function.contains("Returns true in the parent"),
            "{function}"
        );
        assert!(
            !constant.contains("Returns true in the parent"),
            "{constant}"
        );
        assert!(constant.contains("live-bwrap CI gate"), "{constant}");
    }
}

// trace:TASK-3884 | ai:codex
pub(crate) fn assert_lock_timeout(
    path: &std::path::Path,
    attempt: impl FnOnce(std::time::Instant) -> anyhow::Result<bool>,
) {
    use fs2::FileExt;
    use std::time::{Duration, Instant};
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    let held = std::fs::File::create(path).unwrap();
    held.lock_exclusive().unwrap();
    let (release, wait) = std::sync::mpsc::channel::<()>();
    let holder = std::thread::spawn(move || {
        let _ = wait.recv_timeout(Duration::from_secs(2));
        drop(held);
    });
    let start = Instant::now();
    let err = attempt(start + Duration::from_millis(20)).unwrap_err();
    assert_eq!(
        err.downcast_ref::<std::io::Error>().unwrap().kind(),
        std::io::ErrorKind::TimedOut
    );
    assert!((Duration::from_millis(20)..Duration::from_secs(1)).contains(&start.elapsed()));
    drop(release);
    holder.join().unwrap();
}
