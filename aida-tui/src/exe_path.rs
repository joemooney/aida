use std::{os::unix::fs::PermissionsExt, path::PathBuf, sync::OnceLock};

/// The `aida` beside the standalone `aida-tui`; never set inside `aida`.
static SIBLING: OnceLock<PathBuf> = OnceLock::new();

/// Select the CLI beside the standalone TUI before entering either run mode.
pub fn use_sibling_aida() -> anyhow::Result<()> {
    let path = resolve_sibling_aida_from(std::env::current_exe()?)?;
    anyhow::ensure!(SIBLING.set(path).is_ok(), "aida path already initialized");
    Ok(())
}

/// The `aida` beside the standalone TUI, when that is what runs.
// trace:STORY-3962 | ai:claude
pub(crate) fn sibling_aida() -> Option<PathBuf> {
    SIBLING.get().cloned()
}

/// The program control children run: the `aida` beside the standalone TUI,
/// otherwise `/proc/self/exe`, the image `aida` itself is running, which a
/// promotion that replaces the file does not change.
// trace:STORY-3962 | ai:claude
pub(crate) fn control_exe() -> PathBuf {
    control_exe_from(SIBLING.get())
}

fn control_exe_from(sibling: Option<&PathBuf>) -> PathBuf {
    sibling
        .cloned()
        .unwrap_or_else(|| PathBuf::from("/proc/self/exe"))
}

/// Resolve the CLI binary once so a long-running TUI survives a rebuild that
/// replaces its on-disk executable. Linux may report the old executable with
/// a ` (deleted)` suffix; use the replacement at the cleaned path when it
/// exists, otherwise let command spawning search `PATH`. The standalone TUI
/// uses the `aida` beside it instead.
// trace:TASK-1262 | ai:codex
pub(crate) fn aida_exe_path() -> PathBuf {
    if let Some(sibling) = SIBLING.get() {
        return sibling.clone();
    }
    static AIDA_EXE: OnceLock<PathBuf> = OnceLock::new();
    AIDA_EXE
        .get_or_init(|| resolve_aida_exe_from(std::env::current_exe().ok()))
        .clone()
}

fn resolve_aida_exe_from(current: Option<PathBuf>) -> PathBuf {
    if let Some(path) = current {
        let lossy = path.to_string_lossy();
        let cleaned = lossy
            .strip_suffix(" (deleted)")
            .map(PathBuf::from)
            .unwrap_or(path);
        if cleaned.exists() {
            return cleaned;
        }
    }
    PathBuf::from("aida")
}

// trace:STORY-3962 | ai:codex
fn clean_exe(current: PathBuf) -> anyhow::Result<PathBuf> {
    let bytes = current.as_os_str().as_encoded_bytes();
    if let Some(clean) = bytes.strip_suffix(b" (deleted)") {
        use std::os::unix::ffi::OsStrExt;
        let clean = std::ffi::OsStr::from_bytes(clean);
        let replacement = std::path::Path::new(clean);
        anyhow::ensure!(replacement.is_file(), "missing replacement at {clean:?}");
        return Ok(replacement.to_path_buf());
    }
    Ok(current)
}

fn executable(m: std::fs::Metadata) -> bool {
    m.is_file() && m.permissions().mode() & 0o111 != 0
}

fn resolve_sibling_aida_from(current: PathBuf) -> anyhow::Result<PathBuf> {
    let path = clean_exe(current)?.with_file_name("aida");
    anyhow::ensure!(
        path.metadata().is_ok_and(executable),
        "expected executable aida at {path:?}"
    );
    Ok(path)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn deleted_executable_path_uses_replacement_at_clean_path() {
        let dir = tempfile::tempdir().unwrap();
        let live = dir.path().join("aida");
        std::fs::write(&live, b"replacement").unwrap();
        let deleted = PathBuf::from(format!("{} (deleted)", live.display()));
        assert_eq!(resolve_aida_exe_from(Some(deleted)), live);
    }

    #[test]
    fn story_3962_sibling_and_deleted_image() {
        let dir = tempfile::tempdir().unwrap();
        let tui = dir.path().join("aida-tui");
        let deleted = dir.path().join("aida-tui (deleted)");
        assert!(resolve_sibling_aida_from(tui.clone()).is_err());
        let aida = dir.path().join("aida");
        std::os::unix::fs::symlink("/bin/true", &aida).unwrap();
        assert_eq!(resolve_sibling_aida_from(tui.clone()).unwrap(), aida);
        assert!(resolve_sibling_aida_from(deleted.clone()).is_err());
        std::fs::write(tui, "replacement").unwrap();
        assert_eq!(resolve_sibling_aida_from(deleted).unwrap(), aida);
    }

    // The standalone TUI's control children run the `aida` beside it, never
    // its own image.
    // trace:STORY-3962 | ai:claude
    #[test]
    #[cfg(target_os = "linux")]
    fn story_3962_standalone_selects_the_sibling() {
        let dir = tempfile::tempdir().unwrap();
        let aida = dir.path().join("aida");
        std::os::unix::fs::symlink("/bin/true", &aida).unwrap();
        let sibling = resolve_sibling_aida_from(dir.path().join("aida-tui")).unwrap();
        assert_eq!(control_exe_from(Some(&sibling)), aida);
        assert_ne!(
            control_exe_from(Some(&sibling)),
            PathBuf::from("/proc/self/exe")
        );
        assert_eq!(control_exe_from(None), PathBuf::from("/proc/self/exe"));
    }

    #[test]
    fn no_other_tui_source_uses_raw_current_executable_lookup() {
        let src_dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
        fn visit(dir: &std::path::Path, files: &mut Vec<PathBuf>) {
            for entry in std::fs::read_dir(dir).unwrap() {
                let path = entry.unwrap().path();
                if path.is_dir() {
                    visit(&path, files);
                } else if path.extension().and_then(|ext| ext.to_str()) == Some("rs") {
                    files.push(path);
                }
            }
        }
        let mut files = Vec::new();
        visit(&src_dir, &mut files);
        for path in files {
            if path == src_dir.join("exe_path.rs") {
                continue;
            }
            let source = std::fs::read_to_string(&path).unwrap();
            assert!(
                !source.contains(concat!("current_", "exe()")),
                "raw executable lookup in {}",
                path.display()
            );
        }
    }
}
