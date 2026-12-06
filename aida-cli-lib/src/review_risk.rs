//! Versioned, advisory-only review risk. No gate consumes this assessment.
// trace:STORY-2698 | ai:codex
use std::{fs::symlink_metadata as lstat, path::Path, process::Command, time::Instant};

const CLASSIFIER_VERSION: u32 = 1;
const LARGE_DIFF_LINES: u64 = 500;
const LARGE_DIFF_FILES: usize = 20;
const WALK_ENTRY_LIMIT: usize = 200_000;

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub(crate) enum Tier {
    Fasttrack,
    Standard,
    Strict,
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(crate) struct RiskAssessment {
    pub classifier_version: u32,
    pub advisory_only: bool,
    pub repository: String,
    pub base: Option<String>,
    pub head: Option<String>,
    pub tier: Tier,
    pub reasons: Vec<String>,
}

// trace:TASK-3874 | ai:codex
// The checkout plus the fingerprint of what the allowlist walk admitted. Reads are
// bracketed: `unchanged` re-walks after the Git children and must match exactly.
pub(crate) struct LocalRepo(std::path::PathBuf, [u8; 32]);

impl LocalRepo {
    pub(crate) fn probe(root: &Path) -> Option<Self> {
        let root = root.canonicalize().ok()?;
        let git_dir = root.join(".git");
        // Git and common directory are this checkout's own `.git` (no gitfile, symlink or
        // commondir), and every child pins GIT_DIR/GIT_COMMON_DIR to it: fail closed otherwise.
        if aida_core::git_ops::refused_seat_clone(&root).is_some()
            || aida_core::git_ops::is_store_tree(&root)
            || !lstat(&git_dir).ok()?.is_dir()
            || !lstat(git_dir.join("config")).ok()?.is_file()
            || !absent(&git_dir.join("commondir"))
            || !lstat(git_dir.join("objects")).ok()?.is_dir()
        {
            return None;
        }
        let repo = Self(root, fingerprint(git_dir)?);
        // Includes are never followed: any include.* or includeIf.* key refuses the checkout.
        let keys = risk_git_output(
            &repo,
            &["config", "--no-includes", "--null", "--name-only", "--list"],
        )?;
        let refused = keys.split(|&b| b == 0).any(|key| {
            let key = key.to_ascii_lowercase();
            key.starts_with(b"include.")
                || key.starts_with(b"includeif.")
                || key == b"extensions.partialclone"
                || (key.starts_with(b"remote.")
                    && (key.ends_with(b".promisor") || key.ends_with(b".partialclonefilter")))
        });
        (!refused).then_some(repo)
    }

    pub(crate) fn patch_identity(
        &self,
        head: &str,
    ) -> (Option<String>, Option<String>, Option<String>) {
        let name = self.read_line(&["symbolic-ref", "--no-recurse", "refs/remotes/origin/HEAD"]);
        let Some(base) = name
            .as_deref()
            .and_then(|name| name.strip_prefix("refs/remotes/origin/"))
        else {
            return (None, None, None);
        };
        let tip = self.read_line(&[
            "rev-parse",
            "--verify",
            &format!("refs/remotes/origin/{base}^{{commit}}"),
        ]);
        let patch = tip.as_deref().and_then(|tip| {
            let from = self.merge_base(tip, head)?;
            crate::gate::review_carryover::patch_id_with(&from, head, &[], || local_git(&self.0))
                .ok()
        });
        (Some(base.to_owned()), tip, patch)
    }

    // Read through the admitted checkout, never ambient Git routing or config.
    pub(crate) fn origin_url(&self) -> Option<String> {
        self.read_line(&["remote", "get-url", "origin"])
    }

    pub(crate) fn merge_base(&self, base: &str, head: &str) -> Option<String> {
        [base, head]
            .iter()
            .all(|oid| matches!(oid.len(), 40 | 64) && oid.bytes().all(|b| b.is_ascii_hexdigit()))
            .then(|| self.read_line(&["merge-base", "--all", base, head]))
            .flatten()
    }

    // trace:TASK-3874 | ai:codex
    pub(crate) fn contains_object(&self, oid: &str) -> bool {
        crate::forge::is_full_commit_sha(oid) && self.read_line(&["cat-file", "-t", oid]).is_some()
    }

    // trace:TASK-3874 | ai:codex
    pub(crate) fn fetched_merge_base(&self, url: &str, base: &str, head: &str) -> Option<String> {
        let scratch = tempfile::tempdir().ok()?;
        let run = |cmd| {
            let out = crate::forge_lookup_output(cmd).ok()??;
            out.status.success().then_some(out)
        };
        let format = if base.len() == 64 { "sha256" } else { "sha1" };
        let mut init = local_git(scratch.path());
        init.args(["init", "--template=", "--object-format", format]);
        run(init)?;
        // Expose checkout objects only to the offline ancestry check.
        let mut fetch = aida_core::git_ops::host_remote_git_command(&self.0, "origin");
        // An explicit transport setting from the credential gate is a refusal.
        if !fetch.get_envs().any(|(key, _)| key == "GIT_ALLOW_PROTOCOL") {
            fetch.env("GIT_ALLOW_PROTOCOL", "https:ssh");
        }
        let git_dir = self.0.join(".git");
        let config = git_dir.join("config");
        fetch.args(["-c", &format!("include.path={}", config.to_str()?)]);
        if url.starts_with("https://")
            && !fetch
                .get_envs()
                .any(|(key, _)| key == "AIDA_GIT_CREDENTIAL_TOKEN")
        {
            // Evaluate gitdir-scoped includes in the source, before redirecting Git to scratch.
            let mut read = aida_core::git_ops::host_fetch_git_command(&self.0);
            read.env("GIT_DIR", &git_dir)
                .env("GIT_COMMON_DIR", &git_dir)
                .env("GIT_WORK_TREE", &self.0)
                .args([
                    "config",
                    "--includes",
                    "--null",
                    "--get-regexp",
                    r"^credential\.",
                ]);
            let out = crate::forge_lookup_output(read).ok()??;
            match out.status.code() {
                Some(0 | 1) => (),
                _ => return None,
            }
            // Reset helpers already loaded in scratch and replay the source order, including
            // URL scopes and empty resets. Keep helper values out of argv.
            fetch.args(["-c", "credential.helper="]);
            for (i, entry) in std::str::from_utf8(&out.stdout)
                .ok()?
                .split_terminator('\0')
                .enumerate()
            {
                if let Some((key, value)) = entry.split_once('\n') {
                    let var = format!("AIDA_REVIEW_CREDENTIAL_{i}");
                    fetch
                        .arg(format!("--config-env={key}={var}"))
                        .env(var, value);
                } else {
                    fetch.args(["-c", entry]);
                }
            }
        }
        fetch
            .env("GIT_DIR", scratch.path().join(".git"))
            .env("GIT_COMMON_DIR", scratch.path().join(".git"))
            .env("GIT_WORK_TREE", scratch.path())
            .env_remove("GIT_OBJECT_DIRECTORY")
            .env_remove("GIT_ALTERNATE_OBJECT_DIRECTORIES")
            .env_remove("GIT_SHALLOW_FILE")
            .env("GIT_NO_LAZY_FETCH", "1")
            .env("GIT_TERMINAL_PROMPT", "0")
            .args(["-c", "core.hooksPath=/dev/null"])
            .args(["-c", "http.followRedirects=false"])
            .args(["-c", "fetch.bundleURI=", "-c", "transfer.bundleURI=false"])
            .args(["fetch", "--no-auto-maintenance", "--no-tags"])
            .arg("--no-recurse-submodules")
            .args(["--no-write-fetch-head", "--refmap=", "--", "origin", base]);
        run(fetch)?;
        let mut compare = local_git(scratch.path());
        let objects = std::env::join_paths([self.0.join(".git/objects")]).ok()?;
        compare.env("GIT_ALTERNATE_OBJECT_DIRECTORIES", objects);
        compare.args(["merge-base", "--all", base, head]);
        let out = run(compare)?;
        let bases = std::str::from_utf8(&out.stdout).ok()?.strip_suffix('\n')?;
        crate::forge::is_full_commit_sha(bases).then(|| bases.to_owned())
    }

    // trace:TASK-3874 | ai:claude
    /// Close the bracket: re-walk the Git directory and require the fingerprint taken
    /// before the first Git child. Any difference, a failed stat or the deadline is false.
    pub(crate) fn unchanged(&self) -> bool {
        fingerprint(self.0.join(".git")) == Some(self.1)
    }

    fn read_line(&self, args: &[&str]) -> Option<String> {
        let line = String::from_utf8(risk_git_output(self, args)?).ok()?;
        let line = line.strip_suffix('\n')?;
        (!line.is_empty() && !line.contains('\n')).then(|| line.to_owned())
    }
}

// Run the walk on a thread bounded by the forge-lookup deadline.
fn fingerprint(git_dir: std::path::PathBuf) -> Option<[u8; 32]> {
    #[cfg(not(test))]
    let limit = WALK_ENTRY_LIMIT;
    #[cfg(test)]
    let limit = test_hooks::ENTRY_LIMIT.get();
    let deadline = crate::forge_lookup::forge_lookup_deadline()?;
    let (done, scan) = std::sync::mpsc::channel();
    let scanner = move || done.send(self_contained(&git_dir, limit, deadline));
    std::thread::Builder::new().spawn(scanner).ok()?;
    let wait = deadline.checked_duration_since(Instant::now())?;
    scan.recv_timeout(wait).ok()?
}

// trace:TASK-3874 | ai:claude
// An allowlist, not an attack list: a bounded lstat walk of the WHOLE Git directory
// (objects, refs, packed files, info, everything) admits only regular files and
// directories, with no alternates and no promisor pack. A symlink or any other entry
// type, over the entry cap or past the deadline, fails closed. The result fingerprints
// every admitted entry (path, type, device, inode, size, mtime) and the config bytes.
fn self_contained(git_dir: &Path, limit: usize, deadline: Instant) -> Option<[u8; 32]> {
    use sha2::{Digest, Sha256};
    let mut hash = Sha256::new();
    let mut record = |path: &Path, meta: &std::fs::Metadata| -> Option<()> {
        hash.update(path.as_os_str().as_encoded_bytes());
        hash.update([0, u8::from(meta.is_dir())]);
        for field in stat_key(meta)? {
            hash.update(field.to_le_bytes());
        }
        Some(())
    };
    record(git_dir, &lstat(git_dir).ok().filter(|m| m.is_dir())?)?;
    let (mut pending, mut seen) = (vec![git_dir.to_owned()], 0usize);
    while let Some(dir) = pending.pop() {
        let mut entries = Vec::new();
        for entry in dir.read_dir().ok()? {
            let entry = entry.ok()?;
            seen += 1;
            if seen > limit
                || Instant::now() >= deadline
                || matches!(
                    entry.file_name().to_str(),
                    Some("alternates" | "http-alternates")
                )
                || entry.path().extension() == Some("promisor".as_ref())
            {
                return None;
            }
            entries.push(entry.path());
        }
        // Directory order is not stable across walks; the fingerprint must be.
        entries.sort();
        for path in entries {
            let meta = lstat(&path).ok()?;
            record(&path, &meta)?;
            if meta.is_dir() {
                pending.push(path);
            } else if !meta.is_file() {
                return None;
            }
        }
    }
    hash.update(std::fs::read(git_dir.join("config")).ok()?);
    Some(hash.finalize().into())
}

#[cfg(unix)]
fn stat_key(meta: &std::fs::Metadata) -> Option<[u64; 5]> {
    use std::os::unix::fs::MetadataExt;
    let ns = |s: i64, n: i64| {
        (s as u64)
            .wrapping_mul(1_000_000_000)
            .wrapping_add(n as u64)
    };
    let (mtime, ctime) = (
        ns(meta.mtime(), meta.mtime_nsec()),
        ns(meta.ctime(), meta.ctime_nsec()),
    );
    Some([meta.dev(), meta.ino(), meta.size(), mtime, ctime])
}

// No device/inode here: size and modification time are the whole key.
#[cfg(not(unix))]
fn stat_key(meta: &std::fs::Metadata) -> Option<[u64; 5]> {
    let mtime = meta
        .modified()
        .ok()?
        .duration_since(std::time::UNIX_EPOCH)
        .ok()?;
    Some([
        0,
        0,
        meta.len(),
        mtime.as_secs(),
        u64::from(mtime.subsec_nanos()),
    ])
}

fn absent(path: &Path) -> bool {
    lstat(path).is_err_and(|error| error.kind() == std::io::ErrorKind::NotFound)
}

// GIT_ATTR_SOURCE is the empty tree: no in-tree .gitattributes reaches the evidence.
const ISOLATED_ENV: &str = "PATH=/usr/bin:/bin LC_ALL=C GIT_CONFIG_NOSYSTEM=1 \
    GIT_CONFIG_GLOBAL=/dev/null GIT_ALLOW_PROTOCOL= GIT_NO_LAZY_FETCH=1 GIT_NO_REPLACE_OBJECTS=1 \
    GIT_TERMINAL_PROMPT=0 GIT_OPTIONAL_LOCKS=0 GIT_ATTR_SOURCE=4b825dc642cb6eb9a060e54bf8d69288fbee4904";

/// Tests observe every risk Git child through a recording shim (TASK-3874).
#[cfg(test)]
pub(crate) mod test_hooks {
    use std::{cell::Cell, cell::RefCell, path::PathBuf};
    thread_local!(pub(crate) static GIT: RefCell<PathBuf> = RefCell::new("git".into()));
    thread_local!(pub(crate) static ENTRY_LIMIT: Cell<usize> = const { Cell::new(super::WALK_ENTRY_LIMIT) });
    pub(super) fn git() -> std::process::Command {
        std::process::Command::new(GIT.with_borrow(Clone::clone))
    }
}

// The whole child environment: nothing inherited, Git bound to this checkout.
fn local_git(root: &Path) -> Command {
    // raw-git-ok(TASK-3874): local review evidence with all transports disabled.
    #[cfg(not(test))]
    let mut cmd = Command::new("git");
    #[cfg(test)]
    let mut cmd = test_hooks::git();
    let allowed = ISOLATED_ENV
        .split_whitespace()
        .filter_map(|kv| kv.split_once('='));
    cmd.env_clear().envs(allowed).current_dir(root);
    cmd.env("GIT_DIR", root.join(".git"))
        .env("GIT_COMMON_DIR", root.join(".git"))
        .env("GIT_WORK_TREE", root);
    for config in "fsmonitor=false hooksPath=/dev/null attributesFile=/dev/null".split(' ') {
        cmd.arg("-c").arg(format!("core.{config}"));
    }
    // An empty diff.orderFile makes Git fail to read '', so cancel it with /dev/null.
    cmd.args([
        "-c",
        "submodule.recurse=false",
        "-c",
        "diff.orderFile=/dev/null",
    ]);
    cmd
}

fn risk_git_output(repo: &LocalRepo, args: &[&str]) -> Option<Vec<u8>> {
    let mut cmd = local_git(&repo.0);
    cmd.args(args);
    let out = crate::gate::kernel_deps::local_output(cmd).ok()?;
    out.status.success().then_some(out.stdout)
}

// Never consult working-tree files, config-supplied commands, or incoming
// reviewer claims. Disabling rename detection exposes BOTH old and new paths
// as delete/add entries; raw mode evidence includes executable/symlink changes.
// trace:STORY-2698 | ai:codex
pub(crate) fn assess(
    repo: &Path,
    local: Option<&LocalRepo>,
    base: Option<&(String, Option<String>)>,
    head: Option<&str>,
) -> RiskAssessment {
    let mut result = RiskAssessment {
        classifier_version: CLASSIFIER_VERSION,
        advisory_only: true,
        repository: repo
            .canonicalize()
            .unwrap_or_else(|_| repo.to_path_buf())
            .display()
            .to_string(),
        base: base.map(|(tip, _)| tip.clone()),
        head: head.map(str::to_owned),
        tier: Tier::Strict,
        reasons: vec![],
    };
    let evidence = || -> Option<(Vec<u8>, Vec<u8>, Vec<u8>)> {
        let local = local?;
        let head = head?;
        let (tip, merge_base) = base?;
        let mb = merge_base.clone().or_else(|| local.merge_base(tip, head))?;
        let diff = |format| {
            risk_git_output(
                local,
                &[
                    "diff",
                    "--no-ext-diff",
                    "--no-textconv",
                    "--no-renames",
                    "--no-relative",
                    "--no-color",
                    "--ignore-submodules=none",
                    "--submodule=short",
                    format,
                    "-z",
                    &mb,
                    head,
                    "--",
                ],
            )
        };
        Some((diff("--raw")?, diff("--numstat")?, diff("--patch")?))
    };
    if let Some((raw, stats, patch)) = evidence() {
        (result.tier, result.reasons) = classify(&raw, &stats);
        if possible_oracle_edit(&patch) {
            result.tier = Tier::Strict;
            result
                .reasons
                .push("possible inline test-oracle weakening".into());
        }
    } else {
        result
            .reasons
            .push("unavailable or unsupported base/head diff evidence".into());
    }
    result
}

// Inline test modules share production file names. Path classification alone
// cannot detect removed assertions or new ignores there. This deliberately
// over-classifies rather than claiming a semantic proof that tests are safe.
// trace:STORY-2698 | ai:codex
fn possible_oracle_edit(patch: &[u8]) -> bool {
    let Ok(patch) = std::str::from_utf8(patch) else {
        return true;
    };
    patch.lines().any(|line| {
        (line.starts_with('-')
            && !line.starts_with("---")
            && [
                "assert",
                "expect(",
                "panic!",
                "#[test",
                "#[tokio::test",
                "cfg(test)",
            ]
            .iter()
            .any(|marker| line.contains(marker)))
            || (line.starts_with('+')
                && !line.starts_with("+++")
                && ["#[ignore", "cfg(", "should_panic"]
                    .iter()
                    .any(|marker| line.contains(marker)))
    })
}

// Sensitive paths take precedence over docs/test/script extensions. Test edits
// that remove assertions may weaken an oracle: conservatively classify any
// removed test lines as STRICT until a reviewed weakening detector exists.
// trace:STORY-2698 | ai:codex
fn sensitive(path: &str) -> bool {
    let p = path.to_ascii_lowercase();
    p.split('/').any(|part| {
        matches!(
            part,
            "gate"
                | "containment"
                | "launch"
                | "vendors"
                | "schema"
                | "schemas"
                | "migrations"
                | "db"
                | "hooks"
                | ".githooks"
                | ".github"
                | ".gitlab"
                | ".cargo"
                | ".aida"
                | "templates"
                | ".agents"
                | ".claude"
                | ".codex"
                | "discipline"
        )
    }) || [
        "auth",
        "grant",
        "lease",
        "seat",
        "merge",
        "ship",
        "store",
        "phase_gate",
        "lifecycle",
        "launch",
        "headless",
        "sandbox",
        "permission",
        "config",
        "oracle",
        "review",
        "queue",
        "orchestrat",
        "drain",
        "agent",
        "policy",
        "trust",
        "cargo",
        "build.rs",
        "makefile",
        "dockerfile",
        "requirements",
        "package",
        "lock",
        "ci.",
        "ci-",
        "ci_",
        "pre-push",
        "pre-commit",
        "pyproject",
        "setup.py",
        "setup.cfg",
        "go.mod",
        "go.sum",
        "cmake",
        "meson",
        "justfile",
        "build.gradle",
        "pom.xml",
        ".gitmodules",
    ]
    .iter()
    .any(|word| p.contains(word))
}

fn test_path(path: &str) -> bool {
    path.split('/').any(|c| matches!(c, "tests" | "test"))
        || path.ends_with("_tests.rs")
        || path.contains("/test_")
}

fn low_path(path: &str) -> bool {
    path.starts_with("docs/")
        || path.ends_with(".md")
        || path.ends_with(".txt")
        || test_path(path)
        || path.starts_with("scripts/")
}

// trace:STORY-2698 | ai:codex
fn classify(raw: &[u8], stats: &[u8]) -> (Tier, Vec<String>) {
    let unknown = || {
        (
            Tier::Strict,
            vec!["unreadable or unsupported diff evidence".into()],
        )
    };
    let (Ok(raw), Ok(stats)) = (std::str::from_utf8(raw), std::str::from_utf8(stats)) else {
        return unknown();
    };
    let mut paths = Vec::new();
    let mut reasons = Vec::new();
    let mut fields = raw.split_terminator('\0');
    while let Some(header) = fields.next() {
        let Some(path) = fields.next() else {
            return unknown();
        };
        let parts: Vec<_> = header.split_whitespace().collect();
        if parts.len() != 5
            || !parts[0].starts_with(':')
            || path.is_empty()
            || !matches!(parts[4], "A" | "D" | "M" | "T")
        {
            return unknown();
        }
        let old = &parts[0][1..];
        let new = parts[1];
        if ![old, new]
            .iter()
            .all(|m| matches!(*m, "000000" | "100644" | "100755" | "120000" | "160000"))
        {
            return unknown();
        }
        if old != new && old != "000000" && new != "000000"
            || [old, new]
                .iter()
                .any(|m| matches!(*m, "100755" | "120000" | "160000"))
        {
            reasons.push(format!(
                "mode, executable, symlink or submodule evidence: {path}"
            ));
        }
        if sensitive(path) {
            reasons.push(format!("sensitive path: {path}"));
        }
        paths.push(path);
    }
    let mut lines = 0u64;
    let mut stat_paths = Vec::new();
    for row in stats.split_terminator('\0') {
        let mut cols = row.splitn(3, '\t');
        let (Some(add), Some(del), Some(path)) = (cols.next(), cols.next(), cols.next()) else {
            return unknown();
        };
        let (Ok(add), Ok(del)) = (add.parse::<u64>(), del.parse::<u64>()) else {
            return unknown();
        };
        lines = lines.saturating_add(add).saturating_add(del);
        if test_path(path) && del > 0 {
            reasons.push(format!("possible test-oracle weakening: {path}"));
        }
        stat_paths.push(path);
    }
    if paths != stat_paths || paths.is_empty() || !raw.ends_with('\0') || !stats.ends_with('\0') {
        return unknown();
    }
    if lines > LARGE_DIFF_LINES || paths.len() > LARGE_DIFF_FILES {
        reasons.push(format!("large diff: {} paths, {lines} changed lines (limits {LARGE_DIFF_FILES}/{LARGE_DIFF_LINES})", paths.len()));
    }
    if !reasons.is_empty() {
        return (Tier::Strict, reasons);
    }
    if paths.iter().all(|p| low_path(p)) {
        (Tier::Fasttrack, vec!["only documentation, additive tests or non-CI scripts; advisory, eligibility not granted".into()])
    } else {
        (
            Tier::Standard,
            vec!["ordinary code diff below size thresholds".into()],
        )
    }
}

// trace:STORY-2698 | ai:codex
pub(crate) fn stored_for_display(
    root: &Path,
    key: &str,
    source: &crate::gate::review_verdict::VerdictSource,
    verdict: &crate::gate::review_verdict::RecordedVerdict,
) -> Option<serde_json::Value> {
    use crate::gate::{ledger, review_verdict as rv};
    let root = ledger::store_root(root).ok()?;
    let event = match source {
        rv::VerdictSource::Ledger { file, seq } => {
            let key = file.file_stem()?.to_str()?;
            let events = match ledger::ChangeKey::parse(key) {
                Some(change) => ledger::store::read_file(&root, change),
                None => ledger::store::read_unbound(&root, key),
            };
            events.into_iter().find(|e| e.seq == *seq)?
        }
        // Synced receipts project as files. Only use local advisory evidence
        // for that exact verdict round, never a different/newer local review.
        rv::VerdictSource::File(_) => {
            let event = ledger::project::newest_verdict_event(&root, key)?;
            let local = rv::parse_ledger_record(event.verdict_record()?)?;
            if verdict.kind != local.kind
                || verdict.recorded_at.is_none()
                || verdict.recorded_at != local.recorded_at
                || verdict.reviewed_sha.is_none()
                || verdict.reviewed_sha != local.reviewed_sha
            {
                return None;
            }
            event
        }
    };
    event.risk
}

// trace:STORY-2698 | ai:codex
pub(crate) fn notice(risk: Option<&serde_json::Value>) -> Option<String> {
    let risk: RiskAssessment = serde_json::from_value(risk?.clone()).ok()?;
    let tier = match risk.tier {
        Tier::Fasttrack => "FASTTRACK",
        Tier::Standard => "STANDARD",
        Tier::Strict => "STRICT",
    };
    Some(format!(
        "risk: {tier} (advisory only; classifier v{}) — {}",
        risk.classifier_version,
        risk.reasons.join("; ")
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn diff(paths: &[(&str, u64, u64)]) -> (Vec<u8>, Vec<u8>) {
        let mut raw = String::new();
        let mut stats = String::new();
        for (path, add, del) in paths {
            raw.push_str(&format!(":100644 100644 abc def M\0{path}\0"));
            stats.push_str(&format!("{add}\t{del}\t{path}\0"));
        }
        (raw.into_bytes(), stats.into_bytes())
    }

    #[test]
    fn review_risk_classifier_precedence_and_thresholds() {
        for (paths, expected) in [
            (vec![("docs/usage.md", 5, 1)], Tier::Fasttrack),
            (vec![("tests/new_case.rs", 5, 0)], Tier::Fasttrack),
            (vec![("scripts/format.py", 5, 0)], Tier::Fasttrack),
            (vec![("src/render.rs", 5, 1)], Tier::Standard),
            (
                vec![("docs/usage.md", 5, 0), ("src/render.rs", 1, 1)],
                Tier::Standard,
            ),
            (
                vec![("docs/usage.md", 5, 0), ("src/gate/check.rs", 1, 1)],
                Tier::Strict,
            ),
            (vec![("tests/case.rs", 1, 1)], Tier::Strict),
            (vec![("src/render.rs", 501, 0)], Tier::Strict),
        ] {
            let (raw, stats) = diff(&paths);
            assert_eq!(classify(&raw, &stats).0, expected, "{paths:?}");
        }
        for path in [
            "AGENTS.md",
            "aida-core/templates/skills/aida-review.md",
            "src/vendors/headless.rs",
            "src/phase_gates.rs",
            "Cargo.toml",
            "Cargo.lock",
            "build.rs",
            ".github/workflows/ci.yml",
            ".gitlab-ci.yml",
            "scripts/check-ci.py",
            "src/config.rs",
            "src/db/store.rs",
            "src/auth.rs",
            "src/pr_ship.rs",
            "src/launch.rs",
        ] {
            let (raw, stats) = diff(&[(path, 1, 0)]);
            assert_eq!(classify(&raw, &stats).0, Tier::Strict, "{path}");
        }
    }

    #[test]
    fn review_risk_inline_test_edits_are_conservative() {
        assert!(possible_oracle_edit(
            b"-    assert_eq!(actual, expected);\n"
        ));
        assert!(possible_oracle_edit(b"+#[ignore]\n"));
        assert!(!possible_oracle_edit(
            b"+    assert_eq!(actual, expected);\n"
        ));
    }

    #[test]
    fn review_risk_modes_rename_and_unknown_never_lower_tier() {
        let (raw, stats) = diff(&[("src/gate/check.rs", 0, 1), ("docs/check.md", 1, 0)]);
        assert_eq!(classify(&raw, &stats).0, Tier::Strict);
        for modes in [
            "100644 100755",
            "120000 120000",
            "000000 160000",
            "100644 100600",
        ] {
            let raw = format!(":{modes} abc def M\0docs/help.md\0");
            assert_eq!(
                classify(raw.as_bytes(), b"1\t0\tdocs/help.md\0").0,
                Tier::Strict
            );
        }
        for (raw, stats) in [
            (vec![], vec![]),
            (vec![255], vec![]),
            diff(&[("image.png", 0, 0)]),
        ] {
            let stats = if !raw.is_empty() && raw[0] != 255 {
                b"-\t-\timage.png\0".to_vec()
            } else {
                stats
            };
            assert_eq!(classify(&raw, &stats).0, Tier::Strict);
        }
        assert_eq!(
            assess(Path::new("/nonexistent"), None, None, None).tier,
            Tier::Strict
        );
    }
}
