//! Environment boundaries for local review evidence and pinned forge reads.
// trace:TASK-3874 | ai:codex
use std::{path::Path, process::Command};

pub fn local_git(root: &Path) -> Command {
    // raw-git-ok(TASK-3874): local-only evidence with all transports disabled.
    let mut cmd = Command::new("git");
    cmd.env_clear()
        .env("PATH", "/usr/bin:/bin")
        .env("LC_ALL", "C")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_ALLOW_PROTOCOL", "")
        .env("GIT_NO_LAZY_FETCH", "1")
        .env("GIT_NO_REPLACE_OBJECTS", "1")
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_OPTIONAL_LOCKS", "0")
        .env(
            "GIT_ATTR_SOURCE",
            "4b825dc642cb6eb9a060e54bf8d69288fbee4904",
        )
        .current_dir(root)
        .stdin(std::process::Stdio::null())
        .args([
            "--no-pager",
            "--literal-pathspecs",
            "-c",
            "core.fsmonitor=false",
            "-c",
            "core.hooksPath=/dev/null",
            "-c",
            "core.attributesFile=/dev/null",
            "-c",
            "submodule.recurse=false",
        ]);
    if let Some(parent) = root.parent() {
        cmd.env("GIT_CEILING_DIRECTORIES", parent);
    }
    cmd
}

pub fn pin_forge(cmd: &mut Command, host: &str) {
    for (key, _) in crate::exec_context::Environment::capture().to_pairs() {
        if key.as_encoded_bytes().starts_with(b"GIT_") {
            cmd.env_remove(key);
        }
    }
    for key in [
        "GH_REPO",
        "GLAB_REPO",
        "GITLAB_REPO",
        "AIDA_TEST_GH_BINARY",
        "AIDA_TEST_GLAB_BINARY",
    ] {
        cmd.env_remove(key);
    }
    cmd.env("GH_HOST", host)
        .env("GH_PROMPT_DISABLED", "1")
        .env("GH_NO_UPDATE_NOTIFIER", "1")
        .env("GH_PAGER", "cat");
}
