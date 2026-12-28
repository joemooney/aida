use std::{os::unix::fs::PermissionsExt, path::PathBuf};

#[cfg(not(test))]
static AIDA: std::sync::OnceLock<PathBuf> = std::sync::OnceLock::new();

pub(crate) fn init() -> anyhow::Result<()> {
    #[cfg(not(test))]
    if AIDA.get().is_none() {
        let path = resolve_aida_exe_from(std::env::current_exe()?)?;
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
fn resolve_aida_exe_from(current: PathBuf) -> anyhow::Result<PathBuf> {
    let bytes = current.as_os_str().as_encoded_bytes();
    if let Some(clean) = bytes.strip_suffix(b" (deleted)") {
        use std::os::unix::ffi::OsStrExt;
        let clean = std::ffi::OsStr::from_bytes(clean);
        let replacement = std::path::Path::new(clean);
        anyhow::ensure!(replacement.is_file(), "missing replacement at {clean:?}");
    }
    let path = current.with_file_name("aida");
    let executable = |m: std::fs::Metadata| m.is_file() && m.permissions().mode() & 0o111 != 0;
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
        assert_eq!(resolve_aida_exe_from(deleted).unwrap(), live);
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
