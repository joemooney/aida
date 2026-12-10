//! Pure launch policy for agent children: the closed vendor and kind sets,
//! the AIDA environment keys a launch owns, and the posture-bearing flags a
//! caller-supplied argv may not carry. No I/O; `aida-cli-lib`'s `launch/`
//! module constructs vendor processes. The TUI shares the control-env policy
//! for its checked AIDA children.
//!
//! Claude launches project a complete child environment; other vendors await
//! their compatibility cutover. The policy itself performs no I/O.
// trace:STORY-2326 | ai:claude

use std::fmt;

// trace:TASK-3791 | ai:codex
#[path = "launch_env_keys.rs"]
mod env_keys;
pub use env_keys::*;

/// Keys that belong on the vendor process only, never in a tool shell.
pub const VENDOR_PROCESS_ONLY_KEYS: &[&str] = &[REGISTRY_TOKEN_ENV, HANDLE_LAUNCH_TOKEN_ENV];

/// Keys a `--bg` hand-off never carries: the daemon-run session resolves its
/// seat from its lane lease, not from the dispatcher's command.
pub const BACKGROUND_FORBIDDEN_KEYS: &[&str] = &[ROLE_ENV, GRANT_ENV, PURPOSE_ENV];

/// The owned keys a launch removes from the ambient environment before it
/// sets its own.
pub fn decided_keys() -> impl Iterator<Item = &'static str> {
    OWNED_KEYS
        .iter()
        .filter(|(_, how)| *how == Owned::Decided)
        .map(|(key, _)| *key)
}

// trace:STORY-2538 | ai:codex
/// The environment recipient matters: vendor-only tokens cannot reach tools.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EnvRecipient {
    VendorProcess,
    ToolShell,
}

/// A pure, explicit projection specification. Vendor profiles declare exact
/// compatibility keys; launch adapters clear inheritance before applying it.
/// Callers supply exact keys, never a prefix wildcard.
/// Owned-key semantics come only from OWNED_KEYS above.
/// No Debug/serialization: key selections can themselves be sensitive.
pub struct EnvPolicy {
    vendor: LaunchVendor,
    kind: LaunchKind,
    recipient: EnvRecipient,
    forwarded: Vec<std::ffi::OsString>,
}

/// A refused projection, deliberately omitting keys and values from diagnostics.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EnvPolicyRefusal;

impl fmt::Display for EnvPolicyRefusal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("environment projection violates launch policy")
    }
}
impl std::error::Error for EnvPolicyRefusal {}

/// A complete child environment, not an overlay on the parent. A launch
/// adapter must clear inheritance before applying these pairs. This type does
/// not execute commands, validate grants or confer launcher authority.
#[derive(Clone)]
pub struct ChildEnv(std::collections::BTreeMap<std::ffi::OsString, std::ffi::OsString>);

impl ChildEnv {
    pub fn get(&self, key: impl AsRef<std::ffi::OsStr>) -> Option<&std::ffi::OsStr> {
        self.0.get(key.as_ref()).map(std::ffi::OsString::as_os_str)
    }

    pub fn pairs(&self) -> impl Iterator<Item = (&std::ffi::OsStr, &std::ffi::OsStr)> {
        self.0.iter().map(|(k, v)| (k.as_os_str(), v.as_os_str()))
    }
}

impl EnvPolicy {
    pub fn new(
        vendor: LaunchVendor,
        kind: LaunchKind,
        recipient: EnvRecipient,
        forwarded: impl IntoIterator<Item = std::ffi::OsString>,
    ) -> Result<Self, EnvPolicyRefusal> {
        let policy = Self {
            vendor,
            kind,
            recipient,
            forwarded: forwarded.into_iter().collect(),
        };
        for key in &policy.forwarded {
            policy.check_key(key)?;
            let owned = OWNED_KEYS
                .iter()
                .find(|(k, _)| std::ffi::OsStr::new(k) == key);
            if matches!(owned, Some((_, Owned::Decided))) {
                return Err(EnvPolicyRefusal);
            }
            // Unknown AIDA names cannot expand child authority. Fixture and
            // required-live inputs are never vendor allowlist entries.
            if key.as_encoded_bytes().starts_with(b"AIDA_")
                && owned.is_none()
                && !AMBIENT_AIDA_KEYS.iter().any(|name| key == *name)
            {
                return Err(EnvPolicyRefusal);
            }
        }
        Ok(policy)
    }

    pub fn vendor(&self) -> LaunchVendor {
        self.vendor
    }

    fn check_key(&self, key: &std::ffi::OsStr) -> Result<(), EnvPolicyRefusal> {
        let bytes = key.as_encoded_bytes();
        if bytes.is_empty()
            || bytes.contains(&0)
            || bytes.contains(&b'=')
            || (self.kind == LaunchKind::Background
                && BACKGROUND_FORBIDDEN_KEYS.iter().any(|k| key == *k))
            || (self.recipient == EnvRecipient::ToolShell
                && VENDOR_PROCESS_ONLY_KEYS.iter().any(|k| key == *k))
        {
            return Err(EnvPolicyRefusal);
        }
        Ok(())
    }

    /// `decisions` are already validated launcher inputs, never ambient values.
    /// Omitted Decided keys are absent, including when present in the parent.
    /// Forwarded owned keys may also be explicitly replaced or removed.
    /// Declared cargo resources may override only the fixed build keys.
    // trace:STORY-2641 | ai:codex
    pub fn project(
        &self,
        parent: &crate::exec_context::Environment,
        decisions: impl IntoIterator<Item = (std::ffi::OsString, Option<std::ffi::OsString>)>,
    ) -> Result<ChildEnv, EnvPolicyRefusal> {
        let mut child = std::collections::BTreeMap::new();
        for key in &self.forwarded {
            if let Some(value) = parent.get(key) {
                child.insert(key.clone(), value.to_owned());
            }
        }
        let mut seen = std::collections::BTreeSet::new();
        for (key, value) in decisions {
            self.check_key(&key)?;
            if !(OWNED_KEYS.iter().any(|(k, _)| key == *k)
                || ["RUSTC_WRAPPER", "CARGO_TARGET_DIR"]
                    .iter()
                    .any(|k| key == *k))
                || !seen.insert(key.clone())
            {
                return Err(EnvPolicyRefusal);
            }
            if let Some(value) = value {
                child.insert(key, value);
            } else {
                child.remove(&key);
            }
        }
        if child.values().any(|v| v.as_encoded_bytes().contains(&0)) {
            return Err(EnvPolicyRefusal);
        }
        Ok(ChildEnv(child))
    }
}

// Compatibility path: identity and descriptors have one owner.
// trace:STORY-2539 | ai:codex
pub use crate::vendors::{LaunchVendor, UnknownVendor};

/// What a launch is for.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum LaunchKind {
    /// A new interactive or headless session.
    Fresh,
    /// A resume of a recorded session.
    Resume,
    /// This process becomes the vendor (`exec`).
    Exec,
    /// A `--bg` hand-off to the vendor's own daemon.
    Background,
    /// A vendor probe (version, agents, MCP list): no seat, never a session.
    Query,
    /// An `aida` child that continues this process's own seat.
    Control,
}

impl LaunchKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Fresh => "fresh",
            Self::Resume => "resume",
            Self::Exec => "exec",
            Self::Background => "background",
            Self::Query => "query",
            Self::Control => "control",
        }
    }

    /// Parse a kind name exactly; an unknown name is `None`.
    pub fn parse(raw: &str) -> Option<Self> {
        Some(match raw.trim().to_ascii_lowercase().as_str() {
            "fresh" => Self::Fresh,
            "resume" => Self::Resume,
            "exec" => Self::Exec,
            "background" | "bg" => Self::Background,
            "query" => Self::Query,
            "control" => Self::Control,
            _ => return None,
        })
    }
}

/// A posture-bearing flag in caller-supplied argv. Posture comes from the
/// vendor profile, never from a request tail or `default_flags`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PostureFlag(pub String);

impl fmt::Display for PostureFlag {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "`{}` sets the agent's sandbox or permission posture, which AIDA decides; \
             remove it from the launch arguments",
            self.0
        )
    }
}

impl std::error::Error for PostureFlag {}

/// Whether one argument (with the next one, for `-c <value>`) sets posture.
fn posture_flag_at(args: &[String], at: usize) -> Option<String> {
    let arg = args[at].as_str();
    let name = arg.split_once('=').map_or(arg, |(name, _)| name);
    // Claude: --settings, --permission-mode, --add-dir, --dangerously-*.
    // Codex: --sandbox/-s, --ask-for-approval/-a, --full-auto, --yolo,
    // --dangerously-bypass-approvals-and-sandbox, and --profile (a profile
    // can set sandbox_mode and approval_policy). trace:STORY-2326 | ai:claude
    let named = matches!(
        name,
        "--settings"
            | "--permission-mode"
            | "--sandbox"
            | "-s"
            | "--ask-for-approval"
            | "-a"
            | "--add-dir"
            | "--full-auto"
            | "--yolo"
            | "--profile"
    ) || name.starts_with("--dangerously-");
    if named {
        return Some(arg.to_string());
    }
    // `-c <key>=…` / `--config <key>=…` and the joined `-c<key>=…` spelling,
    // where the (possibly quoted) TOML key sets the sandbox, the approval
    // policy (`approval_policy=never` is `-a never`) or selects a profile.
    let config_value = match name {
        "-c" | "--config" => match arg.split_once('=') {
            Some((_, value)) => Some(value),
            None => args.get(at + 1).map(String::as_str),
        },
        _ => arg
            .strip_prefix("-c")
            .filter(|v| !v.is_empty() && !arg.starts_with("--")),
    };
    config_value
        .filter(|value| {
            let key = value.trim_start().trim_start_matches(['"', '\'']);
            POSTURE_CONFIG_KEYS.iter().any(|k| key.starts_with(k))
        })
        .map(|value| format!("{name} {value}"))
}

/// Codex config key prefixes that set posture: the sandbox (`sandbox_mode`,
/// `sandbox_workspace_write.*`), the approval policy, and `profile` /
/// `profiles.*` (a profile can set either).
const POSTURE_CONFIG_KEYS: &[&str] = &["sandbox", "approval_policy", "profile"];

/// Refuse caller-supplied argv (a request tail or `default_flags`) that
/// carries a posture-bearing flag.
pub fn refuse_posture_flags(args: &[String]) -> Result<(), PostureFlag> {
    for (at, arg) in args.iter().enumerate() {
        if arg == "--" {
            // Everything after `--` is a positional (a prompt), not a flag.
            return Ok(());
        }
        if let Some(flag) = posture_flag_at(args, at) {
            return Err(PostureFlag(flag));
        }
    }
    Ok(())
}

// trace:BUG-dba5aefa4a8f4b11ae8f4609ac7dd19a-014 | ai:codex
/// Keep the lock open through spawn; the writer and synchronous Git inherit it.
#[cfg(unix)]
pub fn inherit_intake_lock(command: &mut std::process::Command, lock: &std::fs::File) {
    use std::os::{fd::AsRawFd, unix::process::CommandExt};

    let fd = lock.as_raw_fd();
    command.env("AIDA_INTENT_WRITER_FD", fd.to_string());
    // SAFETY: only async-signal-safe fcntl runs in the child.
    unsafe {
        command.pre_exec(move || {
            if libc::fcntl(fd, libc::F_SETFD, 0) == -1 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
}

#[cfg(unix)]
pub(crate) fn discard_intake_lock(command: &mut std::process::Command) {
    use std::os::unix::process::CommandExt;
    let fd = crate::exec_context::Environment::capture()
        .var("AIDA_INTENT_WRITER_FD")
        .ok()
        .and_then(|s| s.parse::<i32>().ok());
    command.env_remove("AIDA_INTENT_WRITER_FD");
    command.env_remove(crate::store_locate::INTENT_WRITER_STORE_ENV);
    command.env_remove(crate::store_locate::INTENT_WRITER_PUBLISH_ENV); // trace:STORY-3586 | ai:claude
    if let Some(fd) = fd.filter(|fd| *fd >= 3) {
        // SAFETY: only fcntl runs in the child before exec.
        unsafe {
            command.pre_exec(move || {
                libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC);
                Ok(())
            });
        }
    }
}

/// Set Linux store GC priority and retain the repack lock through detached GC.
// trace:BUG-2686 | ai:codex
#[cfg(target_os = "linux")]
pub(crate) fn configure_store_gc_child(
    command: &mut std::process::Command,
    auto_lock: Option<&std::fs::File>,
) {
    use std::os::fd::AsRawFd;
    use std::os::unix::process::CommandExt;

    discard_intake_lock(command);
    let lock_fd = auto_lock.map(AsRawFd::as_raw_fd);
    // SAFETY: the child setup calls only Linux syscalls before exec.
    // The caller keeps the lock open until after Command::output returns.
    unsafe {
        command.pre_exec(move || {
            // The auto-GC daemon and its repack inherit the lock even if
            // the sync process exits while maintenance is still running.
            if let Some(fd) = lock_fd {
                if libc::fcntl(fd, libc::F_SETFD, 0) == -1 {
                    return Err(std::io::Error::last_os_error());
                }
            }
            if libc::setpriority(libc::PRIO_PROCESS, 0, 19) == -1 {
                return Err(std::io::Error::last_os_error());
            }
            // IOPRIO_WHO_PROCESS = 1, IOPRIO_CLASS_IDLE = 3.
            if libc::syscall(libc::SYS_ioprio_set, 1, 0, 3 << 13) == -1 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn publish_flag_is_stripped_for_grandchildren() {
        let flag = std::ffi::OsStr::new(crate::store_locate::INTENT_WRITER_PUBLISH_ENV);
        let stripped = |c: &std::process::Command| c.get_envs().any(|e| e == (flag, None));
        let mut background = std::process::Command::new("true");
        discard_intake_lock(&mut background);
        let git = crate::git_ops::host_git_command(tempfile::tempdir().unwrap().path());
        assert!(stripped(&background) && stripped(&git));
    }

    // trace:BUG-dba5aefa4a8f4b11ae8f4609ac7dd19a-014 | ai:codex
    #[cfg(feature = "native")]
    #[cfg(target_os = "linux")]
    #[test]
    fn intake_background_does_not_keep_writer_lock() {
        use crate::transport_policy::Private;
        use std::process::{Command, Stdio};
        let env = crate::exec_context::Environment::capture();
        if env.get("AIDA_INTENT_WRITER_FD").is_some() {
            let mut background = Command::new("sh");
            background
                .args(["-c", "kill -STOP $$"])
                .stdout(Stdio::null())
                .stderr(Stdio::null());
            discard_intake_lock(&mut background);
            println!("background pid={}", background.spawn().unwrap().id());
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let private = Private::open(dir.path()).unwrap();
        let lock = private.try_message_lock("operation.lock").unwrap();
        let mut writer = Command::new(std::env::current_exe().unwrap());
        writer.args([
            "--exact",
            "launch_policy::tests::intake_background_does_not_keep_writer_lock",
            "--nocapture",
        ]);
        inherit_intake_lock(&mut writer, &lock);
        let writer = writer.output().unwrap();
        assert!(writer.status.success());
        let stdout = String::from_utf8(writer.stdout).unwrap();
        let marker = stdout.split_once("background pid=").unwrap().1;
        let pid = marker.lines().next().unwrap().parse().unwrap();
        drop(lock);
        let acquired = private.try_message_lock("operation.lock");
        assert_eq!(unsafe { libc::kill(pid, libc::SIGKILL) }, 0);
        acquired.unwrap();
    }
    #[test]
    fn exec_context_projection_excludes_secrets_and_fixture_inputs() {
        use crate::exec_context::Environment;
        let parent = Environment::from_pairs([
            ("PATH".into(), "/fixture".into()),
            ("GH_TOKEN".into(), "secret".into()),
            (ROLE_ENV.into(), "advisor".into()),
            ("AIDA_TEST_ROOT".into(), "/host".into()),
            ("AIDA_REQUIRE_BWRAP_LIVE".into(), "1".into()),
        ]);
        let policy = EnvPolicy::new(
            LaunchVendor::Codex,
            LaunchKind::Fresh,
            EnvRecipient::VendorProcess,
            ["PATH".into()],
        )
        .unwrap();
        let child = policy
            .project(&parent, [(ROLE_ENV.into(), Some("implementer".into()))])
            .unwrap();
        assert_eq!(child.get("PATH"), Some(std::ffi::OsStr::new("/fixture")));
        assert_eq!(
            child.get(ROLE_ENV),
            Some(std::ffi::OsStr::new("implementer"))
        );
        assert_eq!(child.pairs().count(), 2);
        for forbidden in [
            "AIDA_TEST_ROOT",
            "AIDA_REQUIRE_BWRAP_LIVE",
            "AIDA_REQUIRE_CODEX_CONTAINMENT_LIVE",
            "AIDA_UNKNOWN",
            ROLE_ENV,
        ] {
            assert!(EnvPolicy::new(
                LaunchVendor::Codex,
                LaunchKind::Fresh,
                EnvRecipient::VendorProcess,
                [forbidden.into()]
            )
            .is_err());
        }
        assert!(policy
            .project(&parent, [("GH_TOKEN".into(), Some("secret".into()))])
            .is_err());
        assert!(policy
            .project(&parent, [(ROLE_ENV.into(), None), (ROLE_ENV.into(), None)])
            .is_err());
        let absent = policy.project(&parent, []).unwrap();
        assert!(absent.get(ROLE_ENV).is_none());
    }

    #[test]
    fn exec_context_projection_preserves_owned_background_and_tool_boundaries() {
        use crate::exec_context::Environment;
        for vendor in [LaunchVendor::Claude, LaunchVendor::Codex, LaunchVendor::Agy] {
            for key in BACKGROUND_FORBIDDEN_KEYS {
                let policy = EnvPolicy::new(
                    vendor,
                    LaunchKind::Background,
                    EnvRecipient::VendorProcess,
                    [],
                )
                .unwrap();
                assert!(policy
                    .project(&Environment::default(), [((*key).into(), Some("x".into()))])
                    .is_err());
            }
            for key in VENDOR_PROCESS_ONLY_KEYS {
                assert!(EnvPolicy::new(
                    vendor,
                    LaunchKind::Fresh,
                    EnvRecipient::ToolShell,
                    [(*key).into()]
                )
                .is_err());
                let tools =
                    EnvPolicy::new(vendor, LaunchKind::Fresh, EnvRecipient::ToolShell, []).unwrap();
                assert!(tools
                    .project(&Environment::default(), [((*key).into(), Some("x".into()))])
                    .is_err());
                let policy = EnvPolicy::new(
                    vendor,
                    LaunchKind::Fresh,
                    EnvRecipient::VendorProcess,
                    [(*key).into()],
                )
                .unwrap();
                assert_eq!(policy.vendor(), vendor);
                let parent = Environment::from_pairs([((*key).into(), "token".into())]);
                assert!(policy.project(&parent, []).unwrap().get(key).is_some());
                assert!(policy
                    .project(&parent, [((*key).into(), None)])
                    .unwrap()
                    .get(key)
                    .is_none());
            }
        }
    }

    #[test]
    fn exec_context_projection_rejects_invalid_process_pairs() {
        use crate::exec_context::Environment;
        for key in ["", "A=B", "A\0B"] {
            assert!(EnvPolicy::new(
                LaunchVendor::Claude,
                LaunchKind::Query,
                EnvRecipient::VendorProcess,
                [key.into()]
            )
            .is_err());
        }
        let policy = EnvPolicy::new(
            LaunchVendor::Claude,
            LaunchKind::Query,
            EnvRecipient::VendorProcess,
            ["PATH".into()],
        )
        .unwrap();
        let parent = Environment::from_pairs([("PATH".into(), "a\0b".into())]);
        assert!(policy.project(&parent, []).is_err());
    }

    fn argv(items: &[&str]) -> Vec<String> {
        items.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn vendor_parse_is_closed() {
        assert_eq!(LaunchVendor::parse("Claude"), Ok(LaunchVendor::Claude));
        assert_eq!(LaunchVendor::parse(" codex "), Ok(LaunchVendor::Codex));
        assert_eq!(LaunchVendor::parse("antigravity"), Ok(LaunchVendor::Agy));
        assert_eq!(LaunchVendor::parse("agy"), Ok(LaunchVendor::Agy));
        for refused in ["opencode", "gemini", "", "claude-code", "bash"] {
            assert!(LaunchVendor::parse(refused).is_err(), "{refused}");
        }
    }

    #[test]
    fn kind_parse_is_closed() {
        for kind in [
            LaunchKind::Fresh,
            LaunchKind::Resume,
            LaunchKind::Exec,
            LaunchKind::Background,
            LaunchKind::Query,
            LaunchKind::Control,
        ] {
            assert_eq!(LaunchKind::parse(kind.as_str()), Some(kind));
        }
        assert_eq!(LaunchKind::parse("daemon"), None);
    }

    #[test]
    fn owned_set_is_pinned() {
        let keys: Vec<&str> = OWNED_KEYS.iter().map(|(k, _)| *k).collect();
        assert_eq!(
            keys,
            [
                "AIDA_SESSION_ROLE",
                "AIDA_SESSION_GRANT",
                "AIDA_SESSION_PURPOSE",
                "AIDA_CONTAINED",
                "AIDA_CONTAINMENT_POSTURE",
                "AIDA_STANDALONE_IMPLEMENTER",
                "AIDA_HEADLESS_LANE",
                "AIDA_ROLE_INSTANCE",
                "AIDA_AGENT_REGISTRY_TOKEN",
                "AIDA_HANDLE_LAUNCH_TOKEN",
            ]
        );
        // The companion marker and the two tokens are forwarded, never stripped.
        for forwarded in [
            ROLE_INSTANCE_ENV,
            REGISTRY_TOKEN_ENV,
            HANDLE_LAUNCH_TOKEN_ENV,
        ] {
            assert!(decided_keys().all(|k| k != forwarded), "{forwarded}");
        }
        for key in BACKGROUND_FORBIDDEN_KEYS {
            assert!(decided_keys().any(|k| k == *key), "{key}");
        }
        for key in VENDOR_PROCESS_ONLY_KEYS {
            assert!(keys.contains(key), "{key}");
        }
    }

    #[test]
    fn posture_flags_refused_in_caller_argv() {
        let refused: &[&[&str]] = &[
            &["--settings", "s.json"],
            &["--settings=s.json"],
            &["--permission-mode", "bypassPermissions"],
            &["--permission-mode=plan"],
            &["--dangerously-skip-permissions"],
            &["--dangerously-bypass-approvals-and-sandbox"],
            &["--sandbox", "danger-full-access"],
            &["--add-dir", "/"],
            &["--full-auto"],
            &["--yolo"],
            &["-s", "danger-full-access"],
            &["-s=workspace-write"],
            &["--ask-for-approval", "never"],
            &["--ask-for-approval=never"],
            &["-a", "never"],
            &["-c", "sandbox_mode=danger-full-access"],
            &["-c", "sandbox_workspace_write.writable_roots=[\"/\"]"],
            &["--config", "sandbox_mode=x"],
            &["--config=sandbox_mode=x"],
            &["-csandbox_mode=x"],
            &["--model", "opus", "--settings", "x"],
            // Advisor ruling 5 (round 5): the approval policy as config, a
            // quoted TOML key, and a profile (flag or config).
            &["-c", "approval_policy=never"],
            &["--config=approval_policy=\"never\""],
            &["-c", "\"sandbox_mode\"=danger-full-access"],
            &["-c", "'sandbox_mode'=danger-full-access"],
            &["--profile", "yolo"],
            &["--profile=yolo"],
            &["-c", "profile=yolo"],
            &["-c", "profiles.yolo.sandbox_mode=danger-full-access"],
        ];
        for args in refused {
            assert!(refuse_posture_flags(&argv(args)).is_err(), "{args:?}");
        }
        let allowed: &[&[&str]] = &[
            &[],
            &["--model", "opus"],
            &["-c", "model_reasoning_effort=high"],
            &["--name", "lane"],
            &["fix the --settings parser"],
            &["--", "--settings", "is only a prompt here"],
            &["-p", "prompt"],
            &["-m", "gpt-5"],
            &["--search"],
        ];
        for args in allowed {
            assert!(refuse_posture_flags(&argv(args)).is_ok(), "{args:?}");
        }
    }
}

/// An AIDA control child forwards this process's selector, never a requested
/// role. The receiving CLI validates the selector using its ordinary gate.
/// An absent selector is explicitly removed, so it cannot arrive ambiently.
/// Callers execute the kernel-held running image with `argv[0]` set to `aida`.
// trace:STORY-2326 | ai:codex
pub fn control_env(
    own_grant_selector: Option<&std::ffi::OsStr>,
) -> [(&'static str, Option<std::ffi::OsString>); 2] {
    [
        (ROLE_ENV, None),
        (
            GRANT_ENV,
            own_grant_selector.map(std::ffi::OsStr::to_os_string),
        ),
    ]
}
