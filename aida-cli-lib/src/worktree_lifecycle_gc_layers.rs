//! Overlay layer membership by (dev, ino): a layer inside the candidate, or the
//! candidate inside a layer, keeps it. Layers resolve in our root and in the
//! mounter's root (rootless mounters report pre-`pivot_root` paths). Doubt retains:
//! a malformed option, any backslash-spelled layer, or a failed link or bind proof.
// trace:TASK-3793 | ai:claude
use super::MountEntry;
use anyhow::Context;
use std::cell::RefCell;
use std::collections::BTreeSet;
use std::ffi::{CString, OsString};
use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::os::unix::fs::MetadataExt;
use std::path::{Component, Path, PathBuf};

/// Longest `..` walk before the proof gives up (and retains).
const WALK_BOUND: usize = 4096;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) struct Ident(u64, u64);

/// An identity and its ancestors up to the root; never empty.
#[derive(Debug)]
pub(super) struct Chain {
    this: Ident,
    ancestors: Vec<Ident>,
}

impl Chain {
    fn contains(&self, id: &Ident) -> bool {
        self.this == *id || self.ancestors.contains(id)
    }
}

/// One directory of a `..` walk: its identity and the mount ID it was seen on.
type Step = (Ident, u64);

/// Whether the row of mount ID `.0` has root `/`, given the statx device `.1`;
/// `None` for an unlisted ID, a row on another device or conflicting rows (a
/// recycled ID).
pub(super) type Roots<'a> = &'a dyn Fn(u64, u64) -> Option<bool>;

/// A mountinfo `major:minor` as a device number; `None` when malformed.
fn row_dev(dev: &[u8]) -> Option<u64> {
    let (major, minor) = std::str::from_utf8(dev).ok()?.split_once(':')?;
    Some(libc::makedev(major.parse().ok()?, minor.parse().ok()?))
}

/// [`Roots`] over full mountinfo rows (both namespaces'; mount IDs are global).
// trace:TASK-3793 | ai:claude
pub(super) fn by_id(mounts: &[MountEntry]) -> impl Fn(u64, u64) -> Option<bool> + '_ {
    move |id, dev| {
        let mut rows = mounts.iter().filter(|m| m.id == Some(id));
        let first = rows.next()?;
        let agree = rows.all(|m| m.dev == first.dev && m.root == first.root);
        (agree && row_dev(&first.dev) == Some(dev)).then(|| first.root == Path::new("/"))
    }
}

/// After a proof: re-reads every mountinfo in `sources`; each mount ID the
/// proof's [`Roots`] looked up (`used`) must map to the same rows as in `before`.
/// A missing ID, a changed row or an unreadable re-read is `false` (retain).
// trace:TASK-3793 | ai:claude
pub(super) fn unchanged(used: &BTreeSet<u64>, before: &[MountEntry], sources: &[&Path]) -> bool {
    let mut after = Vec::new();
    for source in sources {
        match std::fs::read(source).map(|b| super::parse_mountinfo(&b)) {
            Ok(Ok(rows)) => after.extend(rows),
            _ => return false,
        }
    }
    fn rows(set: &[MountEntry], id: u64) -> Vec<&MountEntry> {
        set.iter().filter(|m| m.id == Some(id)).collect()
    }
    used.iter()
        .all(|&id| !rows(before, id).is_empty() && rows(before, id) == rows(&after, id))
}

/// The layer paths of an overlay's super options, each flagged when its decoded
/// value holds a backslash (an escape or an ambiguous literal spelled it, so its
/// mount-time identity is unprovable and it retains); `None` when there are
/// none or any value is malformed. Values are mountinfo-decoded first; the kernel octal-escapes a
/// backslash there, so a bare one is malformed. `lowerdir+=`/`datadir+=` are
/// literal; the kernel unescapes `upperdir=`/`workdir=` (mountinfo shows the
/// escaped spelling), so a backslash there is doubt and retains. A layer key
/// with no `=` is malformed, whatever the other options say.
pub(super) fn layers(options: &[u8]) -> Option<Vec<(PathBuf, bool)>> {
    let mut out = Vec::new();
    for option in options.split(|&b| b == b',') {
        // trace:TASK-3793 | ai:claude
        if matches!(
            option,
            b"lowerdir" | b"lowerdir+" | b"datadir+" | b"upperdir" | b"workdir"
        ) {
            return None;
        }
        let legacy = option.strip_prefix(b"lowerdir=");
        let single = ["upperdir=", "workdir=", "lowerdir+=", "datadir+="]
            .iter()
            .find_map(|key| option.strip_prefix(key.as_bytes()));
        let Some(raw) = legacy.or(single) else {
            continue;
        };
        // trace:TASK-3793 | ai:claude
        if !octal_escaped(raw) {
            return None;
        }
        let value = super::decode_mount_path(raw).into_os_string().into_vec();
        // trace:TASK-3793 | ai:claude
        // An encoded colon (`\072`) is no legacy separator: it keeps its doubt.
        let escaped = value.contains(&b'\\') || raw.windows(4).any(|w| w == b"\\072");
        let upper = option.starts_with(b"upperdir=") || option.starts_with(b"workdir=");
        let pieces = if legacy.is_some() {
            lowerdirs(&value)?
        } else if upper && escaped {
            return None;
        } else {
            vec![value]
        };
        for piece in pieces {
            let path = PathBuf::from(OsString::from_vec(piece));
            if !path.is_absolute() {
                return None;
            }
            out.push((path, escaped));
        }
    }
    (!out.is_empty()).then_some(out)
}

/// Whether every `\` in a raw mountinfo value starts a byte-octal escape.
fn octal_escaped(raw: &[u8]) -> bool {
    let mut rest = raw;
    while let Some(at) = rest.iter().position(|&b| b == b'\\') {
        match &rest[at + 1..] {
            [b'0'..=b'3', b'0'..=b'7', b'0'..=b'7', tail @ ..] => rest = tail,
            _ => return false,
        }
    }
    true
}

/// Legacy `lowerdir=`: `\` escapes the next byte, `:` separates, and one `::`
/// starts the data-only layers, after which every separator must be `::`.
fn lowerdirs(value: &[u8]) -> Option<Vec<Vec<u8>>> {
    let (mut out, mut piece, mut data) = (Vec::new(), Vec::new(), false);
    let mut bytes = value.iter();
    while let Some(&b) = bytes.next() {
        match b {
            b'\\' => piece.push(*bytes.next()?),
            b':' if piece.is_empty() => return None,
            b':' => {
                out.push(std::mem::take(&mut piece));
                let double = bytes.as_slice().first() == Some(&b':');
                if double {
                    bytes.next();
                } else if data {
                    return None;
                }
                data |= double;
            }
            _ => piece.push(b),
        }
    }
    if piece.is_empty() {
        return None;
    }
    out.push(piece);
    Some(out)
}

/// `(identity, mount ID, owner)` of an open file; no mount ID fails (retains).
fn stat(fd: &OwnedFd) -> io::Result<(Ident, u64, u32)> {
    let mut st: libc::statx = unsafe { std::mem::zeroed() };
    let mask = libc::STATX_INO | libc::STATX_UID | libc::STATX_MNT_ID;
    let flags = libc::AT_EMPTY_PATH;
    if unsafe { libc::statx(fd.as_raw_fd(), c"".as_ptr(), flags, mask, &mut st) } != 0 {
        return Err(io::Error::last_os_error());
    }
    #[cfg(test)]
    if NO_MNT_ID.get() {
        st.stx_mask &= !libc::STATX_MNT_ID;
    }
    // trace:TASK-3793 | ai:claude
    if st.stx_mask & mask != mask {
        return Err(io::Error::other("statx lacks the inode, owner or mount ID"));
    }
    let dev = libc::makedev(st.stx_dev_major, st.stx_dev_minor);
    Ok((Ident(dev, st.stx_ino), st.stx_mnt_id, st.stx_uid))
}

#[cfg(test)]
thread_local!(static FAIL_BENEATH: std::cell::Cell<Option<i32>> = const { std::cell::Cell::new(None) });
#[cfg(test)] // the seam that stands in for a kernel without STATX_MNT_ID
thread_local!(static NO_MNT_ID: std::cell::Cell<bool> = const { std::cell::Cell::new(false) });

/// `openat2(O_PATH)` with the given resolve flags.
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

/// Whether the step from `w[0]` up to `w[1]` left no subdirectory bind.
fn crossed(w: &[Step], roots: Roots) -> bool {
    w[0].1 == w[1].1 || roots(w[0].1, w[0].0 .0) == Some(true)
}

/// The `(identity, mount ID)` steps up to the root. Every step's mount must be
/// listed on the step's device; each step out of a mount, and the last step,
/// must be on a mount whose root is `/` (a subdirectory bind hides real ancestors).
// trace:TASK-3793 | ai:claude
fn prove(steps: &[Step], roots: Roots) -> io::Result<Chain> {
    let root = |s: &Step| roots(s.1, s.0 .0);
    let proven = steps.iter().all(|s| root(s).is_some())
        && steps.windows(2).all(|w| crossed(w, roots))
        && steps.last().is_some_and(|s| root(s) == Some(true));
    let (Some((first, rest)), true) = (steps.split_first(), proven) else {
        return Err(io::Error::other(
            "a step on a bind, unknown or recycled mount",
        ));
    };
    Ok(Chain {
        this: first.0,
        ancestors: rest.iter().map(|s| s.0).collect(),
    })
}

/// The steps from `fd` up to its root.
fn walk(mut fd: OwnedFd) -> io::Result<Vec<Step>> {
    let (id, mnt, _) = stat(&fd)?;
    let mut steps = vec![(id, mnt)];
    while steps.len() <= WALK_BOUND {
        fd = open_path(fd.as_raw_fd(), Path::new(".."), 0)?;
        let (parent, mnt, _) = stat(&fd)?;
        // The same inode on another mount is a bind's root, not the top.
        // trace:TASK-3793 | ai:claude
        if steps.last() == Some(&(parent, mnt)) {
            return Ok(steps);
        }
        steps.push((parent, mnt));
    }
    Err(io::Error::other("ancestor walk exceeded its bound"))
}

/// A chain the host lookup of a layer has proven. `fd` is its first directory,
/// held open so that no inode number can be reused while the chain may be.
struct HostChain {
    fd: OwnedFd,
    steps: Vec<Step>,
    reused: bool,
}

/// The host-proven chains of ONE layer, for its lookup in the process's root.
/// A directory has one parent chain in its filesystem, so where a walk there
/// meets a directory (statx device and inode) of a host chain, that chain shows
/// the parents a bind hides. On btrfs statx reports a device per subvolume,
/// not the mountinfo device: such a step is unlisted and retains.
// trace:TASK-3793 | ai:claude
#[derive(Default)]
struct Known {
    chains: Vec<HostChain>,
    /// Set for the process-side lookup, which reads `chains` and never adds one.
    process: bool,
}

impl Known {
    /// The proven chain of `fd`; a host one is kept for the process side.
    fn chain(&mut self, fd: OwnedFd, roots: Roots) -> io::Result<Chain> {
        let steps = walk(fd.try_clone()?)?;
        if self.process {
            return self.complete(&steps, roots);
        }
        let chain = prove(&steps, roots)?;
        let reused = false;
        self.chains.push(HostChain { fd, steps, reused });
        Ok(chain)
    }

    /// [`prove`], else `steps` plus the rest of the host chain that holds the
    /// first shared directory. That step and all before it must be listed on
    /// their device, with no step out of a subdirectory bind among them.
    fn complete(&mut self, steps: &[Step], roots: Roots) -> io::Result<Chain> {
        let unproven = match prove(steps, roots) {
            Err(e) => e,
            proven => return proven,
        };
        for (at, step) in steps.iter().enumerate() {
            let left_bind = at > 0 && !crossed(&steps[at - 1..=at], roots);
            if left_bind || roots(step.1, step.0 .0).is_none() {
                break;
            }
            for host in &mut self.chains {
                if let Some(same) = host.steps.iter().position(|h| h.0 == step.0) {
                    host.reused = true;
                    let rest = steps[1..].iter().chain(&host.steps[same + 1..]);
                    return Ok(Chain {
                        this: steps[0].0,
                        ancestors: rest.map(|s| s.0).collect(),
                    });
                }
            }
        }
        Err(unproven)
    }

    /// Walks every reused chain again from its held descriptor: the same
    /// directories on the same mounts, or an error (retain).
    fn confirm(&self, roots: Roots) -> io::Result<()> {
        for host in self.chains.iter().filter(|h| h.reused) {
            let again = walk(host.fd.try_clone()?)?;
            prove(&again, roots)?;
            if again != host.steps {
                return Err(io::Error::other("a reused host chain changed"));
            }
        }
        Ok(())
    }
}

/// The candidate's identity chain, resolved in our root.
pub(super) fn candidate_chain(candidate: &Path, roots: Roots) -> io::Result<Chain> {
    prove(&walk(open_path(libc::AT_FDCWD, candidate, 0)?)?, roots)
}

/// Opens `layer` with no symlink on its path, else follows the link
/// (`follow_link`); any failure there is doubt, never ENOENT, so only a plain
/// absence is absent.
fn open_layer(
    dir: libc::c_int,
    base: u64,
    layer: &Path,
    cand: &Chain,
    roots: Roots,
    known: &mut Known,
) -> io::Result<OwnedFd> {
    let strict = base | libc::RESOLVE_NO_SYMLINKS;
    match open_path(dir, layer, strict) {
        Err(e) if e.raw_os_error() == Some(libc::ELOOP) => {}
        other => return other,
    }
    follow_link(dir, strict, layer, cand, roots, known)
        .map_err(|e| io::Error::other(format!("link proof: {e}")))
}

/// Opens the parent of `layer`'s first symlink without following any, and
/// follows the rest beneath that parent, or the nearest ancestor of it the
/// link stays beneath. Each such root must be ours and outside the candidate.
fn follow_link(
    dir: libc::c_int,
    strict: u64,
    layer: &Path,
    cand: &Chain,
    roots: Roots,
    known: &mut Known,
) -> io::Result<OwnedFd> {
    let parts: Vec<Component> = layer.components().skip(1).collect();
    let prefix = |n: usize| Path::new("/").join(parts[..n].iter().collect::<PathBuf>());
    let mut depth = parts.len() - 1;
    let mut root = loop {
        match open_path(dir, &prefix(depth), strict) {
            Err(e) if e.raw_os_error() == Some(libc::ELOOP) && depth > 0 => depth -= 1,
            other => break other?,
        }
    };
    loop {
        if stat(&root)?.2 != unsafe { libc::geteuid() }
            || known.chain(root.try_clone()?, roots)?.contains(&cand.this)
        {
            return Err(io::Error::other("link root not ours or inside"));
        }
        let rest: PathBuf = parts[depth..].iter().collect();
        let beneath = libc::RESOLVE_BENEATH | libc::RESOLVE_NO_MAGICLINKS;
        #[cfg(test)] // the seam that stands in for openat2 refusing `beneath`
        if let Some(errno) = FAIL_BENEATH.get() {
            return Err(io::Error::from_raw_os_error(errno));
        }
        match open_path(root.as_raw_fd(), &rest, beneath) {
            Err(e) if e.raw_os_error() == Some(libc::EXDEV) && depth > 0 => {
                depth -= 1;
                root = open_path(dir, &prefix(depth), strict)?;
            }
            other => return other,
        }
    }
}

/// Whether `mount` must keep the candidate. `process_root` is the mounting
/// process's `/proc/<pid>/root` when its namespace is not ours; `roots` covers
/// the mount IDs of both namespaces.
pub(super) fn retains(
    mount: &MountEntry,
    candidate: &Chain,
    process_root: Option<&Path>,
    roots: Roots,
) -> bool {
    if mount.fs != b"overlay" {
        return false;
    }
    let Some(layers) = layers(&mount.options) else {
        return true;
    };
    // A backslash-spelled layer retains before any lookup: a link there at mount
    // time may since have been replaced by a real disjoint directory.
    // trace:TASK-3793 | ai:claude
    if layers.iter().any(|(_, escaped)| *escaped) {
        return true;
    }
    let root = match process_root
        .map(|r| open_path(libc::AT_FDCWD, r, 0))
        .transpose()
    {
        Ok(root) => root,
        Err(_) => return true,
    };
    layers.iter().any(|(layer, _)| {
        let (mut resolved, mut host_gone) = (false, false);
        let mut known = Known::default(); // this layer's only
        let bases = [
            Some((libc::AT_FDCWD, 0)),
            root.as_ref()
                .map(|r| (r.as_raw_fd(), libc::RESOLVE_IN_ROOT)),
        ];
        for (dir, resolve) in bases.into_iter().flatten() {
            known.process = dir != libc::AT_FDCWD;
            // Only the initial strict lookup's ENOENT is absent; a failed
            // link proof or ancestry walk retains.
            let chain = match open_layer(dir, resolve, layer, candidate, roots, &mut known) {
                Err(e) if e.raw_os_error() == Some(libc::ENOENT) => {
                    host_gone |= dir == libc::AT_FDCWD;
                    continue;
                }
                opened => opened.and_then(|fd| known.chain(fd, roots)),
            };
            match chain {
                Ok(chain) if chain.contains(&candidate.this) || candidate.contains(&chain.this) => {
                    return true;
                }
                Ok(_) => resolved = true,
                Err(_) => return true,
            }
        }
        #[cfg(test)]
        if let Some(change) = BEFORE_CONFIRM.take() {
            change();
        }
        if known.confirm(roots).is_err() {
            return true;
        }
        // trace:TASK-3793 | ai:claude
        // A host name that is gone proves nothing: a process-root match alone
        // may be a decoy, so only a host-resolved disjoint layer is eligible.
        !resolved || host_gone
    })
}

/// Proves, from fresh snapshots of every mountinfo under `proc_root`, that no
/// mounted overlay layer overlaps `candidate`; any doubt is an error (retain).
/// `skipped` are our own processes, though `/proc` may show them as root's.
// trace:TASK-3793 | ai:claude
pub(super) fn prove_disjoint(
    proc_root: &Path,
    candidate: &Path,
    skipped: &[(u32, String)],
) -> anyhow::Result<()> {
    let parse = |raw: &[u8], from: &Path| {
        let rows = super::parse_mountinfo(raw).with_context(|| from.display().to_string())?;
        let listed = rows.iter().all(|m| m.id.is_some());
        anyhow::ensure!(listed, "a mount without an ID in {}", from.display());
        Ok(rows)
    };
    let ids = |rows: &[MountEntry]| rows.iter().map(|m| m.id).collect::<BTreeSet<_>>();
    // SAFETY: geteuid has no preconditions.
    let uid = unsafe { libc::geteuid() };
    let foreign = |p: &Path| {
        std::fs::symlink_metadata(p).is_ok_and(|m| m.uid() != uid)
            && !skipped.iter().any(|(pid, _)| p.ends_with(pid.to_string()))
    };
    let own = proc_root.join("self/mountinfo");
    let raw = std::fs::read(&own).with_context(|| own.display().to_string())?;
    let ours = parse(&raw, &own)?;
    prove_rows(candidate, &ours, 0, None, &[&own])?;
    let our_ids = ids(&ours);
    // One proof per mount-ID set. Equal IDs on unequal rows (an ID recycled
    // between two reads) are proven apart.
    let mut seen = vec![ours];
    for entry in std::fs::read_dir(proc_root)? {
        let (name, process) = entry.map(|e| (e.file_name(), e.path()))?;
        if !name.as_bytes().iter().all(u8::is_ascii_digit) {
            continue;
        }
        let info = super::test_proc::mountinfo_of(&process);
        // The same processes as `check_overlay_mounts` skips: gone, without a
        // mount namespace, or another user's and unreadable.
        let bytes = match std::fs::read(&info).map_err(|e| (e.raw_os_error(), e)) {
            Err((Some(libc::ENOENT | libc::EINVAL | libc::ESRCH), _)) => continue,
            Err((Some(libc::EACCES), _)) if foreign(&process) => continue,
            read => read
                .map_err(|(_, e)| e)
                .with_context(|| format!("opening {}", info.display()))?,
        };
        let theirs = parse(&bytes, &info)?;
        if seen.contains(&theirs) {
            continue;
        }
        // A set without an overlay names no layer: its root is not needed.
        if theirs.iter().any(|m| m.fs == b"overlay") {
            let root = (ids(&theirs) != our_ids).then(|| process.join("root"));
            let mut both = parse(&raw, &own)?;
            let first = both.len();
            both.extend(parse(&bytes, &info)?);
            prove_rows(candidate, &both, first, root.as_deref(), &[&own, &info])?;
        }
        seen.push(theirs);
    }
    Ok(())
}

/// Proves `candidate` disjoint from every overlay in `rows[first..]`, with the
/// mount IDs it used unchanged in `sources` afterwards.
// trace:TASK-3793 | ai:claude
fn prove_rows(
    candidate: &Path,
    rows: &[MountEntry],
    first: usize,
    process_root: Option<&Path>,
    sources: &[&Path],
) -> anyhow::Result<()> {
    let (by, used) = (by_id(rows), RefCell::new(BTreeSet::new()));
    let roots = |id, dev| {
        used.borrow_mut().insert(id);
        by(id, dev)
    };
    let from = sources.last().map(|s| s.display().to_string());
    let from = from.unwrap_or_default();
    let chain = candidate_chain(candidate, &roots).context("its own path is unproven")?;
    for mount in &rows[first..] {
        anyhow::ensure!(
            !retains(mount, &chain, process_root, &roots),
            "the overlay at {:?} in {from} overlaps it or cannot be checked",
            mount.mountpoint
        );
    }
    #[cfg(test)]
    if let Some(change) = BEFORE_REREAD.take() {
        change();
    }
    let used = used.into_inner();
    anyhow::ensure!(
        !used.is_empty() && unchanged(&used, rows, sources),
        "the mounts in {from} changed during the check"
    );
    Ok(())
}

#[cfg(test)] // the seam that changes a mountinfo between a proof and its re-read
thread_local!(pub(super) static BEFORE_REREAD: RefCell<Option<Box<dyn FnOnce()>>> = const { RefCell::new(None) });

#[cfg(test)] // the seam that changes a layer between its two host walks
thread_local!(static BEFORE_CONFIRM: RefCell<Option<Box<dyn FnOnce()>>> = const { RefCell::new(None) });

/// Mountinfo rows, each with root `/`, for the mounts on the way to `path`.
#[cfg(test)]
pub(super) fn fixture_rows(path: &Path) -> String {
    let (mut rows, mut last) = (String::new(), None);
    for dir in path.ancestors().collect::<Vec<_>>().into_iter().rev() {
        let (Ident(dev, _), id, _) = stat(&open_path(libc::AT_FDCWD, dir, 0).unwrap()).unwrap();
        if last.replace(id) != Some(id) {
            let (major, minor, at) = (libc::major(dev), libc::minor(dev), dir.display());
            rows += &format!("{id} 1 {major}:{minor} / {at} rw - ext4 disk rw\n");
        }
    }
    rows
}

#[cfg(test)]
mod tests {
    use super::{super::test_proc, *};

    const ANY: Roots = &|_, _| Some(true);

    fn overlay(options: &str) -> MountEntry {
        let line = format!("1 2 0:1 / /m rw - overlay none {options}");
        super::super::parse_mountinfo(line.as_bytes())
            .unwrap()
            .remove(0)
    }

    /// A path as mountinfo shows a legacy `lowerdir=` entry: overlay escapes,
    /// then mountinfo's octal escape of the backslash.
    fn kernel(path: &Path) -> String {
        let s = path.display().to_string().replace('\\', "\\\\");
        s.replace(':', "\\:").replace('\\', "\\134")
    }

    #[test]
    fn layers_decode_mountinfo_escapes_before_the_overlay_grammar() {
        let legacy = b"rw,lowerdir=/a\\134:b:/c\\134\\134d::/e::/f";
        let want = ["/a:b", "/c\\d", "/e", "/f"].map(|p| (PathBuf::from(p), true));
        assert_eq!(layers(legacy).unwrap(), want, "GRAMMAR: legacy escapes");
        let additive = b"lowerdir+=/a\\134:b,upperdir=/u:v,workdir=/w,datadir+=/d\\040e";
        let mut want = ["/a\\:b", "/u:v", "/w", "/d e"].map(|p| (PathBuf::from(p), false));
        want[0].1 = true; // a backslash-bearing additive value is flagged
        assert_eq!(layers(additive).unwrap(), want, "GRAMMAR: additive literal");
        let bad = "lowerdir= lowerdir=:/x lowerdir=/x: lowerdir=/x:::/y lowerdir=/x::/d:/r \
            lowerdir=/x\\777 datadir+=/x\\9 upperdir=/x\\13 lowerdir+=/x\\ \
            lowerdir=/x\\134 lowerdir=/a\\072b lowerdir=rel upperdir= upperdir=rel rw,xino=off \
            upperdir=/u\\134v workdir=/w\\134 lowerdir,upperdir=/tmp/other,workdir=/tmp/work \
            upperdir,lowerdir=/x workdir,lowerdir=/x lowerdir+,lowerdir=/x datadir+,lowerdir=/x";
        for bad in bad.split_whitespace() {
            assert!(layers(bad.as_bytes()).is_none(), "GRAMMAR: {bad} accepted");
        }
    }

    #[test]
    fn retains_layers_that_overlap_the_candidate_by_identity() {
        let tmp = tempfile::tempdir().unwrap();
        let (p, ns) = (tmp.path().display(), tmp.path().join("ns"));
        let (t, cand) = (tmp.path(), ns.join("lane-overlay/id"));
        for dir in
            "ns/lane-overlay/id/lower/x:y\\z other other777 a:b\\c ns/elsewhere st/9/diff st/l"
                .split(' ')
        {
            std::fs::create_dir_all(t.join(dir)).unwrap();
        }
        let pr = t.join("pr"); // a process root holding disjoint `dang` and `id/lower`
        let cpr = cand.join("pr"); // a process root inside the candidate holding `other`
        let rel = t.strip_prefix("/").unwrap();
        let lit = ["ns/lane-overlay/i\\d/lower", "ns/lane-overlay/id/sub"];
        for dir in lit.map(|d| t.join(d)).into_iter().chain([
            pr.join(rel).join("dang"),
            pr.join(rel).join("vanished"),
            pr.join(rel).join("ns/lane-overlay/id/lower"),
            cpr.join(rel).join("other"),
        ]) {
            std::fs::create_dir_all(dir).unwrap();
        }
        use std::os::unix::fs::symlink as link;
        link(cand.join("lower"), t.join("live")).unwrap(); // absolute, into it
        link(t.join("other"), t.join("esc")).unwrap(); // absolute, disjoint
        link("lane-overlay/id/lower", ns.join("in")).unwrap(); // relative, into it
        link("../9/diff", t.join("st/l/ID")).unwrap(); // rootless podman's short link
        link("nowhere", t.join("dang")).unwrap(); // dangling on the host
        link("../../../../other", cand.join("sub/up")).unwrap(); // proof root inside, disjoint end
        link("other", t.join("s:l")).unwrap(); // reached only through an escape
        link("other", t.join("l\\ink")).unwrap(); // a backslash-spelled additive link
        link(cand.join("lower"), t.join("r\\ep")).unwrap(); // REPLACED below by a real dir
        std::fs::remove_file(t.join("r\\ep")).unwrap();
        std::fs::create_dir(t.join("r\\ep")).unwrap();
        // trace:TASK-3793 | ai:claude
        // OCTAL COLON: the one layer `c:<t>/k` leads into the candidate, while
        // `c` and `k` (its colon-split misreading) are disjoint.
        for dir in [t.join("c"), t.join("k"), t.join("c:").join(rel)] {
            std::fs::create_dir_all(dir).unwrap();
        }
        link(cand.join("lower"), t.join("c:").join(rel).join("k")).unwrap();
        let chain = candidate_chain(&cand, ANY).unwrap();
        let inside = kernel(&cand.join("lower/x:y\\z"));
        let apart = kernel(&t.join("a:b\\c"));
        let lo = format!("{p}/ns/lane-overlay");
        let wrong = [
            (format!("lowerdir={p}/live"), None, true),
            (format!("lowerdir={p}/esc"), None, true), // SYMLINK: escaping link followed
            (format!("lowerdir={p}/ns/in"), None, true),
            (format!("lowerdir={p}/st/l/ID"), None, false), // SYMLINK: podman link
            (format!("lowerdir={inside}"), None, true),     // escaped colon and backslash
            (format!("lowerdir={apart}"), None, true),      // BACKSLASH: direct, disjoint
            (format!("lowerdir+={p}/a:b\\134c"), None, true), // BACKSLASH: direct, disjoint
            (format!("lowerdir+={p}/r\\134ep"), None, true), // REPLACED: link now a dir
            (format!("datadir+={p}/r\\134ep"), None, true),
            (format!("lowerdir+={p}/other"), None, false), // backslash-free control
            // ADDITIVE: a backslash-spelled link is unprovable, though it now
            // names the disjoint `other`.
            (format!("lowerdir+={p}/l\\134ink"), None, true),
            (format!("datadir+={p}/l\\134ink"), None, true),
            // MALFORMED: a bare `\7` is no mountinfo escape; `other777` exists.
            (format!("lowerdir={p}/other\\777"), None, true),
            (format!("lowerdir={p}/other\\06777"), None, false), // \067 = 7 control
            (format!("lowerdir={p}/c\\072{p}/k"), None, true),   // OCTAL COLON: one layer
            // The kernel unescapes these to the candidate's `id/lower`; the
            // literal `i\d/lower` is disjoint.
            (format!("upperdir={lo}/i\\134d/lower"), None, true),
            (format!("workdir={lo}/i\\134d/lower"), None, true),
            (format!("upperdir={p}/other"), None, false), // disjoint control
            (format!("lowerdir={}", kernel(&t.join("s:l"))), None, true), // escape + link
            (format!("lowerdir={p}/dang"), Some(&pr), true), // failed proof, not absent
            (format!("lowerdir={lo}/id/sub/up"), None, true), // GUARD: proof root inside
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
            ("workdir=/elsewhere".into(), Some(&ns), true), // only in the process root
            (format!("lowerdir={p}/vanished"), Some(&pr), true), // HOST GONE: decoy in root
            (format!("workdir={p}/other"), Some(&t.join("no-root")), true),
            // DUAL: both roots resolve; one copy overlaps, the other is disjoint.
            (format!("workdir={p}/other"), Some(&cpr), true), // host disjoint first
            (format!("workdir={lo}/id/lower"), Some(&pr), true), // process root disjoint
        ]
        .into_iter()
        .filter_map(|(opts, root, keep)| {
            let root = root.map(PathBuf::as_path);
            // Every try must retain; a rename or mount anywhere on the host can
            // fail one `..` lookup with EAGAIN, which retains an eligible row.
            let got = (0..9).all(|_| retains(&overlay(&opts), &chain, root, ANY));
            (got != keep).then(|| format!("{opts} in {root:?}: got {got}"))
        })
        .collect::<Vec<_>>();
        assert!(wrong.is_empty(), "WRONG ROWS: {wrong:#?}");
        for errno in [libc::ENOSYS, libc::EPERM] {
            FAIL_BENEATH.set(Some(errno));
            let opts = overlay(&format!("lowerdir={p}/st/l/ID"));
            let got = retains(&opts, &chain, None, ANY);
            FAIL_BENEATH.set(None);
            assert!(got, "SYMLINK: forced openat2 errno {errno} judged eligible");
        }
        // GUARD: owner alone decides a foreign-owned `/` whose relative link
        // names a readable disjoint dir.
        let me = unsafe { libc::geteuid() };
        let foreign = ["/lib", "/bin", "/sbin"].into_iter().find(|l| {
            std::fs::read_link(l).is_ok_and(|t| t.is_relative()) && Path::new(l).is_dir()
        });
        match foreign.filter(|_| std::fs::metadata("/").is_ok_and(|m| m.uid() != me)) {
            Some(l) => assert!(
                retains(&overlay(&format!("lowerdir={l}")), &chain, None, ANY),
                "GUARD: {l}"
            ),
            None => eprintln!("GUARD: no foreign-owned `/` with a relative link; row skipped"),
        }
    }

    // trace:TASK-3793 | ai:claude
    #[test]
    fn bind_roots_leaving_a_subdirectory_bind_or_unknown_mount_is_unproven() {
        let info = b"10 1 8:1 / / rw - ext4 /dev/sda1 rw\n\
            20 10 8:1 /home/sub /m rw - ext4 /dev/sda1 rw\n30 10 0:5 / /t rw - tmpfs t rw";
        let mounts = super::super::parse_mountinfo(info).unwrap();
        let roots = by_id(&mounts);
        let (sda, tmp) = (libc::makedev(8, 1), libc::makedev(0, 5));
        let (a, b, c) = (Ident(tmp, 3), Ident(sda, 2), Ident(sda, 1));
        let chain = prove(&[(a, 30), (b, 10), (c, 10)], &roots).unwrap();
        assert_eq!((chain.this, chain.ancestors), (a, vec![b, c]));
        let (x, wrong) = (Ident(sda, 3), Ident(libc::makedev(8, 2), 2));
        for (steps, why) in [
            (vec![(x, 20), (b, 10)], "BIND: left a subdirectory bind"),
            (vec![(a, 40), (b, 10)], "BIND: left an unknown mount"),
            (vec![], "CHAIN: empty chain"),
            (vec![(x, 20), (b, 20)], "TERMINAL: last root /home/sub"),
            (vec![(x, 10), (b, 40)], "TERMINAL: last ID unlisted"),
            (vec![(a, 30), (wrong, 10), (c, 10)], "DEVICE: 8:2 on 8:1"),
            (vec![(b, 30), (c, 10)], "DEVICE: 8:1 on row 0:5"),
        ] {
            assert!(prove(&steps, &roots).is_err(), "{why}");
        }
        for row in ["8:2 /", "8:1 /sub"] {
            let row = format!("\n10 1 {row} / rw - ext4 /dev/sda1 rw");
            let twice = [&info[..], row.as_bytes()].concat();
            let twice = super::super::parse_mountinfo(&twice).unwrap();
            assert_eq!(by_id(&twice)(10, sda), None, "AGREE: second row {row}");
        }
    }

    // trace:TASK-3793 | ai:claude
    #[test]
    fn bind_roots_host_chain_completes_only_the_same_listed_directory() {
        let info = b"10 1 8:1 / / rw - ext4 /dev/sda1 rw\n\
            20 10 8:1 /s /s rw - ext4 /dev/sda1 rw\n30 10 0:5 / /t rw - tmpfs t rw";
        let mounts = super::super::parse_mountinfo(info).unwrap();
        let roots = by_id(&mounts);
        let (sda, tmp) = (libc::makedev(8, 1), libc::makedev(0, 5));
        let [r, p, s, l, x] = [2, 3, 4, 5, 6].map(|ino| Ident(sda, ino));
        let known = |steps: &[Step]| Known {
            chains: vec![HostChain {
                fd: open_path(libc::AT_FDCWD, Path::new("/"), 0).unwrap(),
                steps: steps.to_vec(),
                reused: false,
            }],
            process: true,
        };
        let host = [(l, 10), (s, 10), (p, 10), (r, 10)];
        let bound = [(l, 20), (s, 20), (p, 10), (r, 10)];
        let beside = [(x, 20), (s, 20), (p, 10), (r, 10)];
        for (steps, this, rest) in [
            (bound, l, vec![s, p, r, s, p, r]),
            (beside, x, vec![s, p, r, p, r]),
        ] {
            let mut known = known(&host);
            let chain = known.complete(&steps, &roots).expect("KNOWN: control");
            assert_eq!((chain.this, chain.ancestors), (this, rest));
            assert!(known.chains[0].reused, "KNOWN: no second walk due");
        }
        let elsewhere = host.map(|(id, _)| (Ident(tmp, id.1), 30));
        let second = [(x, 10), (p, 10), (r, 10)];
        let up = [(s, 20), (p, 10), (r, 10)];
        let after = |first: Step| [&[first], &up[..]].concat();
        for (host, steps, why) in [
            (&elsewhere[..], bound.to_vec(), "DEVICE: same inodes on 0:5"),
            (&host, after((l, 40)), "MATCH: on an unlisted mount"),
            (&host, after((l, 30)), "MATCH: on a mount of 0:5"),
            (&host, after((x, 40)), "BEFORE: an unlisted step"),
            (
                &host,
                vec![(x, 20), (s, 10), (r, 10)],
                "BEFORE: left a bind",
            ),
            (
                &second,
                bound.to_vec(),
                "LAYER: layer 1 with layer 2's chain",
            ),
        ] {
            let got = known(host).complete(&steps, &roots);
            assert!(got.is_err(), "{why}: {got:?}");
        }
    }

    // trace:TASK-3793 | ai:claude
    #[test]
    fn bind_roots_reused_host_chain_must_walk_the_same_again() {
        let tmp = tempfile::tempdir().unwrap();
        let [a, b] = ["a/x", "b/x"].map(|d| {
            std::fs::create_dir_all(tmp.path().join(d)).unwrap();
            open_path(libc::AT_FDCWD, &tmp.path().join(d), 0).unwrap()
        });
        let mut known = Known::default();
        known.chain(a, ANY).unwrap();
        known.chains[0].reused = true;
        known.confirm(ANY).expect("AGAIN: control");
        known.chains[0].steps[1].1 ^= 1;
        let got = known.confirm(ANY);
        assert!(got.is_err(), "AGAIN: same directories on another mount");
        known.chains[0].steps[1].1 ^= 1;
        known.chains[0].steps[1].0 = walk(b).unwrap()[1].0;
        assert!(known.confirm(ANY).is_err(), "AGAIN: another parent");
    }

    // trace:TASK-3793 | ai:claude
    #[test]
    fn bind_roots_reread_snapshot_must_keep_every_used_row() {
        let tmp = tempfile::tempdir().unwrap();
        let rows = "10 1 8:1 / / rw - ext4 /dev/sda1 rw\n30 10 0:5 / /t rw - tmpfs t rw\n";
        let write = |name: &str, text: &str| {
            std::fs::write(tmp.path().join(name), text).unwrap();
            tmp.path().join(name)
        };
        let before = super::super::parse_mountinfo(rows.as_bytes()).unwrap();
        let same = write("same", rows);
        let used = BTreeSet::from([10, 30]);
        assert!(unchanged(&used, &before, &[&same]), "RECYCLE: same rows");
        let dev = write("dev", &rows.replace("0:5", "0:6"));
        let (gone, absent) = (
            write("gone", &rows[..rows.find("30 ").unwrap()]),
            same.join("x"),
        );
        for (source, used, why) in [
            (&dev, &used, "row 30 changed device"),
            (&gone, &used, "ID 30 missing"),
            (&absent, &used, "unreadable re-read"),
            (&same, &BTreeSet::from([10, 40]), "ID 40 never listed"),
        ] {
            let kept = unchanged(used, &before, &[&same, source]);
            assert!(!kept, "RECYCLE: {why}");
        }
    }

    // trace:TASK-3793 | ai:claude
    #[test]
    fn bind_roots_statx_without_a_mount_id_retains() {
        let tmp = tempfile::tempdir().unwrap();
        let (cand, x) = (tmp.path().join("c"), tmp.path().join("x"));
        [&cand, &x].map(|d| std::fs::create_dir(d).unwrap());
        let chain = candidate_chain(&cand, ANY).unwrap();
        let opts = overlay(&format!("upperdir={}", x.display()));
        assert!(!retains(&opts, &chain, None, ANY), "STATX: control kept");
        NO_MNT_ID.set(true);
        let refused = candidate_chain(&cand, ANY);
        let kept = retains(&opts, &chain, None, ANY);
        NO_MNT_ID.set(false);
        assert!(refused.is_err(), "STATX: chain {refused:?}");
        assert!(kept, "STATX: layer judged without a mount ID");
    }

    // trace:TASK-3793 | ai:claude
    #[test]
    fn prove_disjoint_retains_on_an_unreadable_or_changed_foreign_mountinfo() {
        use std::os::unix::fs::{symlink, PermissionsExt};
        let tmp = tempfile::tempdir().unwrap();
        let (cand, x) = (tmp.path().join("c"), tmp.path().join("x"));
        [&cand, &x].map(|d| std::fs::create_dir(d).unwrap());
        let host = fixture_rows(&cand);
        let _view = test_proc::mountinfo(&host);
        let (proc, info) = (test_proc::root(), test_proc::root().join("78.mountinfo"));
        std::fs::create_dir(proc.join("78")).unwrap();
        symlink("/", proc.join("78/root")).unwrap();
        let layer = format!("lowerdir={}", x.display());
        let rows = format!("{host}900001 1 0:999 / /m rw - overlay none {layer}\n");
        std::fs::write(&info, &rows).unwrap();
        let proof =
            || prove_disjoint(&proc, &cand, &[(78, "x".into())]).map_err(|e| format!("{e:#}"));
        assert_eq!(proof(), Ok(()), "REREAD: unchanged control");
        // Only the second re-read follows the proof over 78's rows.
        let (changed, at) = (rows.replace(" rw\n", " ro\n"), info.clone());
        let change = move || std::fs::write(at, changed).unwrap();
        let arm = move || BEFORE_REREAD.set(Some(Box::new(change)));
        BEFORE_REREAD.set(Some(Box::new(arm)));
        let why = proof().expect_err("REREAD: a changed foreign mountinfo was accepted");
        assert!(why.contains("78.mountinfo changed during"), "REREAD: {why}");
        std::fs::set_permissions(&info, PermissionsExt::from_mode(0)).unwrap();
        if std::fs::read(&info).is_ok() {
            return println!("SKIPPED unreadable mountinfo: mode 000 is readable here (root)");
        }
        let why = proof().expect_err("UNREADABLE: accepted");
        assert!(why.contains("opening"), "UNREADABLE: {why}");
    }

    #[test]
    fn bind_roots_retain_through_a_real_bind() {
        use std::process::Command;
        let tmp = tempfile::tempdir().unwrap(); // outlives the fixture's chroot
        let env = format!("TMPDIR={}", tmp.path().display());
        let unshare = |a: &[&str]| Command::new("unshare").args(a).output();
        let probe = unshare(&["-Urm", "true"]);
        if !probe.as_ref().is_ok_and(|o| o.status.success()) {
            println!("SKIPPED bind fixture: no user+mount namespace here: {probe:?}");
            return;
        }
        let exe = crate::test_exec::current_test_runner();
        let exe = exe.to_string_lossy();
        let test = "worktree_lifecycle_gc::layers::tests::bind_fixture";
        let out = unshare(&["-Urm", "env", &env, &exe, "--exact", test, "--ignored"]).unwrap();
        let text = String::from_utf8_lossy(&out.stdout) + String::from_utf8_lossy(&out.stderr);
        let ok = out.status.success() && text.contains("1 passed");
        assert!(ok, "BIND: {text}");
        println!("RAN bind fixture in a user+mount namespace: {text}");
    }

    #[cfg(target_os = "linux")] // the module is Linux-only; the portability scan reads this
    #[test]
    #[ignore = "run by bind_roots_retain_through_a_real_bind inside unshare -Urm"]
    fn bind_fixture() {
        let uid_map = std::fs::read_to_string("/proc/self/uid_map").unwrap();
        assert!(!uid_map.contains("4294967295"), "not in a user namespace");
        let tmp = tempfile::tempdir().unwrap();
        let t = tmp.path();
        for dir in ["src/sub/x", "src/x", "src/m", "m", "fs"] {
            std::fs::create_dir_all(t.join(dir)).unwrap();
        }
        let c = |p: &str| CString::new(t.join(p).into_os_string().into_vec()).unwrap();
        let mount = |src: &str, dst: &str, fs: Option<&std::ffi::CStr>, flags| {
            let (src, dst, none) = (c(src), c(dst), std::ptr::null());
            let fs = fs.map_or(none, |f| f.as_ptr());
            let rc = unsafe { libc::mount(src.as_ptr(), dst.as_ptr(), fs, flags, none.cast()) };
            assert_eq!(rc, 0, "mount {dst:?}: {}", io::Error::last_os_error());
        };
        mount("src/sub", "m", None, libc::MS_BIND);
        // trace:TASK-3793 | ai:claude
        // SELF-BIND: `src` onto its own child `src/m`, and a whole tmpfs `fs`
        // onto `fs/m`; `..` out of either bind root lands on the same inode.
        mount("src", "src/m", None, libc::MS_BIND);
        mount("fs", "fs", Some(c"tmpfs"), 0);
        ["fs/x", "fs/m"].map(|d| std::fs::create_dir(t.join(d)).unwrap());
        mount("fs", "fs/m", None, libc::MS_BIND);
        // STORE: `pr` stands in for a process root with `store` bound at its own
        // name. There `named` is inside the candidate, `alias` is layer 9, `w`
        // is all of `t`, and `k/sub` is bound from the process side itself.
        let pr = format!("pr{}", t.display());
        for dir in "9/diff l c/in big/c mv/diff".split(' ') {
            std::fs::create_dir_all(t.join("store").join(dir)).unwrap();
            std::fs::create_dir_all(t.join("w/store").join(dir)).unwrap();
        }
        for dir in ["store", "named", "alias", "w", "k/sub/y", "y"] {
            std::fs::create_dir_all(t.join(dir)).unwrap();
            std::fs::create_dir_all(t.join(&pr).join(dir)).unwrap();
        }
        let link = |to, at: &Path| std::os::unix::fs::symlink(to, at).unwrap();
        link("../9/diff", &t.join("store/l/X"));
        [t.join("k/X"), t.join(&pr).join("k/X")].map(|at| link("sub/y", &at));
        for (src, dst) in [
            ("store", "store"),
            ("store/c/in", "named"),
            ("store/9/diff", "alias"),
            ("", "w"),
            (&pr, "k/sub"),
        ] {
            mount(src, &format!("{pr}/{dst}"), None, libc::MS_BIND);
        }
        let mounts = std::fs::read("/proc/self/mountinfo").unwrap();
        let mounts = super::super::parse_mountinfo(&mounts).unwrap();
        let (by, used) = (by_id(&mounts), RefCell::new(BTreeSet::new()));
        let roots = |id, dev| {
            used.borrow_mut().insert(id); // what `unchanged` re-checks
            by(id, dev)
        };
        // Through the bind the `..` walk skips src, so m/x would look disjoint.
        let through = candidate_chain(&t.join("m/x"), &roots);
        assert!(through.is_err(), "BIND: candidate chain {through:?}");
        let chain = candidate_chain(&t.join("src"), &roots).expect("CHAIN: src unproven");
        let kept = |layer: &str, chain: &Chain| {
            let opts = format!("upperdir={}", t.join(layer).display());
            retains(&overlay(&opts), chain, None, &roots)
        };
        assert!(kept("m/x", &chain), "BIND: layer judged disjoint");
        let self_bind = candidate_chain(&t.join("src/m/x"), &roots);
        assert!(self_bind.is_err(), "SELF-BIND: chain {self_bind:?}");
        assert!(kept("src/m/x", &chain), "SELF-BIND: layer judged disjoint");
        // The tmpfs bind has root `/`, so only the full step keeps `t` in its chain.
        let top = candidate_chain(t, &roots).expect("CHAIN: t unproven");
        assert!(kept("fs/m/x", &top), "SELF-BIND: whole-fs layer disjoint");
        // trace:TASK-3793 | ai:claude
        let stored = |cand: &str, names: &str| {
            let cand = candidate_chain(&t.join(cand), &roots).expect("STORE: candidate");
            let names = names.split(':').map(|n| t.join(n).display().to_string());
            let opts = format!("lowerdir={}", names.collect::<Vec<_>>().join(":"));
            (0..9).all(|_| retains(&overlay(&opts), &cand, Some(&t.join("pr")), &roots))
        };
        for (cand, names, keep) in [
            ("store/c", "store/9/diff", false),
            ("store/c", "store/l/X", false),
            ("store/c", "w/store/9/diff", false), // matches above the layer, at `t`
            ("store/c", "store/mv/diff", false),  // control of the move below
            ("store/c", "store/c/in", true),
            ("store/big/c", "store/big", true),
            ("store/c", "named", true),
            ("store/c", "w/store/c/in", true), // only the completed chain overlaps
            ("store/c", "store/9/diff:alias", true), // layer 1's chain, layer 2's bind
            ("store/c", "k/X", true),          // only a process-side chain matches
        ] {
            assert_eq!(stored(cand, names), keep, "STORE: {names} for {cand}");
        }
        let (from, to) = (t.join("store/mv/diff"), t.join("store/c/diff"));
        let change = move || std::fs::rename(from, to).unwrap();
        BEFORE_CONFIRM.set(Some(Box::new(change)));
        assert!(stored("store/c", "store/mv/diff"), "STORE: moved, eligible");
        let info = Path::new("/proc/self/mountinfo");
        let same = unchanged(&used.borrow(), &mounts, &[info]);
        assert!(same, "RECYCLE: rows moved");
        // OWN: /proc may show a process of ours as root's. Entry 78 is a bound
        // file of the host's root (unmapped here), its mountinfo a write-only one.
        // trace:TASK-3793 | ai:claude
        let _view = test_proc::mountinfo(&fixture_rows(&t.join("src")));
        let (proc, info) = (test_proc::root(), test_proc::root().join("78.mountinfo"));
        let entry = proc.join("78");
        std::fs::write(&entry, "").unwrap();
        mount("/etc/passwd", entry.to_str().unwrap(), None, libc::MS_BIND);
        std::os::unix::fs::symlink("/proc/sysrq-trigger", &info).unwrap();
        let owner = std::fs::symlink_metadata(&entry).unwrap().uid();
        let read = std::fs::read(&info).map_err(|e| e.raw_os_error());
        let honest = owner != 0 && read == Err(Some(libc::EACCES));
        if honest {
            let prove = |skipped: &[_]| prove_disjoint(&proc, &t.join("src"), skipped);
            prove(&[]).expect("OWN: another user's process retained");
            prove(&[(78, "x".into())]).expect_err("OWN: a process of ours was passed over");
        }
        // Past the test harness's capture, so the parent prints it.
        let _ = std::fs::write("/dev/stderr", format!("OWN row ran: {honest}\n"));
        // TERMINAL: a root that is the bind of `src/sub`; `..` stops inside it.
        let (root, slash) = (c("m"), c"/");
        let rc = unsafe { (libc::chroot(root.as_ptr()), libc::chdir(slash.as_ptr())) };
        assert_eq!(rc, (0, 0), "chroot: {}", io::Error::last_os_error());
        let kept = retains(&overlay("upperdir=/x"), &chain, None, &roots);
        assert!(kept, "TERMINAL: layer judged disjoint");
    }
}
