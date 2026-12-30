//! BUG-1918: who may approve a change.
//!
//! The review gate used to decide authorship from a free-text label. This
//! module binds both sides to identity instead:
//!
//! * a **recorder** (the process running `aida review record`) is described by
//!   identity tokens that persist across shell calls — its session ids, its
//!   process ancestry (with kernel start identities), and every lease it is
//!   bound to by working directory or `AIDA_SESSION_ID`;
//! * a spec's **authors** are its authoring leases — live ones, plus the
//!   durable authorship ledger written when a lease is taken, so releasing the
//!   lease does not erase who claimed the work;
//! * a recorded approval's **authority** (its seat grant, or the human-review
//!   receipt written when the recorder passed the human-at-TTY floor) is
//!   re-read from its durable store at ship time instead of trusting the
//!   booleans stored beside the verdict.
//!
//! Token format: `kind:value`. Process tokens are `kind:<pid>@<start>`, where
//! `<start>` is the kernel start identity (empty when unknown). Kinds:
//! `session` (a session id from the environment or a lease's manifest),
//! `lease` (a lease id), `shell` (the shell that ran the command — only the
//! immediate parent), and `proc` (any ancestor process; a lease's hosted agent
//! process is recorded under this kind), and `sid` (the POSIX session leader,
//! used only when no agent harness is recognised above the caller).
//!
//! # Threat model
//!
//! This gate stops an agent that self-approves **through AIDA's normal
//! commands**: claiming or implementing a spec and then running `aida review
//! record --verdict approved` (or shipping/merging) from the same session,
//! under any label. It does **not** stop a same-user adversary that forges
//! files or re-parents processes — hand-writing verdict JSON, receipts, or
//! ledger lines, back-dating `recorded_at`, editing the seat-grant store, or
//! detaching from its own ancestry with `setsid`/`script`/`tmux`/`nohup` so a
//! recorder no longer descends from the claiming harness. Everything here is
//! readable and writable by the same OS user; closing that gap needs signed
//! receipts and a separate trust domain (tracked as BUG-1934 and the
//! signed-receipts follow-up).
//!
//! Also out of scope: merging **around AIDA** — a raw `gh pr merge`, the
//! forge's web UI, or `git push` to the base branch. AIDA cannot gate a merge
//! it does not perform; that needs forge-side branch protection (a required
//! review from a distinct forge account).
//!
//! # Identity lifetime
//!
//! Process identity is tied to the agent **harness process instance**. A
//! harness restart or a resumed conversation in a new process is a new
//! identity: only the `session:` tokens (an agent session id carried across
//! the resume, or the lease id exported as `AIDA_SESSION_ID`) still bind it.
//! A recorder must therefore carry at least one *anchor* — a `session:`,
//! `proc:`/`shell:`, or `sid:` token — or it is refused: a lease token alone
//! says where a command ran, not who ran it.
// trace:BUG-1918 | ai:claude
// mandate-gate

use std::path::{Path, PathBuf};

use crate::SessionLease;

/// File (under the main worktree's `.aida/`) holding the authorship ledger.
const LEDGER_FILE: &str = "review-authorship.jsonl";
/// Directory (under the user's AIDA home) holding human-review receipts.
const RECEIPT_DIR: &str = "review-receipts";

// ── Identity tokens ─────────────────────────────────────────────────────────

/// `kind:<pid>@<start>`.
pub(crate) fn process_token(kind: &str, pid: u32, start: Option<&str>) -> String {
    format!("{kind}:{pid}@{}", start.unwrap_or_default())
}

/// Token kinds that name a live process. A `shell` (the process that ran a
/// command) and a `proc` (any ancestor) with the same pid and start identity
/// are the same process: the shell that took a lease, still alive and above
/// a later recorder, binds that recorder to the lease.
fn process_kind_class(kind: &str) -> &str {
    match kind {
        "shell" | "proc" => "proc",
        other => other,
    }
}

/// Do two identity tokens name the same identity? Plain tokens compare
/// exactly. Process tokens compare kind (`shell` and `proc` are one class)
/// and pid, and the start identities when both sides recorded one — so a
/// recycled pid of a long-dead process is not mistaken for it, while a legacy
/// record without a start identity keeps the historical pid-only match.
/// Process tokens taken in different pid namespaces never match, and two
/// namespaced tokens need equal, non-empty starts (BUG-2419): see
/// `qualify_with_pid_ns` and `unqualified_process_tokens_match`.
pub(crate) fn tokens_match(a: &str, b: &str) -> bool {
    tokens_match_with(a, b, aida_core::liveness::process_identity_matches_strict)
}

// trace:BUG-2130 | ai:agy
// trace:BUG-2419 | ai:claude
pub(crate) fn tokens_match_with(
    a: &str,
    b: &str,
    strict_match: impl FnMut(u32, &str) -> bool,
) -> bool {
    let (Some((ka, va)), Some((kb, vb))) = (a.split_once(':'), b.split_once(':')) else {
        return false;
    };
    if process_kind_class(ka) != process_kind_class(kb) || va.is_empty() || vb.is_empty() {
        return false;
    }
    match (va.split_once('@'), vb.split_once('@')) {
        (Some((pa, sa)), Some((pb, sb))) => match (split_pid_ns(sa), split_pid_ns(sb)) {
            // BUG-2419: both taken inside a non-host pid namespace — the same
            // process only within ONE namespace. No liveness probe and no
            // mixed-scheme leniency: neither means anything across namespaces.
            // Both starts must be present: a namespace inode is reused once
            // the namespace is torn down, so an empty start (pid + inode
            // alone) could name a process in a later, unrelated sandbox.
            // trace:BUG-2419 | ai:claude
            (Some((na, ra)), Some((nb, rb))) => {
                !pa.is_empty() && pa == pb && na == nb && !ra.trim().is_empty() && ra == rb
            }
            // One namespaced, one not: taken in different pid namespaces, so
            // equal pids name different processes.
            (Some(_), None) | (None, Some(_)) => false,
            (None, None) => unqualified_process_tokens_match(pa, sa, pb, sb, strict_match),
        },
        (None, None) => va == vb,
        _ => false,
    }
}

/// Inode of the initial (host) pid namespace: the kernel reserves it
/// (`PROC_PID_INIT_INO`); every other pid namespace gets another inode.
pub(super) const INITIAL_PID_NAMESPACE_INODE: &str = "4026531836";

/// Prefix of a namespaced start identity: `pidns-<inode>/<start>`.
const PID_NS_PREFIX: &str = "pidns-";

/// BUG-2419: split a process token's start part into the pid namespace it was
/// taken in and the start identity proper. `None` for an unqualified start
/// (the host namespace, a non-Linux host, or a record from before BUG-2419).
// trace:BUG-2419 | ai:claude
fn split_pid_ns(start: &str) -> Option<(&str, &str)> {
    start
        .strip_prefix(PID_NS_PREFIX)?
        .split_once('/')
        .filter(|(ns, _)| !ns.is_empty())
}

/// BUG-2419: a process token's start part as `(namespace, start)`:
/// `(None, start)` for an unqualified start, `(Some(ns), start)` for
/// `pidns-<ns>/<start>`; `None` for a malformed namespaced start.
// trace:BUG-2419 | ai:claude
pub(crate) fn parse_pid_ns_start(start: &str) -> Option<(Option<&str>, &str)> {
    if start.starts_with(PID_NS_PREFIX) {
        split_pid_ns(start).map(|(ns, s)| (Some(ns), s))
    } else {
        Some((None, start))
    }
}

/// BUG-2419: qualify a process token (`proc` / `shell` / `sid`) with the pid
/// namespace it was taken in, when that is not the host's (`ns` = `Some`).
/// Inside a pid namespace (a bubblewrap sandbox gives every sandboxed command
/// one) a pid names a process only there: every sandbox's first process is
/// pid 2. Other tokens, and every token when `ns` is `None`, pass unchanged.
// trace:BUG-2419 | ai:claude
pub(crate) fn qualify_with_pid_ns(token: String, ns: Option<&str>) -> String {
    let Some(ns) = ns.map(str::trim).filter(|n| !n.is_empty()) else {
        return token;
    };
    let Some((kind, value)) = token.split_once(':') else {
        return token;
    };
    if !matches!(kind, "proc" | "shell" | "sid") {
        return token;
    }
    match value.split_once('@') {
        Some((pid, start)) if split_pid_ns(start).is_none() => {
            format!("{kind}:{pid}@{PID_NS_PREFIX}{ns}/{start}")
        }
        _ => token,
    }
}

#[cfg(test)]
thread_local! {
    static TEST_PID_NS: std::cell::RefCell<Option<String>> =
        const { std::cell::RefCell::new(None) };
}

/// Run `f` as if this thread's process ran in pid namespace `ns` (tests only;
/// `None` = the host namespace, the default under test).
#[cfg(test)]
pub(crate) fn with_pid_namespace<R>(ns: Option<&str>, f: impl FnOnce() -> R) -> R {
    struct Reset(Option<String>);
    impl Drop for Reset {
        fn drop(&mut self) {
            let prev = self.0.take();
            TEST_PID_NS.with(|n| *n.borrow_mut() = prev);
        }
    }
    let prev = TEST_PID_NS.with(|n| n.replace(ns.map(str::to_string)));
    let _reset = Reset(prev);
    f()
}

/// BUG-2419: this process's pid namespace inode, the host's included — the
/// origin a lease records beside each pid it writes. Off Linux there are no
/// pid namespaces, so the host's inode stands in; `None` only when Linux
/// `/proc` cannot say. Under `cfg(test)` only what a test set with
/// [`with_pid_namespace`] (default: the host): a test run inside a sandbox
/// must not change the tokens its fixtures expect.
// trace:BUG-2419 | ai:claude
pub(crate) fn origin_pid_ns() -> Option<String> {
    #[cfg(test)]
    {
        TEST_PID_NS
            .with(|n| n.borrow().clone())
            .or_else(|| Some(INITIAL_PID_NAMESPACE_INODE.to_string()))
    }
    #[cfg(not(test))]
    {
        static NS: std::sync::OnceLock<Option<String>> = std::sync::OnceLock::new();
        NS.get_or_init(|| {
            if cfg!(target_os = "linux") {
                aida_core::local_pid_ns().map(|ino| ino.trim().to_string())
            } else {
                Some(INITIAL_PID_NAMESPACE_INODE.to_string())
            }
        })
        .clone()
    }
}

/// BUG-2419: this process's pid namespace inode when it is NOT the host's.
// trace:BUG-2419 | ai:claude
pub(crate) fn non_host_pid_ns() -> Option<String> {
    origin_pid_ns().filter(|ino| ino.trim() != INITIAL_PID_NAMESPACE_INODE)
}

/// BUG-2419: the origin pid namespace a lease records beside `pid` — this
/// writer's own, since the pid was read here. `None` when there is no pid.
// trace:BUG-2419 | ai:claude
pub(crate) fn recorded_pid_ns(pid: Option<u32>) -> Option<String> {
    pid.and_then(|_| origin_pid_ns())
}

/// BUG-2419: a lease's recorded process as an authorship token, qualified
/// with the namespace the lease recorded it in (`origin`) — never the
/// reader's. An unknown origin (a lease from before BUG-2419) yields no token:
/// relabelling its pid as the reader's namespace could match an unrelated
/// process that holds the same pid there.
// trace:BUG-2419 | ai:claude
pub(crate) fn lease_process_token(
    kind: &str,
    pid: u32,
    start: Option<&str>,
    origin: Option<&str>,
) -> Option<String> {
    let origin = origin.map(str::trim).filter(|n| !n.is_empty())?;
    let ns = (origin != INITIAL_PID_NAMESPACE_INODE).then_some(origin);
    Some(qualify_with_pid_ns(process_token(kind, pid, start), ns))
}

/// A process token for authorship identity — [`process_token`] qualified with
/// this process's pid namespace when it is not the host's.
// trace:BUG-2419 | ai:claude
pub(crate) fn author_process_token(kind: &str, pid: u32, start: Option<&str>) -> String {
    qualify_with_pid_ns(
        process_token(kind, pid, start),
        non_host_pid_ns().as_deref(),
    )
}

/// The pre-BUG-2419 rule for two unqualified process tokens with equal pids,
/// minus pids 0-2. An unqualified pid 1 or 2 never names an author: on a
/// Linux host they are init and `kthreadd`, and inside a pid namespace (a
/// token recorded before BUG-2419 qualified them) they are that namespace's
/// init and its first process, which every sandboxed command reuses — so a
/// pid-2 recorder in one sandbox "matched" a pid-2 claimer in another.
// trace:BUG-2419 | ai:claude
fn unqualified_process_tokens_match(
    pa: &str,
    sa: &str,
    pb: &str,
    sb: &str,
    mut strict_match: impl FnMut(u32, &str) -> bool,
) -> bool {
    if pa.parse::<u32>().is_ok_and(|pid| pid <= 2) {
        return false;
    }
    !pa.is_empty()
        && pa == pb
        && (sa.is_empty()
            || sb.is_empty()
            || sa == sb
            || starts_in_different_schemes(sa, sb)
            || pa
                .parse::<u32>()
                .ok()
                .is_some_and(|pid| strict_match(pid, sa) && strict_match(pid, sb)))
}

/// TASK-2049: one start identity recorded in the legacy rfc3339 form (a
/// pre-upgrade binary) and the other in an exact scheme cannot be compared
/// once the process has exited, so the same pid with mixed schemes counts as
/// the same process without probing liveness. Every caller of
/// [`tokens_match`] is a refusal check (self-approval, approver-is-shipper,
/// review authorship), so this fails closed: the worst case is a spurious
/// refusal on a recycled pid that crossed an upgrade, never a missed one.
/// Same-scheme starts still have to be equal. The two exact schemes are
/// classed apart too (TASK-2136): a `linux-starttime:` and a `sysinfo-start:`
/// token for one pid cannot be compared either, and treating them as one
/// scheme left that pair on the liveness probe.
// trace:TASK-1951 trace:TASK-2049 trace:TASK-2136 | ai:claude
fn starts_in_different_schemes(a: &str, b: &str) -> bool {
    #[derive(PartialEq)]
    enum Scheme {
        Legacy,
        LinuxStarttime,
        SysinfoStart,
    }
    let scheme = |s: &str| {
        if s.starts_with("linux-starttime:") {
            Some(Scheme::LinuxStarttime)
        } else if s.starts_with("sysinfo-start:") {
            Some(Scheme::SysinfoStart)
        } else if chrono::DateTime::parse_from_rfc3339(s).is_ok() {
            Some(Scheme::Legacy)
        } else {
            None
        }
    };
    matches!((scheme(a), scheme(b)), (Some(x), Some(y)) if x != y)
}

/// BUG-1918: does `identity` carry an anchor — a session id, a process, or a
/// POSIX session — rather than nothing, or only lease/location tokens?
/// Approvals by an unanchored identity are refused at record and ship time.
pub(crate) fn has_identity_anchor(identity: &[String]) -> bool {
    identity.iter().any(|t| {
        t.split_once(':').is_some_and(|(kind, value)| {
            matches!(kind, "session" | "proc" | "shell" | "sid") && !value.trim().is_empty()
        })
    })
}

/// Does any token in `a` name the same identity as any token in `b`?
pub(crate) fn identities_overlap(a: &[String], b: &[String]) -> bool {
    a.iter().any(|x| b.iter().any(|y| tokens_match(x, y)))
}

/// BUG-1934: do two process tokens name the same live process, for GRANTING
/// authority? `proc`, `shell` and `sid` are one class (a session leader that
/// is also an ancestor is one process). Unlike [`tokens_match`], which backs
/// refusals, both sides must carry a start identity and the two must be
/// equal: a missing start or a scheme mismatch refuses, never matches.
///
/// A `key:<sha256>` token (possession of the grant's session-keyring secret,
/// SKETCH v2) matches only the identical token, and only with a full
/// 64-hex-digit digest.
// trace:BUG-1934 | ai:claude
pub(crate) fn binding_tokens_match(a: &str, b: &str) -> bool {
    if let (Some(x), Some(y)) = (a.strip_prefix("key:"), b.strip_prefix("key:")) {
        return x.len() == 64 && x.bytes().all(|c| c.is_ascii_hexdigit()) && x == y;
    }
    // BUG-2419: compared as parsed `(pid, namespace, start)`: equal pids
    // and starts in different pid namespaces (or one qualified, one not)
    // are different processes. A namespaced start binds only by its
    // underlying kernel start — `pidns-<inode>/` alone is a pid plus a
    // reusable inode — and a malformed namespaced start is refused outright.
    // trace:BUG-2419 | ai:claude
    fn process_part(token: &str) -> Option<(&str, Option<&str>, &str)> {
        let (kind, value) = token.split_once(':')?;
        if !matches!(kind, "proc" | "shell" | "sid") {
            return None;
        }
        let (pid, start) = value.split_once('@')?;
        let (ns, start) = parse_pid_ns_start(start)?;
        (!pid.is_empty() && pid != "0" && pid != "1" && !start.trim().is_empty())
            .then_some((pid, ns, start))
    }
    matches!((process_part(a), process_part(b)), (Some(x), Some(y)) if x == y)
}

/// BUG-1934: does `presenter` carry any process `binding` names, under the
/// strict [`binding_tokens_match`]? An empty binding never matches.
// trace:BUG-1934 | ai:claude
pub(crate) fn binding_overlaps(binding: &[String], presenter: &[String]) -> bool {
    binding
        .iter()
        .any(|b| presenter.iter().any(|p| binding_tokens_match(b, p)))
}

fn push_unique(out: &mut Vec<String>, token: String) {
    if !out.contains(&token) {
        out.push(token);
    }
}

/// Agent harnesses whose process outlives an agent's separate shell calls:
/// the identity that binds a claim to a later review, whichever vendor runs
/// the agent.
/// `agy` is the Antigravity CLI's executable.
const AGENT_HARNESSES: &[&str] = &["claude", "codex", "gemini", "antigravity", "agy"];

/// Interpreters that run an agent harness as a script (`node …/gemini`).
const SCRIPT_RUNTIMES: &[&str] = &["node", "bun", "deno", "python", "python3"];

fn bare_command(arg: &str) -> String {
    let base = Path::new(arg)
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or(arg)
        .to_ascii_lowercase();
    [".exe", ".js", ".mjs", ".cjs"]
        .iter()
        .find_map(|ext| base.strip_suffix(ext).map(str::to_string))
        .unwrap_or(base)
}

fn is_harness_command(arg: &str) -> bool {
    let bare = bare_command(arg);
    bare == "claude code"
        || AGENT_HARNESSES
            .iter()
            .any(|h| bare == *h || bare.starts_with(&format!("{h}-")))
        || is_versioned_harness_install(arg)
}

/// A harness installed as `…/<harness>/versions/<version>` (Claude Code's
/// native installer: `~/.local/share/claude/versions/2.1.310`), whose process
/// name is the bare version string. Only the path shape counts, never the
/// name alone.
// trace:BUG-b6b1278890774ef993d2ebc327862470-002 | ai:claude
fn is_versioned_harness_install(arg: &str) -> bool {
    let path = Path::new(arg);
    let mut up = path
        .ancestors()
        .skip(1)
        .filter_map(|p| p.file_name()?.to_str());
    path.file_name()
        .and_then(|s| s.to_str())
        .is_some_and(|v| !v.is_empty())
        && up.next() == Some("versions")
        && up
            .next()
            .is_some_and(|h| AGENT_HARNESSES.contains(&h.to_ascii_lowercase().as_str()))
}

/// Is a process with this name and command line an agent harness (Claude
/// Code, Codex, Gemini CLI, Antigravity)? Matches the process name, the
/// executable, or — under a script runtime — the script; never an argument,
/// so an orchestrator's `--vendor claude` flag does not make it a harness.
pub(crate) fn is_agent_harness(name: &str, cmd: &[String]) -> bool {
    if is_harness_command(name) {
        return true;
    }
    let Some(first) = cmd.first() else {
        return false;
    };
    if is_harness_command(first) {
        return true;
    }
    SCRIPT_RUNTIMES.contains(&bare_command(first).as_str())
        && cmd
            .get(1)
            .filter(|script| !script.starts_with('-'))
            .is_some_and(|script| is_harness_command(script))
}

/// One process in an ancestry chain.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct ProcEntry {
    pub(crate) pid: u32,
    pub(crate) name: String,
    pub(crate) cmd: Vec<String>,
    /// Kernel start identity (empty/`None` when unknown).
    pub(crate) start: Option<String>,
}

impl ProcEntry {
    /// This process's token for authorship and grant-presenter identity:
    /// qualified with its pid namespace when that is not the host's
    /// (BUG-2419). The sole token constructor on `ProcEntry` (TASK-2796).
    // trace:BUG-2419 | ai:claude
    // trace:TASK-2796 | ai:claude
    fn author_token(&self, kind: &str) -> String {
        author_process_token(kind, self.pid, self.start.as_deref())
    }

    /// [`Self::author_token`] for a grant presenter, or `None` when this
    /// process has no start identity inside a pid namespace: a qualified
    /// token without a kernel start is a pid plus a reusable inode, never a
    /// binding (BUG-2419).
    // trace:BUG-2419 | ai:claude
    fn presenter_token(&self, kind: &str) -> Option<String> {
        let unknown_start = self.start.as_deref().is_none_or(|s| s.trim().is_empty());
        (!(unknown_start && non_host_pid_ns().is_some())).then(|| self.author_token(kind))
    }
}

/// BUG-1918: everything identity is derived from for the calling process —
/// its agent session ids, its ancestry, and its POSIX session leader.
/// Production reads it live ([`IdentitySource::live`]); tests inject one
/// ([`with_identity_source`]) so the harness/ancestry paths are exercised
/// rather than compiled out.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct IdentitySource {
    /// Agent session ids from the environment (`AIDA_SESSION_ID`,
    /// `CLAUDE_CODE_SESSION_ID`).
    pub(crate) session_ids: Vec<String>,
    /// The calling process's ancestry, nearest first, starting with the
    /// calling process itself.
    pub(crate) chain: Vec<ProcEntry>,
    /// The leader of the calling process's POSIX session.
    pub(crate) session_leader: Option<ProcEntry>,
}

#[cfg(test)]
thread_local! {
    static TEST_SOURCE: std::cell::RefCell<Option<IdentitySource>> =
        const { std::cell::RefCell::new(None) };
}

/// Run `f` with `source` as this thread's live identity source (tests only).
#[cfg(test)]
pub(crate) fn with_identity_source<R>(source: IdentitySource, f: impl FnOnce() -> R) -> R {
    struct Reset(Option<IdentitySource>);
    impl Drop for Reset {
        fn drop(&mut self) {
            let prev = self.0.take();
            TEST_SOURCE.with(|s| *s.borrow_mut() = prev);
        }
    }
    let prev = TEST_SOURCE.with(|s| s.borrow_mut().replace(source));
    let _reset = Reset(prev);
    f()
}

fn env_session_ids(vars: &[&str]) -> Vec<String> {
    vars.iter()
        .filter_map(|k| std::env::var(k).ok())
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
        .collect()
}

impl IdentitySource {
    /// The calling process's identity source. Under `cfg(test)` only
    /// `AIDA_SESSION_ID` is read from the environment — the test runner's
    /// own Claude session and ancestry are ambient, not part of any fixture —
    /// plus whatever the test injected with [`with_identity_source`].
    /// The env is read only by a thread holding the test env lock (every
    /// env-setting guard does): a test that pins nothing must not pick up a
    /// sibling test's `AIDA_SESSION_ID` mid-run (the in-process
    /// `make test-touched` flake).
    // trace:TASK-1955 | ai:claude
    pub(crate) fn live() -> Self {
        #[cfg(test)]
        {
            let mut src = TEST_SOURCE.with(|s| s.borrow().clone()).unwrap_or_default();
            if crate::test_env::holds_env_lock() {
                for id in env_session_ids(&["AIDA_SESSION_ID"]) {
                    push_unique(&mut src.session_ids, id);
                }
            }
            src
        }
        #[cfg(not(test))]
        {
            Self {
                session_ids: env_session_ids(&["AIDA_SESSION_ID", "CLAUDE_CODE_SESSION_ID"]),
                chain: live_ancestry(),
                session_leader: live_session_leader(),
            }
        }
    }

    /// The nearest agent harness above the calling process.
    pub(crate) fn agent_root(&self) -> Option<&ProcEntry> {
        self.chain
            .iter()
            .skip(1)
            .find(|p| is_agent_harness(&p.name, &p.cmd))
    }

    fn session_tokens(&self) -> Vec<String> {
        self.session_ids
            .iter()
            .map(|v| v.trim())
            .filter(|v| !v.is_empty())
            .map(|v| format!("session:{v}"))
            .collect()
    }

    /// What a RECORDER is: its session ids, the shell that ran it, and every
    /// ancestor up to (and including) its nearest agent harness. Above the
    /// harness is a different session — an agent launched from an advisor's
    /// tree must not inherit the advisor's identity. With no recognised
    /// harness the walk runs to the top, and the POSIX session leader is
    /// added: an unrecognised agent's shell calls share it.
    pub(crate) fn recorder_tokens(&self) -> Vec<String> {
        let mut out = self.session_tokens();
        let root = self.agent_root().map(|p| p.pid);
        for (i, p) in self.chain.iter().enumerate().skip(1) {
            if p.pid <= 1 {
                continue;
            }
            if i == 1 {
                push_unique(&mut out, p.author_token("shell"));
            }
            push_unique(&mut out, p.author_token("proc"));
            if Some(p.pid) == root {
                break;
            }
        }
        if root.is_none() {
            if let Some(leader) = self.session_leader.as_ref().filter(|l| l.pid > 1) {
                push_unique(&mut out, leader.author_token("sid"));
            }
        }
        out
    }

    /// BUG-1934: what a seat-grant PRESENTER is: every process in its
    /// ancestry, itself included, plus its POSIX session leader. Unlike
    /// [`Self::recorder_tokens`] the walk is NOT cut at the agent harness:
    /// the shell a grant was entered in sits above the harness it launched.
    /// Session ids and leases are left out: they are as copyable as the grant.
    // trace:BUG-1934 | ai:claude
    // BUG-2419: qualified with this process's pid namespace when it is not
    // the host's, so two sandboxes whose pid 2 started in the same jiffy do
    // not present the same `proc:2@linux-starttime:N`.
    // trace:BUG-2419 | ai:claude
    pub(crate) fn presenter_tokens(&self) -> Vec<String> {
        let mut out = Vec::new();
        for p in self.chain.iter().filter(|p| p.pid > 1) {
            if let Some(token) = p.presenter_token("proc") {
                push_unique(&mut out, token);
            }
        }
        if let Some(leader) = self.session_leader.as_ref().filter(|l| l.pid > 1) {
            if let Some(token) = leader.presenter_token("sid") {
                push_unique(&mut out, token);
            }
        }
        out
    }

    /// What a LAUNCH path leaves for the worker it claims for: only the
    /// claiming process itself, which an `exec` turns into the worker. The
    /// launcher's session ids, shell and harness are deliberately left out.
    pub(crate) fn launched_worker_tokens(&self) -> Vec<String> {
        self.chain
            .first()
            .filter(|p| p.pid > 1)
            .map(|me| vec![me.author_token("proc")])
            .unwrap_or_default()
    }

    /// What a CLAIMER leaves in the authorship ledger beyond its lease: its
    /// session ids, the claiming process itself, the shell that ran the
    /// claim, and its agent root — the nearest agent harness, vendor-neutral
    /// — or, with no recognised harness, its POSIX session leader. Both
    /// outlive the shell that took the lease, so the claimer stays
    /// identifiable after `cd`, a new shell, or lease release. Launch paths
    /// use [`Self::launched_worker_tokens`] instead.
    pub(crate) fn claimer_tokens(&self) -> Vec<String> {
        let mut out = self.session_tokens();
        if let Some(me) = self.chain.first().filter(|p| p.pid > 1) {
            push_unique(&mut out, me.author_token("proc"));
        }
        if let Some(shell) = self.chain.get(1).filter(|p| p.pid > 1) {
            push_unique(&mut out, shell.author_token("shell"));
        }
        match self.agent_root() {
            Some(root) => push_unique(&mut out, root.author_token("proc")),
            None => {
                if let Some(leader) = self.session_leader.as_ref().filter(|l| l.pid > 1) {
                    push_unique(&mut out, leader.author_token("sid"));
                }
            }
        }
        out
    }
}

/// The live ancestry of this process, nearest first, including itself.
/// Walks one pid at a time — a single-pid refresh per ancestor, never a
/// process-table scan (the BUG-613 hotspot pattern) — so the cost is the
/// depth of the tree, not its size. (Compiled under `cfg(test)` too, for the
/// BUG-1934 grant-presenter fallback only; see `seat_authority`.)
pub(crate) fn live_ancestry() -> Vec<ProcEntry> {
    use sysinfo::{ProcessRefreshKind, System, UpdateKind};
    let mut out = Vec::new();
    let mut cur = sysinfo::Pid::from_u32(std::process::id());
    let mut seen = std::collections::HashSet::new();
    let mut sys = System::new();
    while seen.insert(cur) {
        // trace:STORY-4484 | ai:claude — reads /proc/<pid> only; the plural walks all of /proc.
        sys.refresh_process_specifics(cur, ProcessRefreshKind::new().with_cmd(UpdateKind::Always));
        let Some(proc) = sys.process(cur) else { break };
        out.push(ProcEntry {
            pid: cur.as_u32(),
            name: proc.name().to_string(),
            cmd: proc.cmd().to_vec(),
            start: aida_core::liveness::process_start_identity(cur.as_u32()),
        });
        let Some(parent) = proc.parent() else { break };
        if parent == sysinfo::Pid::from_u32(1) || parent == cur {
            break;
        }
        cur = parent;
    }
    out
}

// trace:TASK-4292 | ai:codex
#[cfg(test)]
pub(super) fn plain_terminal_ancestry(
    pid: u32,
    leader: u32,
    observe: impl Fn(u32) -> Option<super::kernel_deps::ProcessObservation>,
) -> bool {
    plain_terminal_ancestry_why(pid, leader, observe).is_ok()
}

// Same walk; the error names an AIDA program in the ancestry when that is why.
// trace:BUG-2953 | ai:claude
pub(super) fn plain_terminal_ancestry_why(
    mut pid: u32,
    leader: u32,
    observe: impl Fn(u32) -> Option<super::kernel_deps::ProcessObservation>,
) -> Result<(), Option<String>> {
    let mut found = false;
    let mut seen = std::collections::HashSet::from([pid]);
    while let Some((parent, name, cmd, exe)) = observe(pid) {
        let runner = |arg: &str| {
            let bare = arg.rsplit('/').next().unwrap_or_default();
            bare == "aida" || bare.starts_with("aida-") || bare.starts_with("aida_")
        };
        let Some(program) = cmd.first().filter(|arg| !arg.is_empty()) else {
            return Err(None);
        };
        let parents = [program.as_str(), name.trim_end()];
        let exe = exe.as_deref();
        let exe_name = exe.and_then(|path| path.rsplit('/').next());
        if name.trim_end().is_empty()
            || is_agent_harness(name.trim_end(), &cmd)
            || exe.is_some_and(is_harness_command)
            || (seen.len() > 1
                && parents
                    .into_iter()
                    .chain(exe_name)
                    .any(|name| runner(name) || !plain_parent_args(name, &cmd[1..], runner)))
        {
            let mut names = parents.into_iter().chain(exe_name);
            let aida = names.find(|name| seen.len() > 1 && runner(name));
            return Err(aida.map(str::to_owned));
        }
        if pid == 1 {
            return if found && parent == 0 {
                Ok(())
            } else {
                Err(None)
            };
        }
        if parent == 0 || seen.len() >= 256 || !seen.insert(parent) {
            return Err(None);
        }
        found |= parent == leader;
        pid = parent;
    }
    Err(None)
}

fn plain_parent_args(program: &str, args: &[String], runner: impl Fn(&str) -> bool) -> bool {
    let shells = ["sh", "bash", "dash", "ash", "zsh", "ksh", "ksh93", "fish"];
    let program = bare_command(program);
    let shell = program.strip_prefix('-').unwrap_or(&program);
    let version_suffix = |c: char| c.is_ascii_digit() || c == '.';
    if !shells.contains(&shell) {
        // trace:TASK-4292 | ai:codex
        let python = program
            .strip_suffix('t')
            .filter(|name| name.as_bytes().last().is_some_and(u8::is_ascii_digit))
            .unwrap_or(&program);
        if python.trim_end_matches(version_suffix) == "python" {
            return args.first().is_some_and(|script| {
                script.strip_prefix("/usr/bin/").is_some_and(|name| {
                    !matches!(name, "" | "." | "..") && !name.contains('/') && !runner(name)
                })
            });
        }
        let interpreters = [
            "node", "nodejs", "bun", "deno", "perl", "ruby", "php", "lua", "tclsh", "expect",
        ];
        let runtime = program.trim_end_matches(version_suffix);
        let name = runtime.strip_suffix('-').unwrap_or(runtime);
        return !interpreters.contains(&name) || (name != runtime && runtime == program);
    }
    let short_flags = b"abefhiklmnptuvxBCHPT";
    let option = |arg: &str| match arg {
        "--noprofile" | "--norc" | "--posix" | "--login" => true,
        _ => arg.strip_prefix(['-', '+']).is_some_and(|flags| {
            !flags.is_empty() && flags.bytes().all(|flag| short_flags.contains(&flag))
        }),
    };
    match args {
        [flag, command] if flag == "-c" => {
            let mut words = command.split([' ', '\t']).filter(|word| !word.is_empty());
            let path = words.next().unwrap_or_default();
            let literal = path
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"/._-".contains(&b));
            let command_shell = path.rsplit('/').next().unwrap_or_default();
            literal
                && shells.contains(&command_shell)
                // Preserve the refusal when an existing shell names ksh93.
                && (command_shell != "ksh93" || shell == "ksh93")
                && words.all(option)
        }
        [script, ..] if !script.is_empty() && !script.starts_with(['-', '+']) => !runner(script),
        _ => args.iter().all(|arg| option(arg)),
    }
}

// trace:TASK-4292 | ai:codex
#[test]
fn task_4292_checks_plain_terminal_chains() {
    #[cfg(unix)]
    use std::os::unix::ffi::OsStrExt;

    let legacy = [
        ("herdr|server;bash", true),
        ("/usr/bin/python3|/usr/bin/terminator;bash", true),
        (
            "ghostty;/bin/sh|-c|/bin/bash --posix;/bin/bash|--posix",
            true,
        ),
        ("nodejs|aida_runner.js;bash", false),
        ("nodejs|/opt/x/other.js;bash", false),
        ("deno|eval|CODE;bash", false),
        ("node;bash", false),
        ("python3|script.py;bash", false),
        ("python3|/home/u/script.py;bash", false),
        ("python3|/usr/bin/../../tmp/x.py;bash", false),
        ("perl|/usr/bin/x;bash", false),
        ("sh|-c|/bin/ksh93", false),
    ];
    let observed = [
        ("myrunner", "/usr/bin/node", "myrunner", false),
        ("nodejs", "", "custom", false),
        ("worker", "/usr/bin/python3.12", "custom|/opt/app.py", false),
        (
            "terminator",
            "/usr/bin/python3.12",
            "/usr/bin/python3|/usr/bin/terminator",
            true,
        ),
        ("ghostty", "/usr/bin/ghostty", "ghostty", true),
        ("herdr", "/usr/bin/herdr", "herdr|server", true),
        ("herdr", "/usr/bin/herdr (deleted)", "herdr|server", true),
        ("bash", "/usr/bin/bash", "-bash", true),
        ("sh", "/usr/bin/dash", "sh|-c|/bin/bash --posix", true),
        (
            "worker",
            "/home/u/.local/share/claude/versions/2.1.310",
            "worker",
            false,
        ),
        (
            "worker",
            "/home/u/.local/share/claude/versions/2.1.310 (deleted)",
            "worker",
            false,
        ),
        ("worker", "/usr/local/bin/codex", "worker", false),
        ("worker", "/opt/agy", "worker", false),
        (
            "worker",
            "/usr/bin/python3.13t",
            "worker|/opt/app.py",
            false,
        ),
        (
            "terminator",
            "/usr/bin/python3.13t",
            "python3.13t|/usr/bin/terminator",
            true,
        ),
        ("worker", "/bin/ksh93", "worker|/opt/aida-runner", false),
        ("ksh93", "/bin/ksh93", "-ksh93", true),
        ("ksh93", "/bin/ksh93", "ksh93|-c|/bin/ksh93", true),
        ("ksh93", "/bin/ksh93", "ksh93|-c|/bin/ksh93 extra", false),
        ("ghostty", "/opt/claude-notes/bin/ghostty", "ghostty", true),
    ];
    let observed = observed.map(|(comm, exe, argv, ok)| (comm, Path::new(exe), argv, ok));
    #[cfg(unix)]
    let observed = observed.into_iter().chain(
        [b"/opt/\xff/bin/codex".as_slice(), b"/opt/\xff/bin/node"].map(|exe| {
            (
                "worker",
                Path::new(std::ffi::OsStr::from_bytes(exe)),
                "worker",
                false,
            )
        }),
    );
    let legacy = legacy.map(|(argv, ok)| ("", Path::new(""), argv, ok));
    for (comm, exe, terminal, accepted) in legacy.into_iter().chain(observed) {
        let chain = format!("init;{terminal};aida");
        let chain: Vec<_> = chain.split(';').collect();
        let pid = chain.len() as u32;
        let actual = plain_terminal_ancestry(pid, pid - 1, |pid| {
            let args = chain[pid as usize - 1].split('|');
            let (name, exe) = if pid == 2 && !comm.is_empty() {
                (comm, exe)
            } else {
                (args.clone().next().unwrap(), Path::new(""))
            };
            let exe = super::kernel_deps::process_exe_path(exe);
            Some((pid - 1, name.into(), args.map(str::to_owned).collect(), exe))
        });
        assert_eq!(actual, accepted, "{terminal} with executable {exe:?}");
    }

    // trace:TASK-4292 | ai:codex
    for (exe, accepted) in [("/opt/worker", true), ("/opt/codex", false)] {
        assert_eq!(
            plain_terminal_ancestry(4, 3, |pid| {
                let name = ["init", "worker", "bash", "aida"][pid as usize - 1];
                let exe = (pid == 2).then(|| exe.to_owned());
                Some((pid - 1, name.into(), vec![name.into()], exe))
            }),
            accepted,
            "ancestor above the session leader: {exe}"
        );
    }
}

// trace:TASK-4292 | ai:codex
#[cfg(test)]
#[cfg(target_os = "linux")]
#[test]
fn task_4292_gate_reads_live_executable_path() {
    use super::kernel_deps::observe_parent;
    use std::io::{BufRead, BufReader, Write};
    use std::os::unix::process::CommandExt;
    use std::process::{Command, Stdio};
    use std::sync::mpsc;
    use std::time::Duration;

    let root = tempfile::tempdir().unwrap();
    let parent = std::process::id();
    for (directory, accepted) in [("ordinary/versions", true), ("claude/versions", false)] {
        let directory = root.path().join(directory);
        std::fs::create_dir_all(&directory).unwrap();
        let exe = directory.join("2.1.310");
        std::fs::copy("/bin/sh", &exe).unwrap();
        let mut child = Command::new(&exe)
            .arg0("sh")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let mut stdin = child.stdin.take().unwrap();
        let stdout = child.stdout.take().unwrap();
        let (send, receive) = mpsc::channel();
        let reader = std::thread::Builder::new().spawn(move || {
            let mut line = String::new();
            let result = BufReader::new(stdout).read_line(&mut line).map(|_| line);
            let _ = send.send(result);
        });
        let ready = (|| -> anyhow::Result<()> {
            reader?;
            stdin.write_all(b"echo ready\n")?;
            let line = receive.recv_timeout(Duration::from_secs(60))??;
            anyhow::ensure!(line == "ready\n", "unexpected shell output: {line:?}");
            Ok(())
        })();
        if let Err(error) = ready {
            let _ = child.kill();
            drop(stdin);
            let _ = child.wait();
            panic!("shell {exe:?} failed readiness handshake: {error}");
        }
        let actual = plain_terminal_ancestry(u32::MAX, child.id(), |pid| match pid {
            // Keep the rest of the chain independent of the test runner.
            u32::MAX => Some((child.id(), "aida".into(), vec!["aida".into()], None)),
            pid if pid == parent => Some((1, "bash".into(), vec!["bash".into()], None)),
            1 => Some((0, "init".into(), vec!["init".into()], None)),
            pid => observe_parent(pid),
        });
        drop(stdin);
        assert!(child.wait().unwrap().success());
        assert_eq!(actual, accepted, "live executable {exe:?}");
    }
}

/// The leader of this process's POSIX session (`getsid(0)`).
pub(crate) fn live_session_leader() -> Option<ProcEntry> {
    #[cfg(unix)]
    {
        // SAFETY: getsid(0) only reads the calling process's session id.
        let sid = unsafe { libc::getsid(0) };
        let pid = u32::try_from(sid).ok().filter(|p| *p > 1)?;
        Some(ProcEntry {
            pid,
            start: aida_core::liveness::process_start_identity(pid),
            ..ProcEntry::default()
        })
    }
    #[cfg(not(unix))]
    {
        None
    }
}

/// The identity tokens a lease binds: its id, the shell that created it, its
/// hosted agent process, and the agent conversation its manifest recorded.
///
/// BUG-2419: each process token is qualified with the pid namespace the lease
/// recorded it in (`creator_pid_ns` / `active_pid_ns`), never the reader's:
/// a same-sandbox self-approval still matches, a lease from another
/// namespace never matches by equal pid and start, and a lease with no
/// recorded origin contributes no process token at all.
// trace:BUG-2419 | ai:claude
pub(crate) fn lease_tokens(lease: &SessionLease, manifest_session: Option<&str>) -> Vec<String> {
    let mut out = vec![format!("lease:{}", lease.id)];
    if let Some(pid) = lease.creator_pid {
        out.extend(lease_process_token(
            "shell",
            pid,
            lease.creator_pid_start_time.as_deref(),
            lease.creator_pid_ns.as_deref(),
        ));
    }
    if let Some(pid) = lease.active_pid {
        out.extend(lease_process_token(
            "proc",
            pid,
            lease.active_pid_start_time.as_deref(),
            lease.active_pid_ns.as_deref(),
        ));
    }
    if let Some(id) = manifest_session.map(str::trim).filter(|s| !s.is_empty()) {
        out.push(format!("session:{id}"));
    }
    out
}

fn manifest_session_id(project_root: &Path, lease: &SessionLease) -> Option<String> {
    let root = lease
        .parent_project_root
        .clone()
        .unwrap_or_else(|| project_root.to_path_buf());
    crate::session_manifest::load(&crate::session_manifest::manifest_path(&root, &lease.id))
        .ok()
        .and_then(|m| m.claude_session_id)
}

/// Is `lease` bound to a process acting from `dirs` with `AIDA_SESSION_ID`
/// `session_id` — working inside its worktree, or carrying its id?
fn lease_bound_by_context(
    lease: &SessionLease,
    dirs: &[PathBuf],
    session_id: Option<&str>,
) -> bool {
    let in_worktree = dirs.iter().any(|d| crate::lease_covers_cwd(lease, d));
    let carries_id = session_id
        .map(str::trim)
        .filter(|s| s.len() >= 8)
        .is_some_and(|s| lease.id.starts_with(s) || s.starts_with(&lease.id));
    in_worktree || carries_id
}

/// BUG-1918: the identity of the process recording a review — what it is
/// (session ids, ancestry) plus the leases its context binds it to.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct RecorderIdentity {
    pub(crate) tokens: Vec<String>,
}

impl RecorderIdentity {
    /// Resolve the current process's identity against `leases`. Leases bind
    /// by the process's actual cwd, never by the project root it names: a
    /// recorder elsewhere is not bound to every main-checkout lease. (One
    /// whose cwd IS the main checkout still is; harness leases there do not
    /// author, see [`is_authoring_lease`].)
    // trace:BUG-2199 | ai:claude
    pub(crate) fn current(leases: &[SessionLease]) -> Self {
        let dirs: Vec<PathBuf> = std::env::current_dir()
            .ok()
            .into_iter()
            .map(|p| p.canonicalize().unwrap_or(p))
            .collect();
        let session_id = std::env::var("AIDA_SESSION_ID").ok();
        Self::with_context(
            IdentitySource::live().recorder_tokens(),
            leases,
            &dirs,
            session_id.as_deref(),
        )
    }

    /// Pure core of [`Self::current`]: `base` tokens plus a `lease:` token
    /// for every lease the context binds.
    pub(crate) fn with_context(
        base: Vec<String>,
        leases: &[SessionLease],
        dirs: &[PathBuf],
        session_id: Option<&str>,
    ) -> Self {
        let mut tokens = base;
        for lease in leases {
            if lease_bound_by_context(lease, dirs, session_id) {
                push_unique(&mut tokens, format!("lease:{}", lease.id));
            }
        }
        Self { tokens }
    }
}

// ── Authorship ──────────────────────────────────────────────────────────────

/// Is `lease` an authoring (implementer/claim) lease? Review leases and
/// PR-scoped leases belong to reviewers and never are; nor is a generic
/// `harness-worktree` lease, which names no spec — it authors only the branch
/// it works on (see [`is_work_lease`]).
// trace:BUG-2199 | ai:claude
pub(crate) fn is_authoring_lease(lease: &SessionLease) -> bool {
    is_work_lease(lease)
        && !lease
            .scope
            .trim()
            .eq_ignore_ascii_case(crate::worktree_lease::HARNESS_WORKTREE_SCOPE)
}

/// Is `lease` doing (non-review) work on its branch? An authoring lease, or a
/// generic `harness-worktree` lease — whose authorship is its branch alone.
// trace:BUG-2199 | ai:claude
fn is_work_lease(lease: &SessionLease) -> bool {
    let scope = lease.scope.trim();
    !lease.review_verb && !scope.is_empty() && !scope.to_ascii_uppercase().starts_with("PR-")
}

/// One durable authorship record: who took an authoring lease on `scope`.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(crate) struct AuthorshipRecord {
    pub(crate) scope: String,
    pub(crate) lease_id: String,
    #[serde(default)]
    pub(crate) branch: String,
    #[serde(default)]
    pub(crate) tokens: Vec<String>,
    pub(crate) recorded_at: String,
    /// STORY-1662: the authority a launcher started this lease's worker
    /// with, when the launch path records it. Absent on ordinary records.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) launch: Option<LaunchAuthority>,
}

/// STORY-1662: the seat and grant a launched worker ran with, and why. An
/// audit reads it to see that a granted launcher's implementer child ran
/// at baseline (`grant = "baseline"`) rather than under a delegated grant.
// trace:STORY-1662 | ai:claude
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(crate) struct LaunchAuthority {
    pub(crate) seat: String,
    /// The child grant id, or `baseline` for an ungranted child.
    pub(crate) grant: String,
    pub(crate) reason: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) detail: Option<String>,
}

fn ledger_path(project_root: &Path) -> PathBuf {
    crate::main_worktree_root_from(project_root)
        .join(".aida")
        .join(LEDGER_FILE)
}

/// Append a durable authorship record for `lease` when it is an authoring
/// lease. The record carries the lease's own tokens plus the CLAIMING
/// process's identity ([`IdentitySource::claimer_tokens`]: session ids, the
/// claiming process and shell, and its vendor-neutral agent root or POSIX
/// session leader), so the claimer stays identifiable after the lease (and
/// the shell that took it) are gone. A failed write never blocks taking the
/// lease, but it is surfaced — a warning on stderr and an
/// `authorship-ledger` gate event — because the claimer is then
/// identifiable only while the lease lives.
pub(crate) fn record_authoring_lease(project_root: &Path, lease: &SessionLease) {
    if is_launching() {
        // A launch path claims FOR a worker: record the worker, never the
        // launcher (its session ids, shell and harness), so the advisor or
        // orchestrator that launched it can still review its PR.
        append_authorship_as(
            project_root,
            lease,
            IdentitySource::live().launched_worker_tokens(),
            false,
            None,
        );
    } else {
        append_authorship(project_root, lease, IdentitySource::live().claimer_tokens());
    }
}

thread_local! {
    static LAUNCHING: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// BUG-1918: run `f` — the claim of a TRUE hand-off (`aida agent new`,
/// `aida queue work` and `aida session start --launch`, each of which starts
/// the worker itself) — so the authorship ledger records the WORKER the lease
/// is for, not the launcher. Never wrap a claim the caller works itself
/// (`aida worktree add` / `enter`, `do-guided`): that would drop the author's
/// own identity from the ledger.
///
/// Every launch path must also bind the worker it starts: export
/// [`WORKER_SESSION_ENV`] = lease id into the worker's environment
/// ([`export_worker_session_env`] before an `exec`, [`bind_worker_env`] on a
/// spawned `Command`), and record a spawned (not `exec`'d) worker's process
/// with [`record_launched_worker`]. An `exec`'d worker keeps the claiming
/// process's pid and start identity, which the claim already recorded.
// trace:BUG-1918 | ai:claude
pub(crate) fn as_launcher<R>(f: impl FnOnce() -> R) -> R {
    struct Reset(bool);
    impl Drop for Reset {
        fn drop(&mut self) {
            LAUNCHING.with(|l| l.set(self.0));
        }
    }
    let _reset = Reset(LAUNCHING.with(|l| l.replace(true)));
    f()
}

fn is_launching() -> bool {
    LAUNCHING.with(std::cell::Cell::get)
}

/// The environment variable a launched worker carries its lease id in. Every
/// authorship record holds `session:<lease-id>`, so a worker that keeps this
/// variable is its lease's author wherever it later runs from.
pub(crate) const WORKER_SESSION_ENV: &str = "AIDA_SESSION_ID";

/// BUG-1918: bind a worker about to be `exec`'d from this process to its
/// lease (see [`as_launcher`]).
// trace:BUG-1918 | ai:claude
pub(crate) fn export_worker_session_env(lease_id: &str) {
    std::env::set_var(WORKER_SESSION_ENV, lease_id);
}

/// BUG-1918: bind a worker spawned by `command` to its lease (see
/// [`as_launcher`]).
// trace:BUG-1918 | ai:claude
pub(crate) fn bind_worker_env(command: &mut std::process::Command, lease_id: &str) {
    command.env(WORKER_SESSION_ENV, lease_id);
}

/// BUG-1918: record a spawned worker's process (`pid` plus its kernel start
/// identity) as an author of lease `lease_id`, so it stays bound after it
/// leaves the worktree or the lease is released, even if it drops
/// [`WORKER_SESSION_ENV`].
// trace:BUG-1918 | ai:claude
pub(crate) fn record_launched_worker(project_root: &Path, lease_id: &str, pid: u32) {
    let start = aida_core::liveness::process_start_identity(pid);
    record_lease_identity(
        project_root,
        lease_id,
        &[author_process_token("proc", pid, start.as_deref())],
    );
}

/// BUG-1918: append a further authorship record for lease `lease_id` once a
/// launcher learns who actually WORKS it — the worker's process
/// (`active_pid`) or agent session id stamped on the lease/manifest after
/// the claim. Without it the ledger names only the launcher, and a released
/// lease's worker could later approve its own work.
pub(crate) fn record_lease_identity(project_root: &Path, lease_id: &str, extra: &[String]) {
    let main = crate::main_worktree_root_from(project_root);
    let Some(lease) = crate::list_leases(project_root)
        .into_iter()
        .chain(crate::list_leases(&main))
        .find(|l| l.id == lease_id)
    else {
        return;
    };
    // A stamp names the worker, never the lease's creating shell: on a
    // launch path that shell is the launcher's. A claim from the worker's
    // own shell already recorded it at claim time.
    append_authorship_as(project_root, &lease, extra.to_vec(), false, None);
}

/// STORY-1662: append a record for lease `lease_id` noting the authority its
/// launched worker runs with. Like [`record_lease_identity`] it names the
/// lease's own tokens and never the launcher's shell, so it adds no author.
// trace:STORY-1662 | ai:claude
pub(crate) fn record_launch_authority(
    project_root: &Path,
    lease_id: &str,
    launch: LaunchAuthority,
) {
    let main = crate::main_worktree_root_from(project_root);
    let Some(lease) = crate::list_leases(project_root)
        .into_iter()
        .chain(crate::list_leases(&main))
        .find(|l| l.id == lease_id)
    else {
        return;
    };
    append_authorship_as(project_root, &lease, Vec::new(), false, Some(launch));
}

fn append_authorship(project_root: &Path, lease: &SessionLease, extra: Vec<String>) {
    append_authorship_as(project_root, lease, extra, true, None);
}

/// STORY-2254: record a detached worker (`pid` with REQUIRED start `start`)
/// as an author of lease `lease_id`, strictly: a missing or non-work lease,
/// or a ledger append that does not persist, is an error rather than the
/// warning [`record_launched_worker`] gives. The ledger is re-read to confirm
/// the record landed.
// trace:STORY-2254 | ai:claude
pub(crate) fn record_detached_worker_strict(
    project_root: &Path,
    lease_id: &str,
    pid: u32,
    start: &str,
) -> anyhow::Result<()> {
    anyhow::ensure!(!start.is_empty(), "worker start identity is required");
    let main = crate::main_worktree_root_from(project_root);
    let lease = crate::list_leases(project_root)
        .into_iter()
        .chain(crate::list_leases(&main))
        .find(|l| l.id == lease_id)
        .ok_or_else(|| {
            anyhow::anyhow!("lease {lease_id} is not visible; cannot record its worker")
        })?;
    anyhow::ensure!(
        is_work_lease(&lease),
        "lease {lease_id} is not a work lease; cannot record its worker"
    );
    // A pid read inside a sandbox's pid namespace is qualified with it.
    // trace:TASK-2799 | ai:claude
    let token = author_process_token("proc", pid, Some(start));
    let record = authorship_record(project_root, &lease, vec![token.clone()], false, None);
    let path = ledger_path(project_root);
    append_record(&path, &record).map_err(|e| {
        anyhow::anyhow!(
            "could not record the worker of {} in {}: {e}",
            record.scope,
            path.display()
        )
    })?;
    anyhow::ensure!(
        load_ledger(project_root)
            .iter()
            .any(|r| r.lease_id == lease_id && r.tokens.contains(&token)),
        "the worker authorship record for lease {lease_id} did not persist"
    );
    Ok(())
}

fn authorship_record(
    project_root: &Path,
    lease: &SessionLease,
    extra: Vec<String>,
    with_creator_shell: bool,
    launch: Option<LaunchAuthority>,
) -> AuthorshipRecord {
    let mut tokens = lease_tokens(lease, manifest_session_id(project_root, lease).as_deref());
    if !with_creator_shell {
        tokens.retain(|t| !t.starts_with("shell:"));
    }
    // A worker launched for the lease carries its id as `AIDA_SESSION_ID`.
    push_unique(&mut tokens, format!("session:{}", lease.id));
    for t in extra {
        push_unique(&mut tokens, t);
    }
    AuthorshipRecord {
        scope: lease.scope.trim().to_string(),
        lease_id: lease.id.clone(),
        branch: lease.branch.clone(),
        tokens,
        recorded_at: chrono::Utc::now().to_rfc3339(),
        launch,
    }
}

/// `with_creator_shell`: whether the lease's creating shell is part of the
/// author's identity — not on a launch path, where it is the launcher's.
fn append_authorship_as(
    project_root: &Path,
    lease: &SessionLease,
    extra: Vec<String>,
    with_creator_shell: bool,
    launch: Option<LaunchAuthority>,
) {
    // Harness leases are recorded too: their branch still names an author.
    // trace:BUG-2199 | ai:claude
    if !is_work_lease(lease) {
        return;
    }
    let record = authorship_record(project_root, lease, extra, with_creator_shell, launch);
    let path = ledger_path(project_root);
    if let Err(e) = append_record(&path, &record) {
        let message = format!(
            "could not record who claimed {} in {} ({e}); review independence for this work \
             is checked only while its lease is live",
            record.scope,
            path.display()
        );
        eprintln!("  warning: {message}");
        crate::events::record_gate_held(
            project_root,
            crate::events::GATE_AUTHORSHIP_LEDGER,
            Some(record.scope.clone()),
            None,
            &message,
        );
    }
}

fn append_record(path: &Path, record: &AuthorshipRecord) -> std::io::Result<()> {
    use std::io::Write;
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let line = serde_json::to_string(record).map_err(std::io::Error::other)?;
    let mut f = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)?;
    // TASK-1968: the record and its newline go out as ONE write. `writeln!`
    // on an unbuffered File may issue two, and two concurrent appenders then
    // interleave as `A B \n \n` — two records fused on one line.
    // trace:TASK-1968 | ai:claude
    f.write_all(format!("{line}\n").as_bytes())
}

/// Every parseable record in the authorship ledger.
pub(crate) fn load_ledger(project_root: &Path) -> Vec<AuthorshipRecord> {
    load_ledger_checked(project_root).0
}

/// The authorship ledger's parseable records, plus a warning when it is
/// missing, unreadable, or has malformed lines — authors it would have named
/// are then identified only while their leases live.
pub(crate) fn load_ledger_checked(project_root: &Path) -> (Vec<AuthorshipRecord>, Option<String>) {
    let path = ledger_path(project_root);
    let body = match std::fs::read_to_string(&path) {
        Ok(body) => body,
        Err(e) => {
            return (
                Vec::new(),
                Some(format!(
                    "the authorship ledger {} could not be read ({e}); authors are identified \
                     only from live leases",
                    path.display()
                )),
            )
        }
    };
    let mut bad = 0usize;
    let records = body
        .lines()
        .filter(|l| !l.trim().is_empty())
        .filter_map(|l| {
            let parsed = serde_json::from_str(l).ok();
            bad += usize::from(parsed.is_none());
            parsed
        })
        .collect();
    let warning = (bad > 0).then(|| {
        format!(
            "{bad} malformed line(s) in the authorship ledger {} were skipped; the authors \
             they recorded are identified only while their leases live",
            path.display()
        )
    });
    (records, warning)
}

/// The author sessions a MERGE decision judges (the C2 author rule, for
/// every caller: ship, drain, burndown, release, land and each train car),
/// from ONE checked read of the authorship ledger. `Err(why)` when the
/// ledger is missing, unreadable, or has malformed lines: a merge decision
/// never falls back to live leases alone, since an author whose lease was
/// released would vanish (promotion 23 review F2). `spec_ids` empty means
/// the fail-closed every-author set, as [`all_author_sessions`].
// trace:STORY-2905 trace:STORY-2903 | ai:claude
pub(crate) fn author_sessions_checked(
    project_root: &Path,
    spec_ids: &[String],
    head_branch: Option<&str>,
) -> Result<Vec<crate::gate::ship::AuthorSession>, String> {
    let (ledger, untrusted) = load_ledger_checked(project_root);
    if let Some(why) = untrusted {
        return Err(why);
    }
    Ok(if spec_ids.is_empty() {
        all_author_sessions_from(project_root, &ledger, head_branch)
    } else {
        author_sessions(
            &visible_leases(project_root),
            &ledger,
            spec_ids,
            head_branch,
            |l| manifest_session_id(project_root, l),
        )
    })
}

/// Print [`load_ledger_checked`]'s warning, if any, to stderr.
pub(crate) fn warn_on_ledger_read(project_root: &Path) {
    if let (_, Some(warning)) = load_ledger_checked(project_root) {
        eprintln!("  warning: {warning}");
    }
}

/// Is `lease` an authoring lease scoped to one of `spec_ids`?
pub(crate) fn is_authoring_lease_for(lease: &SessionLease, spec_ids: &[String]) -> bool {
    is_authoring_lease(lease) && scope_in(&lease.scope, spec_ids)
}

fn scope_in(scope: &str, spec_ids: &[String]) -> bool {
    let scope = scope.trim();
    !scope.is_empty()
        && spec_ids
            .iter()
            .any(|id| scope.eq_ignore_ascii_case(id.trim()))
}

fn branch_is(branch: &str, head_branch: Option<&str>) -> bool {
    head_branch
        .map(str::trim)
        .is_some_and(|b| !b.is_empty() && branch.trim() == b)
}

/// The author sessions of the work under review: every authoring lease (live,
/// or durably recorded in the ledger) scoped to one of `spec_ids` or working
/// on `head_branch`.
pub(crate) fn author_sessions(
    leases: &[SessionLease],
    ledger: &[AuthorshipRecord],
    spec_ids: &[String],
    head_branch: Option<&str>,
    manifest_session: impl Fn(&SessionLease) -> Option<String>,
) -> Vec<crate::gate::ship::AuthorSession> {
    let mut out: Vec<crate::gate::ship::AuthorSession> = Vec::new();
    for lease in leases {
        if is_authoring_lease_for(lease, spec_ids)
            || (is_work_lease(lease) && branch_is(&lease.branch, head_branch))
        {
            let mut tokens = lease_tokens(lease, manifest_session(lease).as_deref());
            // The claim record says whether the creating shell is the
            // author's (a claim) or a launcher's (`agent new`, `session
            // start --launch`). With no record, it counts: fail closed.
            // trace:BUG-1918 | ai:claude
            if ledger.iter().any(|r| r.lease_id == lease.id) {
                tokens.retain(|t| !t.starts_with("shell:"));
            }
            out.push(crate::gate::ship::AuthorSession {
                label: format!("lease {} on {}", lease.id, lease.scope),
                tokens,
            });
        }
    }
    for rec in ledger {
        if scope_in(&rec.scope, spec_ids) || branch_is(&rec.branch, head_branch) {
            out.push(crate::gate::ship::AuthorSession {
                label: format!("lease {} on {} (claim record)", rec.lease_id, rec.scope),
                tokens: rec.tokens.clone(),
            });
        }
    }
    out
}

/// [`author_sessions`] read from `project_root`'s lease store (and its main
/// worktree's) and authorship ledger.
pub(crate) fn author_sessions_at(
    project_root: &Path,
    spec_ids: &[String],
    head_branch: Option<&str>,
) -> Vec<crate::gate::ship::AuthorSession> {
    author_sessions(
        &visible_leases(project_root),
        &load_ledger(project_root),
        spec_ids,
        head_branch,
        |l| manifest_session_id(project_root, l),
    )
}

/// BUG-1918: the fail-closed author set, used when the work under review
/// maps to no spec — every live authoring lease and every authorship-ledger
/// record, whatever it claimed, plus any work lease or record on
/// `head_branch`. A generic `harness-worktree` lease or record names no spec,
/// so it counts only on `head_branch` (the stale main-checkout ones do not).
// trace:BUG-2199 | ai:claude
pub(crate) fn all_author_sessions(
    project_root: &Path,
    head_branch: Option<&str>,
) -> Vec<crate::gate::ship::AuthorSession> {
    all_author_sessions_from(project_root, &load_ledger(project_root), head_branch)
}

/// [`all_author_sessions`] over an already-read `ledger`.
fn all_author_sessions_from(
    project_root: &Path,
    ledger: &[AuthorshipRecord],
    head_branch: Option<&str>,
) -> Vec<crate::gate::ship::AuthorSession> {
    let leases: Vec<SessionLease> = visible_leases(project_root)
        .into_iter()
        .filter(is_work_lease)
        .collect();
    let mut ids: Vec<String> = leases
        .iter()
        .map(|l| l.scope.trim().to_string())
        .chain(ledger.iter().map(|r| r.scope.trim().to_string()))
        .filter(|s| !s.eq_ignore_ascii_case(crate::worktree_lease::HARNESS_WORKTREE_SCOPE))
        .collect();
    ids.sort();
    ids.dedup();
    author_sessions(&leases, ledger, &ids, head_branch, |l| {
        manifest_session_id(project_root, l)
    })
}

/// Every lease visible from `project_root` and its main worktree,
/// deduplicated by id.
pub(crate) fn visible_leases(project_root: &Path) -> Vec<SessionLease> {
    let main = crate::main_worktree_root_from(project_root);
    let mut seen = std::collections::HashSet::new();
    crate::list_leases(&main)
        .into_iter()
        .chain(crate::list_leases(project_root))
        .filter(|l| seen.insert(l.id.clone()))
        .collect()
}

// ── Human-review receipts ──────────────────────────────────────────────────

/// BUG-1918: a durable record, in the user's AIDA home, that a human passed
/// the human-at-TTY floor when recording an approval of `sha`.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(crate) struct HumanReviewReceipt {
    // trace:STORY-2696 | ai:codex
    #[serde(default = "super::review_verdict::carry_eligible_default")]
    pub(crate) carry_eligible: bool,
    pub(crate) id: String,
    pub(crate) sha: String,
    pub(crate) subject: String,
    pub(crate) recorded_at: String,
    /// The recorder's identity tokens when the human approved. The ship gate
    /// checks THIS copy against the author sessions, not the verdict's.
    #[serde(default)]
    pub(crate) identity: Vec<String>,
    /// STORY-1655: the approval was a solo-human self-approval. The ship gate
    /// honours a solo attestation only when its receipt says so too.
    // trace:STORY-1655 | ai:claude
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub(crate) solo_human: bool,
}

fn receipt_dir() -> Option<PathBuf> {
    crate::gate::kernel_deps::aida_home_dir().map(|h| h.join(".aida").join(RECEIPT_DIR))
}

fn receipt_path(dir: &Path, id: &str) -> Option<PathBuf> {
    uuid::Uuid::parse_str(id).ok()?;
    Some(dir.join(format!("{id}.json")))
}

/// Write a receipt for a human-at-TTY approval of `sha` on `subject` by a
/// recorder with `identity`; returns its id. `solo_human` marks a solo-human
/// self-approval (STORY-1655).
pub(crate) fn write_human_receipt(
    sha: &str,
    subject: &str,
    identity: &[String],
    solo_human: bool,
    carry_eligible: bool,
) -> anyhow::Result<String> {
    let dir = receipt_dir().ok_or_else(|| anyhow::anyhow!("cannot locate the AIDA home"))?;
    write_human_receipt_policy(&dir, sha, subject, identity, solo_human, carry_eligible)
}

pub(crate) fn write_human_receipt_in(
    dir: &Path,
    sha: &str,
    subject: &str,
    identity: &[String],
) -> anyhow::Result<String> {
    write_human_receipt_as(dir, sha, subject, identity, false)
}

/// [`write_human_receipt_in`], recording whether the approval was a
/// solo-human self-approval.
// trace:STORY-1655 | ai:claude
pub(crate) fn write_human_receipt_as(
    dir: &Path,
    sha: &str,
    subject: &str,
    identity: &[String],
    solo_human: bool,
) -> anyhow::Result<String> {
    write_human_receipt_policy(dir, sha, subject, identity, solo_human, true)
}

// trace:STORY-2696 | ai:codex
pub(crate) fn write_human_receipt_policy(
    dir: &Path,
    sha: &str,
    subject: &str,
    identity: &[String],
    solo_human: bool,
    carry_eligible: bool,
) -> anyhow::Result<String> {
    let id = uuid::Uuid::new_v4().to_string();
    let receipt = HumanReviewReceipt {
        carry_eligible,
        id: id.clone(),
        sha: sha.trim().to_string(),
        subject: subject.trim().to_string(),
        recorded_at: chrono::Utc::now().to_rfc3339(),
        identity: identity.to_vec(),
        solo_human,
    };
    std::fs::create_dir_all(dir)?;
    let path = receipt_path(dir, &id).ok_or_else(|| anyhow::anyhow!("invalid receipt id"))?;
    aida_core::write_atomic(&path, serde_json::to_string_pretty(&receipt)?)?;
    Ok(id)
}

/// Receipt `id`, when it exists and vouches for exactly `sha`.
pub(crate) fn human_receipt_for(id: &str, sha: &str) -> Option<HumanReviewReceipt> {
    receipt_dir().and_then(|dir| human_receipt_in(&dir, id, sha))
}

pub(crate) fn human_receipt_in(dir: &Path, id: &str, sha: &str) -> Option<HumanReviewReceipt> {
    receipt_path(dir, id)
        .and_then(|p| std::fs::read(p).ok())
        .and_then(|b| serde_json::from_slice::<HumanReviewReceipt>(&b).ok())
        .filter(|r| {
            r.id == id
                && !sha.trim().is_empty()
                && crate::gate::review_verdict::same_reviewed_sha(&r.sha, sha)
        })
}

/// Does receipt `id` exist and vouch for exactly `sha`?
pub(crate) fn human_receipt_valid_in(dir: &Path, id: &str, sha: &str) -> bool {
    human_receipt_in(dir, id, sha).is_some()
}

// ── Ship-time re-validation ────────────────────────────────────────────────

/// BUG-1918: the authority keys (see
/// [`crate::review_verdict::RecorderAttestation::authority_key`]) of every
/// attested approval among `candidates` whose authority re-validates against
/// its durable store — the seat grant was valid for that seat at the
/// verdict's `recorded_at`, or the human-review receipt exists for the
/// attested commit (the proof a person's receipt key needs, also when a grant
/// is named) — each mapped to the recorder identity the ship
/// gate checks against the author sessions: the receipt's own copy for a
/// human approval, the attestation's for a seat grant.
pub(crate) fn verified_authority_keys(
    project_root: &Path,
    candidates: &[crate::gate::review_verdict::RecordedVerdict],
) -> std::collections::BTreeMap<String, Vec<String>> {
    verified_authority_keys_as(project_root, candidates, None)
}

/// [`verified_authority_keys`], with each key chosen under `landed` (see
/// [`crate::gate::review_verdict::LandedSeatRule`]).
// trace:BUG-3123 | ai:claude
pub(crate) fn verified_authority_keys_as(
    project_root: &Path,
    candidates: &[crate::gate::review_verdict::RecordedVerdict],
    landed: Option<&crate::gate::review_verdict::LandedSeatRule>,
) -> std::collections::BTreeMap<String, Vec<String>> {
    let mut out = std::collections::BTreeMap::new();
    for v in candidates {
        let Some(att) = v.attestation.as_ref() else {
            continue;
        };
        // trace:STORY-2492 | ai:codex — never treat a remote publication as a local grant.
        if att
            .receipt_id
            .as_deref()
            .is_some_and(|id| id.starts_with("publication:"))
        {
            if let (Some(key), Ok(identity)) = (
                att.authority_key(v.recorded_at.as_deref()),
                super::review_publication::verified_identity(project_root, v),
            ) {
                out.insert(key, identity);
            }
            continue;
        }
        let Some(key) = att.authority_key_as(v.recorded_at.as_deref(), landed) else {
            continue;
        };
        // trace:BUG-3123 | ai:claude — the key's kind chooses the proof: a
        // person's receipt key is proved by the receipt, also beside a grant.
        let by_grant = key.starts_with("grant:");
        let identity = match (att.grant_id.as_deref(), att.seat.as_deref()) {
            (Some(grant), Some(seat)) if by_grant => v
                .recorded_at
                .as_deref()
                .and_then(|t| chrono::DateTime::parse_from_rfc3339(t.trim()).ok())
                .is_some_and(|at| {
                    // trace:BUG-1934 | ai:claude
                    crate::gate::seat_authority::grant_authorized_at(
                        project_root,
                        grant,
                        seat,
                        at.with_timezone(&chrono::Utc),
                        &att.grant_binding,
                    )
                })
                .then(|| att.identity.clone()),
            _ => att
                .receipt_id
                .as_deref()
                .and_then(|id| human_receipt_for(id, &att.sha))
                .filter(|r| r.carry_eligible == att.carry_eligible)
                .map(|r| r.identity),
        };
        if let Some(identity) = identity {
            out.insert(key, identity);
        }
    }
    out
}

/// STORY-1655: the authority keys of every solo-human approval among
/// `candidates` whose human-review receipt exists for the attested commit AND
/// itself records a solo approval. A seat-grant attestation is never solo,
/// and flipping `solo_human` in the verdict JSON alone verifies nothing.
// trace:STORY-1655 | ai:claude
pub(crate) fn verified_solo_keys(
    candidates: &[crate::gate::review_verdict::RecordedVerdict],
) -> std::collections::BTreeSet<String> {
    candidates
        .iter()
        .filter_map(|v| {
            let att = v.attestation.as_ref()?;
            if !(att.solo_human && att.human_at_tty) || att.grant_id.is_some() {
                return None;
            }
            let receipt = human_receipt_for(att.receipt_id.as_deref()?, &att.sha)?;
            receipt
                .solo_human
                .then(|| att.authority_key(v.recorded_at.as_deref()))
                .flatten()
        })
        .collect()
}

/// BUG-2206: the PR an attested-reviewer lease reviews — a `PR-N`/`MR-N`
/// scope on a review-verb or reviewer-role lease.
// trace:TASK-1955 | ai:claude (BUG-2206)
pub(crate) fn review_lease_pr(lease: &SessionLease) -> Option<u64> {
    (lease.review_verb || lease.role.as_deref() == Some("reviewer"))
        .then(|| crate::status_prs::parse_pr_scope(&lease.scope))
        .flatten()
}

/// The dead-reviewer reap gate, cheapest check first: the lease's PR scope
/// (no I/O), then the review branch's git checks, then the forge.
// trace:TASK-1955 | ai:claude (TASK-2119)
pub(crate) fn review_pr_terminal_gate(
    process_exited: bool,
    lease: &SessionLease,
    branch_within_pr_head: impl FnOnce() -> bool,
    pr_terminal: impl FnOnce(u32) -> Option<bool>,
) -> bool {
    let Some(pr) = review_lease_pr(lease).and_then(|pr| u32::try_from(pr).ok()) else {
        return false;
    };
    process_exited && branch_within_pr_head() && pr_terminal(pr) == Some(true)
}

#[cfg(test)]
#[path = "tests/bug_1918_review_authority_tests.rs"]
mod bug_1918_review_authority_tests;

#[cfg(test)]
#[path = "tests/bug_2199_refs_authorship_tests.rs"]
mod bug_2199_refs_authorship_tests;

#[cfg(test)]
#[path = "tests/bug_2419_pid_namespace_identity_tests.rs"]
mod bug_2419_pid_namespace_identity_tests;

#[cfg(test)]
#[path = "tests/bug_3123_approval_seat_tests.rs"]
mod bug_3123_approval_seat_tests;
