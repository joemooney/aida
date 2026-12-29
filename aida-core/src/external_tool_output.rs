//! Central registry for unavoidable classifiers over external-tool prose.
//!
//! Prefer structured output at the call site. These strings exist only where
//! the producer does not expose the distinction structurally; keeping them in
//! one workspace-wide registry makes upstream wording drift auditable.

// trace:BUG-1310 | ai:codex

/// Return whether `message` contains any lowercase registry token, ignoring
/// ASCII case. Registry tokens must themselves be lowercase.
pub fn contains_any_case_insensitive(message: &str, needles: &[&str]) -> bool {
    let lower = message.to_ascii_lowercase();
    needles.iter().any(|needle| lower.contains(needle))
}

/// GitHub CLI 2.81.0: `gh pr checks` before Actions registers a check suite.
pub const GH_NO_REGISTERED_CHECKS: &[&str] = &[
    "no checks reported",
    "no checks found",
    "no check runs",
    "no checks have been reported",
];
/// GitHub CLI 2.81.0: merge failures that specifically permit rebase recovery.
pub const GH_MERGE_CONFLICT: &[&str] = &[
    "not mergeable",
    "merge conflict",
    "merge commit cannot be cleanly created",
    "conflicts must be resolved",
];
/// GitHub CLI 2.81.0: a branch-protection policy deliberately refused merge.
/// This must be checked before [`GH_MERGE_CONFLICT`] because the surrounding
/// CLI sentence also says "not mergeable".
// trace:BUG-1447 | ai:codex
pub const GH_BRANCH_POLICY_MERGE_REFUSAL: &[&str] = &["the base branch policy prohibits the merge"];
/// GitHub CLI 2.81.0: no pull request exists for the selected branch.
pub const GH_NO_PULL_REQUEST: &[&str] = &["no pull requests found", "no prs found"];
/// GitHub CLI 2.81.0 plus its Go net/TLS stack: transient API errors.
pub const GH_NETWORK_TRANSIENT: &[&str] = &[
    "githubstatus.com",
    "error connecting to api.github.com",
    "connecting to api.github.com",
    "no such host",
    "could not resolve host",
    "name resolution",
    "name or service not known",
    "temporary failure in name resolution",
    "network is unreachable",
    "no route to host",
    "connection refused",
    "connection reset",
    "connection timed out",
    "i/o timeout",
    "request canceled",
    "tls handshake timeout",
    "tls: handshake failure",
    "dial tcp",
];
/// Exact GitLab CLI 1.36.0 and Go net/http connectivity diagnostics.
pub const GLAB_NETWORK_TRANSIENT: &[&str] = &[
    "timeout",
    "timed out",
    "connection refused",
    "no such host",
    "network is unreachable",
    "temporary failure",
    "i/o timeout",
    "tls handshake timeout",
    "connection reset by peer",
    "eof",
];
/// GitLab REST v4 JSON `message` values for an optimistic-SHA mismatch.
pub const GITLAB_STALE_HEAD_MESSAGES: &[&str] = &[
    "sha does not match",
    "sha mismatch",
    "head of source branch",
];
/// GitLab REST v4 JSON `message` values for retryable mergeability races.
pub const GITLAB_RETRYABLE_MERGE_MESSAGES: &[&str] = &["method not allowed", "cannot be merged"];
/// GitLab REST v4 HTTP status values for retryable mergeability races.
pub const GITLAB_RETRYABLE_MERGE_STATUSES: &[u64] = &[405];
/// Git 2.43.x: diagnostics identifying index-lock contention.
pub const GIT_INDEX_LOCK: &[&str] = &[
    "index.lock",
    "file exists",
    "unable to create",
    "another git process seems to be running",
];
/// Git 2.43.x: a `.lock` file held by a concurrent git process — the index,
/// `HEAD`, or a branch ref. The first token is required with any later one.
/// "Unable to create" alone is not contention: it also prefixes permanent
/// failures such as "Permission denied" or "Read-only file system".
// trace:BUG-034 | ai:claude
pub const GIT_LOCK_CONTENTION: &[&str] = &[
    ".lock",
    "file exists",
    "another git process seems to be running",
];
/// Git 2.43.x: a commit had no staged tree change.
// trace:BUG-1815 | ai:antigravity
pub const GIT_NOTHING_TO_COMMIT: &[&str] = &["nothing to commit", "nothing added to commit"];
/// Git 2.43.x: a push was rejected because the remote ref moved.
pub const GIT_PUSH_REJECTED: &[&str] = &["non-fast-forward", "rejected", "fetch first"];
/// Git 2.43.x plus GitHub/GitLab server messages: the remote refused a push
/// because the target ref is protected. Checked before the generic
/// server-declined and non-fast-forward classes, whose wording overlaps.
// trace:BUG-1969 | ai:claude
pub const GIT_PUSH_PROTECTED_REF: &[&str] = &["protected branch", "protected ref", "gh006"];
/// Git 2.43.x plus GitHub/GitLab and ssh: the push was refused for lack of
/// credentials or write permission. "access rights" is deliberately absent:
/// git prints it after every failed connection, including unreachable hosts.
// trace:BUG-1969 | ai:claude
pub const GIT_PUSH_PERMISSION_DENIED: &[&str] = &[
    "permission denied",
    "permission to ",
    "authentication failed",
    "could not read username",
    "could not read password",
    "terminal prompts disabled",
    "returned error: 401",
    "returned error: 403",
    "write access to repository not granted",
    "remote: access denied",
];
/// Git 2.43.x: a server-side hook or policy declined the ref update
/// (`! [remote rejected] ... (pre-receive hook declined)`). Must be checked
/// before [`GIT_PUSH_REJECTED`], whose bare "rejected" also matches.
// trace:BUG-1969 | ai:claude
pub const GIT_PUSH_REMOTE_DECLINED: &[&str] = &["[remote rejected]", "hook declined"];
// trace:BUG-3079 | ai:codex
pub const GIT_PUSH_STATUS: &str = "! [remote rejected] "; // Git 2.17, 2.43, 2.51
pub const GIT_PUSH_OLD_VALUE: &str = "incorrect old value provided"; // Git 2.51
pub const GIT_PUSH_UPDATE_FAILED: &str = "failed to update ref"; // Git 2.43
pub const GIT_PUSH_REMOTE_ERROR: &str = "remote: error: "; // Git 2.43
                                                           // Git 2.43: git's own status table starts with `To <url>`; a local hook's
                                                           // refusal prints only the hook's text and `error: failed to push some refs`.
                                                           // trace:BUG-3079 | ai:claude
pub const GIT_PUSH_TABLE: &str = "To "; // Git 2.17, 2.43, 2.51
pub const GIT_PUSH_HOOK_DECLINED: &str = "hook declined"; // Git 2.43
                                                          // Git 2.43 trace2 event log (GIT_TRACE2_EVENT): the fields that say which
                                                          // hook a top-level git ran and how it ended. trace:BUG-3079 | ai:claude
pub const GIT_TRACE2_EVENT_ENV: &str = "GIT_TRACE2_EVENT"; // Git 2.22+
pub const GIT_TRACE2_HOOK_CLASS: &str = "hook"; // Git 2.43
pub const GIT_TRACE2_PRE_PUSH: &str = "pre-push"; // Git 2.43

// Git 2.17 (GitHub status reason) and 2.43 (remote error).
pub const GIT_PUSH_MOVED_REF: &str = r"^cannot lock ref '([^ ]+)': is at (?:[0-9a-fA-F]{40}|[0-9a-fA-F]{64}) but expected (?:[0-9a-fA-F]{40}|[0-9a-fA-F]{64})$";
/// Git 2.43.x over ssh, https (libcurl), git://, and local paths: the remote
/// could not be reached, or the connection dropped (proxy, 5xx, broken
/// ssh/TLS session) — the offline / flaky-network case.
// trace:BUG-1969 | ai:claude
pub const GIT_REMOTE_UNREACHABLE: &[&str] = &[
    "could not resolve host",
    "could not resolve hostname",
    "temporary failure in name resolution",
    "name or service not known",
    "nodename nor servname provided",
    "network is unreachable",
    "no route to host",
    "connection refused",
    "connection timed out",
    "operation timed out",
    "connection reset",
    "failed to connect to",
    "couldn't connect to server",
    "unable to connect to",
    "timeout was reached",
    "does not appear to be a git repository",
    "could not resolve proxy",
    "returned error: 50",
    "connection closed by",
    "remote end hung up unexpectedly",
    "broken pipe",
    "ssl_error_syscall",
];
/// Git 2.43.x: fetch refused because another worktree owns the branch.
pub const GIT_BRANCH_CHECKED_OUT: &[&str] = &["checked out at", "refusing to fetch into branch"];
/// Cargo/rustc 1.92.0: build-stage failure markers in mixed gate output.
pub const CARGO_BUILD_FAILURE: &[&str] = &["error: could not compile", "error[e", "build failed"];
/// SQLite 3.45.1 / rusqlite: transient writer-lock diagnostics.
pub const SQLITE_LOCKED: &[&str] = &["database is locked", "database table is locked"];
/// Linux, macOS, and common toolchain spellings for exhausted disk or memory.
pub const OS_RESOURCE_EXHAUSTION: &[&str] = &[
    "no space left on device",
    "disk full",
    "out of disk",
    "enospc",
    "out of memory",
    "cannot allocate memory",
    "oom-kill",
    "oomkilled",
];
/// Claude Code 2.1.276 / Anthropic API and common edge proxies: outage markers.
pub const CLAUDE_API_OUTAGE: &[&str] = &[
    "overloaded",
    "upstream connect error",
    "stream timeout",
    "stream disconnected",
];
/// Claude Code 2.1.276: prefix for Anthropic HTTP 5xx API diagnostics.
pub const CLAUDE_API_5XX_PREFIX: &str = "api error: 5";
/// GitHub/GitLab status rollup prose observed via AIDA's forge adapters.
pub const CI_ROLLUP_SUCCESS: &[&str] = &["pass", "green", "success"];
pub const CI_ROLLUP_FAILURE: &[&str] = &["fail", "red", "error", "cancel"];
pub const CI_ROLLUP_PENDING: &[&str] = &["pend", "run", "progress"];
/// systemd 255 `busctl` / Terminator DBus errors when the plugin is absent.
pub const TERMINATOR_PLUGIN_MISSING: &[&str] =
    &["was not provided", "serviceunknown", "not found", "no such"];

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn registry_matches_case_insensitively_and_fails_closed_on_unknown_prose() {
        assert!(contains_any_case_insensitive(
            "DATABASE IS LOCKED",
            SQLITE_LOCKED
        ));
        assert!(!contains_any_case_insensitive(
            "some new, unclassified upstream diagnostic",
            GH_MERGE_CONFLICT
        ));
    }
}
