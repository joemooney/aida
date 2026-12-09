//! Overlay layer membership by (dev, ino): a layer inside the candidate, or the
//! candidate inside a layer, keeps it. Layers resolve in our root and in the
//! mounter's root (rootless mounters report pre-`pivot_root` paths). Doubt retains.
// trace:TASK-3793 | ai:claude
use super::MountEntry;
use std::ffi::CString;
use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};

/// Longest `..` walk before the proof gives up (and retains).
const WALK_BOUND: usize = 4096;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) struct Ident(u64, u64);

/// The layer paths of an overlay's super options; `None` when any value
/// cannot be decoded to an absolute path.
pub(super) fn layers(options: &[u8]) -> Option<Vec<PathBuf>> {
    let mut out = Vec::new();
    for option in options.split(|&b| b == b',') {
        let single = ["upperdir=", "workdir=", "lowerdir+=", "datadir+="]
            .iter()
            .find_map(|key| option.strip_prefix(key.as_bytes()));
        let pieces: Vec<&[u8]> = if let Some(value) = single {
            vec![value]
        } else if let Some(value) = option.strip_prefix(b"lowerdir=") {
            // The kernel octal-escapes a colon inside a name, so a raw colon
            // separates layers and an empty piece is the `::` data separator.
            value
                .split(|&b| b == b':')
                .filter(|p| !p.is_empty())
                .collect()
        } else {
            continue;
        };
        for piece in pieces {
            let path = super::decode_mount_path(piece);
            if !path.is_absolute() || path.as_os_str().as_bytes().contains(&b'\\') {
                return None;
            }
            out.push(path);
        }
    }
    Some(out)
}

fn ident(fd: &OwnedFd) -> io::Result<Ident> {
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    if unsafe { libc::fstat(fd.as_raw_fd(), &mut st) } != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(Ident(st.st_dev, st.st_ino))
}

/// `openat2(O_PATH)`, following symlinks as the kernel did at mount time.
fn open_path(dir: libc::c_int, path: &Path, resolve: u64) -> io::Result<OwnedFd> {
    let name = CString::new(path.as_os_str().as_bytes()).map_err(io::Error::other)?;
    // open_how is non-exhaustive: zero it, then set the fields we use.
    let mut how: libc::open_how = unsafe { std::mem::zeroed() };
    how.flags = (libc::O_PATH | libc::O_CLOEXEC) as u64;
    how.resolve = resolve;
    let size = std::mem::size_of::<libc::open_how>();
    let fd = unsafe { libc::syscall(libc::SYS_openat2, dir, name.as_ptr(), &how, size) };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(unsafe { OwnedFd::from_raw_fd(fd as libc::c_int) })
}

/// The identities from `fd` up to its root, `fd` first.
fn ancestry(mut fd: OwnedFd) -> io::Result<Vec<Ident>> {
    let mut chain = vec![ident(&fd)?];
    while chain.len() <= WALK_BOUND {
        fd = open_path(fd.as_raw_fd(), Path::new(".."), 0)?;
        let parent = ident(&fd)?;
        if Some(&parent) == chain.last() {
            return Ok(chain);
        }
        chain.push(parent);
    }
    Err(io::Error::other("ancestor walk exceeded its bound"))
}

/// The candidate's identity chain, resolved in our root.
pub(super) fn candidate_chain(candidate: &Path) -> io::Result<Vec<Ident>> {
    ancestry(open_path(libc::AT_FDCWD, candidate, 0)?)
}

/// Whether `mount` must keep the candidate. `process_root` is the mounting
/// process's `/proc/<pid>/root` when its namespace is not ours.
pub(super) fn retains(
    mount: &MountEntry,
    candidate: &[Ident],
    process_root: Option<&Path>,
) -> bool {
    if mount.fs != b"overlay" {
        return false;
    }
    let Some(layers) = layers(&mount.options) else {
        return true;
    };
    let root = match process_root
        .map(|r| open_path(libc::AT_FDCWD, r, 0))
        .transpose()
    {
        Ok(root) => root,
        Err(_) => return true,
    };
    layers.iter().any(|layer| {
        let mut resolved = false;
        let roots = [
            Some((libc::AT_FDCWD, 0)),
            root.as_ref()
                .map(|r| (r.as_raw_fd(), libc::RESOLVE_IN_ROOT)),
        ];
        for (dir, resolve) in roots.into_iter().flatten() {
            match open_path(dir, layer, resolve).and_then(ancestry) {
                Ok(chain) if chain.contains(&candidate[0]) || candidate.contains(&chain[0]) => {
                    return true;
                }
                Ok(_) => resolved = true,
                Err(e) if matches!(e.raw_os_error(), Some(libc::ENOENT | libc::ENOTDIR)) => {}
                Err(_) => return true,
            }
        }
        !resolved
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn overlay(options: &str) -> MountEntry {
        let line = format!("1 2 0:1 / /m rw - overlay none {options}");
        super::super::parse_mountinfo(line.as_bytes())
            .unwrap()
            .remove(0)
    }

    #[test]
    fn layers_decode_every_layer_option() {
        let opts = b"rw,lowerdir=/a\\072b:/c::/d,upperdir=/u,workdir=/w,lowerdir+=/e,datadir+=/f";
        let want = ["/a:b", "/c", "/d", "/u", "/w", "/e", "/f"].map(PathBuf::from);
        assert_eq!(layers(opts).unwrap(), want);
        assert!(layers(b"lowerdir=rel").is_none());
        assert!(layers(b"upperdir=/a\\:b").is_none());
    }

    #[test]
    fn retains_layers_that_overlap_the_candidate_by_identity() {
        let tmp = tempfile::tempdir().unwrap();
        let (p, ns) = (tmp.path().display(), tmp.path().join("ns"));
        let cand = ns.join("lane-overlay/id");
        std::fs::create_dir_all(cand.join("lower")).unwrap();
        std::fs::create_dir(tmp.path().join("other")).unwrap();
        std::fs::create_dir(ns.join("elsewhere")).unwrap();
        std::os::unix::fs::symlink(cand.join("lower"), tmp.path().join("live")).unwrap();
        let chain = candidate_chain(&cand).unwrap();
        for (opts, root, keep) in [
            (format!("lowerdir={p}/live"), None, true), // a symlink into it
            (
                format!("lowerdir={p}/ns/lane-overlay//id/lower"),
                None,
                true,
            ),
            (format!("lowerdir+={p}/ns"), None, true), // candidate inside the layer
            (format!("datadir+={p}/gone"), None, true), // resolves nowhere
            (format!("lowerdir={p}/other::{p}/other"), None, false),
            // Resolves only in the process root, inside the candidate.
            ("upperdir=/lane-overlay/id/lower".into(), Some(&ns), true),
            // ENOENT in the process root but resolves in ours.
            (format!("workdir={p}/ns/lane-overlay/id"), Some(&ns), true),
            (format!("workdir={p}/other"), Some(&ns), false),
            ("workdir=/elsewhere".into(), Some(&ns), false), // only in the process root
            (
                format!("workdir={p}/other"),
                Some(&tmp.path().join("no-root")),
                true,
            ),
        ] {
            let root = root.map(PathBuf::as_path);
            assert_eq!(
                retains(&overlay(&opts), &chain, root),
                keep,
                "{opts} in {root:?}"
            );
        }
    }
}
