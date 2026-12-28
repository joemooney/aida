use std::{os::unix::fs::PermissionsExt, path::PathBuf};

static AIDA: std::sync::OnceLock<PathBuf> = std::sync::OnceLock::new();

/// Select the CLI beside the standalone TUI before entering either run mode.
pub fn use_sibling_aida() -> anyhow::Result<()> {
    let path = resolve_aida_exe_from(std::env::current_exe()?)?;
    anyhow::ensure!(AIDA.set(path).is_ok(), "aida path already initialized");
    Ok(())
}

pub(crate) fn init() -> anyhow::Result<()> {
    #[cfg(not(test))]
    if AIDA.get().is_none() {
        let path = resolve_builtin_exe_from(std::env::current_exe()?)?;
        let _ = AIDA.set(path);
    }
    Ok(())
}

#[cfg(not(test))]
pub(crate) fn aida_exe_path() -> PathBuf {
    AIDA.get().expect("TUI entry resolves aida").clone()
}

#[cfg(test)]
pub(crate) fn aida_exe_path() -> PathBuf {
    thread_local! {
        static DIR: tempfile::TempDir = tempfile::tempdir().unwrap();
    }
    DIR.with(|dir| {
        let path = dir.path().join("aida");
        if !path.exists() {
            std::os::unix::fs::symlink(std::env::current_exe().unwrap(), &path).unwrap();
        }
        resolve_aida_exe_from(dir.path().join("aida-tui")).unwrap()
    })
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

fn resolve_builtin_exe_from(current: PathBuf) -> anyhow::Result<PathBuf> {
    let path = clean_exe(current)?;
    anyhow::ensure!(
        path.metadata().is_ok_and(executable),
        "expected executable at {path:?}"
    );
    Ok(path)
}

fn resolve_aida_exe_from(current: PathBuf) -> anyhow::Result<PathBuf> {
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
        std::os::unix::fs::symlink("/bin/true", &live).unwrap();
        let deleted = PathBuf::from(format!("{} (deleted)", live.display()));
        assert_eq!(resolve_builtin_exe_from(deleted).unwrap(), live);
    }

    #[test]
    fn story_3962_builtin_uses_own_name() {
        let dir = tempfile::tempdir().unwrap();
        let own = dir.path().join("other-name");
        let deleted = dir.path().join("other-name (deleted)");
        std::os::unix::fs::symlink("/bin/false", dir.path().join("aida")).unwrap();
        assert!(resolve_builtin_exe_from(deleted.clone()).is_err());
        std::fs::write(&own, "not executable").unwrap();
        assert!(resolve_builtin_exe_from(deleted.clone()).is_err());
        std::fs::set_permissions(&own, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert_eq!(resolve_builtin_exe_from(own.clone()).unwrap(), own);
        assert_eq!(resolve_builtin_exe_from(deleted).unwrap(), own);
    }

    #[test]
    fn story_3962_sibling_and_deleted_image() {
        let dir = tempfile::tempdir().unwrap();
        let tui = dir.path().join("aida-tui");
        let deleted = dir.path().join("aida-tui (deleted)");
        assert!(resolve_aida_exe_from(tui.clone()).is_err());
        let aida = dir.path().join("aida");
        std::os::unix::fs::symlink("/bin/true", &aida).unwrap();
        assert_eq!(resolve_aida_exe_from(tui.clone()).unwrap(), aida);
        assert!(resolve_aida_exe_from(deleted.clone()).is_err());
        std::fs::write(tui, "replacement").unwrap();
        assert_eq!(resolve_aida_exe_from(deleted).unwrap(), aida);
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
