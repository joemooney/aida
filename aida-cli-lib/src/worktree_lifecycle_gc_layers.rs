//! Overlay layer membership by (dev, ino): a layer inside the candidate, or the
//! candidate inside a layer, keeps it. Layers resolve in our root and in the
//! mounter's root (rootless mounters report pre-`pivot_root` paths). Doubt retains:
//! a malformed option, any backslash-spelled layer, or a failed symlink proof.
// trace:TASK-3793 | ai:claude
use super::MountEntry;
use std::ffi::{CString, OsString};
use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::ffi::{OsStrExt, OsStringExt};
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

/// `(identity, owner)` of an open file.
fn ident(fd: &OwnedFd) -> io::Result<(Ident, u32)> {
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    if unsafe { libc::fstat(fd.as_raw_fd(), &mut st) } != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok((Ident(st.st_dev, st.st_ino), st.st_uid))
}

#[cfg(test)]
thread_local!(static FAIL_BENEATH: std::cell::Cell<Option<i32>> = const { std::cell::Cell::new(None) });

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

/// The identities from `fd` up to its root.
fn ancestry(mut fd: OwnedFd) -> io::Result<Chain> {
    let mut chain = vec![ident(&fd)?.0];
    while chain.len() <= WALK_BOUND {
        fd = open_path(fd.as_raw_fd(), Path::new(".."), 0)?;
        let parent = ident(&fd)?.0;
        if Some(&parent) == chain.last() {
            let ancestors = chain.split_off(1);
            return Ok(Chain {
                this: chain[0],
                ancestors,
            });
        }
        chain.push(parent);
    }
    Err(io::Error::other("ancestor walk exceeded its bound"))
}

/// The candidate's identity chain, resolved in our root.
pub(super) fn candidate_chain(candidate: &Path) -> io::Result<Chain> {
    ancestry(open_path(libc::AT_FDCWD, candidate, 0)?)
}

/// Opens `layer` with no symlink on its path, else follows the link
/// (`follow_link`); any failure there is doubt, never ENOENT, so only a plain
/// absence is absent.
fn open_layer(dir: libc::c_int, base: u64, layer: &Path, cand: &Chain) -> io::Result<OwnedFd> {
    let strict = base | libc::RESOLVE_NO_SYMLINKS;
    match open_path(dir, layer, strict) {
        Err(e) if e.raw_os_error() == Some(libc::ELOOP) => {}
        other => return other,
    }
    follow_link(dir, strict, layer, cand).map_err(|e| io::Error::other(format!("link proof: {e}")))
}

/// Opens the parent of `layer`'s first symlink without following any, and
/// follows the rest beneath that parent, or the nearest ancestor of it the
/// link stays beneath. Each such root must be ours and outside the candidate.
fn follow_link(dir: libc::c_int, strict: u64, layer: &Path, cand: &Chain) -> io::Result<OwnedFd> {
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
        if ident(&root)?.1 != unsafe { libc::geteuid() }
            || ancestry(root.try_clone()?)?.contains(&cand.this)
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
/// process's `/proc/<pid>/root` when its namespace is not ours.
pub(super) fn retains(mount: &MountEntry, candidate: &Chain, process_root: Option<&Path>) -> bool {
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
        let roots = [
            Some((libc::AT_FDCWD, 0)),
            root.as_ref()
                .map(|r| (r.as_raw_fd(), libc::RESOLVE_IN_ROOT)),
        ];
        for (dir, resolve) in roots.into_iter().flatten() {
            // Only the initial strict lookup's ENOENT is absent; a failed
            // link proof or ancestry walk retains.
            let chain = match open_layer(dir, resolve, layer, candidate) {
                Err(e) if e.raw_os_error() == Some(libc::ENOENT) => {
                    host_gone |= dir == libc::AT_FDCWD;
                    continue;
                }
                opened => opened.and_then(ancestry),
            };
            match chain {
                Ok(chain) if chain.contains(&candidate.this) || candidate.contains(&chain.this) => {
                    return true;
                }
                Ok(_) => resolved = true,
                Err(_) => return true,
            }
        }
        // trace:TASK-3793 | ai:claude
        // A host name that is gone proves nothing: a process-root match alone
        // may be a decoy, so only a host-resolved disjoint layer is eligible.
        !resolved || host_gone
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
        let chain = candidate_chain(&cand).unwrap();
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
            let got = retains(&overlay(&opts), &chain, root);
            (got != keep).then(|| format!("{opts} in {root:?}: got {got}"))
        })
        .collect::<Vec<_>>();
        assert!(wrong.is_empty(), "WRONG ROWS: {wrong:#?}");
        for errno in [libc::ENOSYS, libc::EPERM] {
            FAIL_BENEATH.set(Some(errno));
            let got = retains(&overlay(&format!("lowerdir={p}/st/l/ID")), &chain, None);
            FAIL_BENEATH.set(None);
            assert!(got, "SYMLINK: forced openat2 errno {errno} judged eligible");
        }
        // GUARD: owner alone decides a foreign-owned `/` whose relative link
        // names a readable disjoint dir.
        use std::os::unix::fs::MetadataExt;
        let me = unsafe { libc::geteuid() };
        let foreign = ["/lib", "/bin", "/sbin"].into_iter().find(|l| {
            std::fs::read_link(l).is_ok_and(|t| t.is_relative()) && Path::new(l).is_dir()
        });
        match foreign.filter(|_| std::fs::metadata("/").is_ok_and(|m| m.uid() != me)) {
            Some(l) => assert!(
                retains(&overlay(&format!("lowerdir={l}")), &chain, None),
                "GUARD: {l}"
            ),
            None => eprintln!("GUARD: no foreign-owned `/` with a relative link; row skipped"),
        }
    }
}
