//! [`LaunchRequest`] (untrusted intent) resolved once into a
//! [`LaunchContext`] (what will run). Resolution reads the parent's
//! containment and checks the caller-supplied argv; it has no effects, so a
//! refused launch leaves no lease, log, worktree or grant behind.
// trace:STORY-2326 | ai:claude

use std::path::{Path, PathBuf};

use aida_core::exec_context::ExecContext;
use aida_core::launch_policy::{LaunchKind, LaunchVendor, PostureFlag, POSTURE_ENV};

use crate::session::ContainmentPosture;

/// What a launch site asks for. In slice A the site still composes the
/// vendor argv (posture included) itself; `tail` is the caller-supplied part
/// (a prompt, `default_flags`) that may not carry posture.
#[derive(Debug, Clone)]
pub(crate) struct LaunchRequest {
    pub(crate) vendor: LaunchVendor,
    pub(crate) kind: LaunchKind,
    /// The program, already resolved (and OS-wrapped when contained).
    pub(crate) program: std::ffi::OsString,
    /// The vendor profile argv the site composed, posture flags included.
    pub(crate) args: Vec<String>,
    /// Caller-supplied argv appended after `args`; refused if it sets posture.
    pub(crate) tail: Vec<String>,
    pub(crate) posture: ContainmentPosture,
    /// The child's working directory, and the AIDA boundary's root.
    pub(crate) cwd: PathBuf,
    /// Whether the site sets the child's working directory itself
    /// (`Command::current_dir`). Sites that inherit this process's cwd say no.
    pub(crate) set_cwd: bool,
    /// The host main checkout the launcher pinned at its entry point, before
    /// any chdir into a seat clone. The boundary verifies the mailbox root
    /// against it; never derived from the process cwd below that point.
    // trace:TASK-2032 | ai:claude
    pub(crate) host_main: Option<PathBuf>,
}

/// Why a launch was refused, before any effect.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum LaunchRefusal {
    /// The caller-supplied argv sets the sandbox or permission posture.
    PostureFlag(PostureFlag),
    /// This process runs contained and the child would not.
    WeakerThanParent {
        vendor: LaunchVendor,
        posture: ContainmentPosture,
    },
    /// `AIDA_CONTAINED` holds a value that is neither on nor off.
    MalformedParentContainment(String),
    /// An `aida` control child or a vendor query cannot be built here.
    UnsupportedKind(LaunchKind),
    /// This process runs contained and carries the `AIDA_AGENT_CMD` program
    /// override. A contained launch strips it from its child, so it can only
    /// have been set inside the boundary, where it would swap the vendor.
    AgentCmdUnderContainment,
    /// A legacy outer-only argv attempts bypass without the shared wrapper.
    // trace:TASK-3048 | ai:codex
    OuterOnlyPermission(String),
}

impl std::fmt::Display for LaunchRefusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::PostureFlag(flag) => write!(f, "{flag}"),
            Self::OuterOnlyPermission(detail) => write!(f, "{detail}"),
            Self::WeakerThanParent { vendor, posture } => write!(
                f,
                "[contained] this session is contained, so it cannot launch a {} session that \
                 would run {}; refusing to launch it",
                vendor.as_str(),
                posture.label()
            ),
            Self::MalformedParentContainment(detail) => write!(f, "{detail}"),
            Self::UnsupportedKind(kind) => write!(
                f,
                "a {} launch is not an agent session; it has its own constructor",
                kind.as_str()
            ),
            Self::AgentCmdUnderContainment => write!(
                f,
                "[contained] this session is contained, so `AIDA_AGENT_CMD` cannot replace the \
                 agent program; unset it and launch again"
            ),
        }
    }
}

impl std::error::Error for LaunchRefusal {}

/// A resolved launch. Fields are private: only [`LaunchContext::resolve`]
/// builds one in production, so every launch passed the same checks.
#[derive(Clone)]
pub(crate) struct LaunchContext {
    exec: ExecContext,
    vendor: LaunchVendor,
    kind: LaunchKind,
    program: std::ffi::OsString,
    argv: Vec<String>,
    posture: ContainmentPosture,
    cwd: PathBuf,
    set_cwd: bool,
    host_main: Option<PathBuf>,
    parent_contained: bool,
    fixture_override: bool,
    wrapper_environment: bool,
    pub(super) attended_display: bool,
}

impl LaunchContext {
    /// Resolve against explicitly captured parent inputs, with no ambient reads.
    // trace:STORY-2538 | ai:codex
    pub(crate) fn resolve(exec: &ExecContext, req: LaunchRequest) -> Result<Self, LaunchRefusal> {
        let parent_contained = exec
            .environment()
            .get("AIDA_CONTAINED")
            .map(|raw| crate::session::parse_aida_contained(&raw.to_string_lossy()))
            .transpose()
            .map_err(|err| LaunchRefusal::MalformedParentContainment(format!("{err:#}")))?
            .unwrap_or(false);
        let agent_cmd = exec
            .environment()
            .get(aida_core::launch_policy::AGENT_CMD_ENV)
            .is_some_and(|cmd| !cmd.to_string_lossy().trim().is_empty());
        Self::resolve_inputs(exec, req, parent_contained, agent_cmd)
    }

    /// Parent execution inputs used to construct the child command. Keep this
    /// accessor distinct from process `exec`, which the spawn builder forbids.
    // trace:STORY-2538 | ai:codex
    pub(crate) fn exec_context(&self) -> &ExecContext {
        &self.exec
    }

    /// [`Self::resolve`] with the parent's containment given and no program
    /// override. Tests only: production always resolves against this process.
    #[cfg(test)]
    pub(crate) fn resolve_under(
        req: LaunchRequest,
        parent_contained: bool,
    ) -> Result<Self, LaunchRefusal> {
        Self::resolve_with(req, parent_contained, false)
    }

    /// Test adapter that captures execution inputs before delegating to
    /// [`Self::resolve_inputs`]. `parent_contained` and `agent_cmd` override
    /// the corresponding parent environment facts for fixtures.
    #[cfg(test)]
    pub(super) fn resolve_with(
        req: LaunchRequest,
        parent_contained: bool,
        agent_cmd: bool,
    ) -> Result<Self, LaunchRefusal> {
        let exec = ExecContext::new(
            aida_core::exec_context::Environment::capture(),
            None,
            req.cwd.clone(),
            req.host_main.clone().unwrap_or_else(|| req.cwd.clone()),
            aida_core::exec_context::ToolPaths::default(),
            std::sync::Arc::new(aida_core::exec_context::SystemClock::default()),
        );
        Self::resolve_inputs(&exec, req, parent_contained, agent_cmd)
    }

    /// Resolve from explicitly supplied execution inputs and parent facts.
    /// Vendor references belong to this item in the vendor-literal inventory;
    /// the test adapter above only captures inputs.
    // trace:STORY-2538 | ai:codex
    fn resolve_inputs(
        exec: &ExecContext,
        req: LaunchRequest,
        parent_contained: bool,
        agent_cmd: bool,
    ) -> Result<Self, LaunchRefusal> {
        if matches!(req.kind, LaunchKind::Query | LaunchKind::Control) {
            return Err(LaunchRefusal::UnsupportedKind(req.kind));
        }
        aida_core::launch_policy::refuse_posture_flags(&req.tail)
            .map_err(LaunchRefusal::PostureFlag)?;
        // Containment is monotonic: a contained parent never yields an
        // uncontained child. A Native (Codex, TASK-2631 opt-in) child keeps
        // today's rule until the Codex slice moves it onto the AIDA boundary.
        if parent_contained && req.posture == ContainmentPosture::None {
            return Err(LaunchRefusal::WeakerThanParent {
                vendor: req.vendor,
                posture: req.posture,
            });
        }
        // The override is a test seam for uncontained launches. A contained
        // child never inherits it (`spawn::aida_boundary` removes it), so a contained parent
        // that carries one set it inside the boundary.
        if parent_contained && agent_cmd {
            return Err(LaunchRefusal::AgentCmdUnderContainment);
        }
        // A posture marker alone is not an applied receipt. The wrapper adds
        // receipt-only options itself, after resolving this site-owned argv.
        // trace:TASK-3048 | ai:codex
        let mut argv = req.args;
        argv.extend(req.tail);
        let descriptor_key = match req.vendor {
            LaunchVendor::Agy => "agy",
            vendor => vendor.as_str(),
        };
        crate::containment::refuse_unreceipted_bypass(descriptor_key, &argv)
            .map_err(|error| LaunchRefusal::OuterOnlyPermission(error.to_string()))?;
        Ok(Self {
            exec: exec.clone(),
            vendor: req.vendor,
            kind: req.kind,
            program: req.program,
            argv,
            posture: req.posture,
            cwd: req.cwd,
            set_cwd: req.set_cwd,
            host_main: req.host_main,
            parent_contained,
            wrapper_environment: false,
            attended_display: false,
            fixture_override: agent_cmd
                && !parent_contained
                && req.posture == ContainmentPosture::None,
        })
    }

    /// The receipt-owning wrapper selects and clears its own environment.
    // trace:STORY-2326 | ai:codex
    pub(crate) fn with_wrapper_environment(mut self, wrapper: bool) -> Self {
        self.wrapper_environment = wrapper;
        self
    }

    pub(crate) fn wrapper_environment(&self) -> bool {
        self.wrapper_environment
    }

    // The terminal observation means started in the foreground of a terminal.
    // trace:BUG-2848 | ai:codex
    pub(crate) fn with_display_terminal(
        mut self,
        terminal: Option<bool>,
        background: bool,
        role: Option<&str>,
        posture: Option<&str>,
    ) -> Self {
        let env = self.exec.environment();
        self.attended_display = self.attended_terminal(terminal, background, role)
            && posture == Some("none")
            && self.posture == ContainmentPosture::None
            && !self.parent_contained
            && env.get(POSTURE_ENV).is_none_or(|value| value == "none");
        self
    }

    /// The attended test with posture "aida" through Claude Code's own
    /// sandbox in place of the uncontained posture conditions.
    // trace:STORY-3597 | ai:claude
    pub(super) fn attended_contained_claude(
        &self,
        terminal: Option<bool>,
        background: bool,
        role: Option<&str>,
        posture: Option<&str>,
    ) -> bool {
        self.attended_terminal(terminal, background, role)
            && posture == Some("aida")
            && self.posture == ContainmentPosture::Aida
            && matches!(self.vendor, LaunchVendor::Claude)
            && !self.wrapper_environment
            && !self.parent_contained
            && self
                .exec
                .environment()
                .get(POSTURE_ENV)
                .is_none_or(|value| value == "none")
    }

    // Every attended condition except the posture ones. trace:STORY-3597 | ai:claude
    fn attended_terminal(
        &self,
        terminal: Option<bool>,
        background: bool,
        role: Option<&str>,
    ) -> bool {
        // Claude Code CLI reference. The short-option scan also covers clusters.
        const NON_INTERACTIVE_OPTIONS: &[&str] = &[
            "--print",
            "-p",
            "--bg",
            "--background",
            "--init-only",
            "--cloud",
            "--remote",
            "--version",
            "-v",
        ];
        let env = self.exec.environment();
        terminal == Some(true)
            && !background
            && !role.is_some_and(|role| role.trim().eq_ignore_ascii_case("reviewer"))
            && self.kind == LaunchKind::Fresh
            && env.get("AIDA_HEADLESS").is_none_or(|value| value == "0")
            && env
                .get(crate::headless_background::LANE_MARKER_ENV)
                .is_none()
            && !self.argv.iter().take_while(|arg| *arg != "--").any(|arg| {
                let option = arg.split('=').next().unwrap_or(arg);
                NON_INTERACTIVE_OPTIONS.contains(&option)
                    || option
                        .strip_prefix('-')
                        .is_some_and(|short| !short.starts_with('-') && short.contains(['p', 'v']))
            })
    }

    pub(crate) fn fixture_override(&self) -> bool {
        self.fixture_override
    }

    pub(crate) fn vendor(&self) -> LaunchVendor {
        self.vendor
    }

    pub(crate) fn kind(&self) -> LaunchKind {
        self.kind
    }

    pub(crate) fn program(&self) -> &std::ffi::OsStr {
        &self.program
    }

    pub(crate) fn argv(&self) -> &[String] {
        &self.argv
    }

    pub(crate) fn posture(&self) -> ContainmentPosture {
        self.posture
    }

    pub(crate) fn cwd(&self) -> &Path {
        &self.cwd
    }

    pub(crate) fn sets_cwd(&self) -> bool {
        self.set_cwd
    }

    /// The launcher's pinned host main (see [`LaunchRequest::host_main`]).
    // trace:TASK-2032 | ai:claude
    pub(crate) fn host_main(&self) -> Option<&Path> {
        self.host_main.as_deref()
    }

    pub(crate) fn parent_contained(&self) -> bool {
        self.parent_contained
    }
}

/// The [`LaunchVendor`] of a headless vendor (the two enums agree by name).
pub(crate) fn launch_vendor(vendor: crate::session::HeadlessVendor) -> LaunchVendor {
    match vendor {
        crate::session::HeadlessVendor::Claude => LaunchVendor::Claude,
        crate::session::HeadlessVendor::Codex => LaunchVendor::Codex,
        crate::session::HeadlessVendor::Agy => LaunchVendor::Agy,
    }
}

// Deliberately omit execution inputs (which may contain secrets).
impl std::fmt::Debug for LaunchContext {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LaunchContext")
            .field("vendor", &self.vendor)
            .field("kind", &self.kind)
            .field("posture", &self.posture)
            .finish_non_exhaustive()
    }
}

#[cfg(test)]
mod exec_context_tests {
    use super::*;
    use aida_core::exec_context::{Environment, SystemClock, ToolPaths};

    fn fixture(raw: Option<&std::ffi::OsStr>, home: &str) -> ExecContext {
        ExecContext::new(
            Environment::from_pairs(raw.map(|raw| ("AIDA_CONTAINED".into(), raw.to_os_string()))),
            Some(home.into()),
            "/project".into(),
            "/authority".into(),
            ToolPaths::default(),
            std::sync::Arc::new(SystemClock::default()),
        )
    }

    fn request() -> LaunchRequest {
        LaunchRequest {
            vendor: LaunchVendor::Claude,
            kind: LaunchKind::Fresh,
            program: "claude".into(),
            args: vec![],
            tail: vec![],
            posture: ContainmentPosture::None,
            cwd: "/project".into(),
            set_cwd: true,
            host_main: None,
        }
    }

    #[test]
    fn explicit_parent_contexts_coexist_and_refuse_malformed_inputs() {
        let workers: Vec<_> = ["/home-a", "/home-b"]
            .into_iter()
            .map(|home| {
                std::thread::spawn(move || {
                    let exec = fixture(Some(std::ffi::OsStr::new("off")), home);
                    let ctx = LaunchContext::resolve(&exec, request()).unwrap();
                    assert!(!ctx.parent_contained());
                    assert_eq!(ctx.exec_context().home(), Some(Path::new(home)));
                    assert_eq!(
                        crate::glyph_config::config_path_for(
                            crate::glyph_config::Scope::User,
                            &exec
                        )
                        .unwrap(),
                        Path::new(home).join(".aida/config.toml")
                    );
                    assert_eq!(
                        crate::glyph_config::config_path_for(
                            crate::glyph_config::Scope::Project,
                            &exec
                        )
                        .unwrap(),
                        Path::new("/project/.aida/config.toml")
                    );
                    assert!(super::super::resources::cargo_slot_dir(&exec).is_none());
                })
            })
            .collect();
        for worker in workers {
            worker.join().unwrap();
        }
        let contained = fixture(Some(std::ffi::OsStr::new("yes")), "/home");
        assert!(matches!(
            LaunchContext::resolve(&contained, request()),
            Err(LaunchRefusal::WeakerThanParent { .. })
        ));
        let malformed = fixture(Some(std::ffi::OsStr::new("maybe")), "/home");
        assert!(matches!(
            LaunchContext::resolve(&malformed, request()),
            Err(LaunchRefusal::MalformedParentContainment(_))
        ));
        use std::os::unix::ffi::OsStrExt;
        let non_unicode = fixture(Some(std::ffi::OsStr::from_bytes(&[0xff])), "/home");
        assert!(matches!(
            LaunchContext::resolve(&non_unicode, request()),
            Err(LaunchRefusal::MalformedParentContainment(_))
        ));
        let missing = ExecContext::new(
            Environment::default(),
            None,
            "/project".into(),
            "/authority".into(),
            ToolPaths::default(),
            std::sync::Arc::new(SystemClock::default()),
        );
        assert!(LaunchContext::resolve(&missing, request()).is_ok());
        assert!(
            crate::glyph_config::config_path_for(crate::glyph_config::Scope::User, &missing)
                .is_err()
        );
        let override_ctx = fixture(Some(std::ffi::OsStr::new("on")), "/home");
        let override_ctx = ExecContext::new(
            override_ctx
                .environment()
                .clone()
                .with_value("AIDA_AGENT_CMD", Some("fixture".into())),
            None,
            "/project".into(),
            "/authority".into(),
            ToolPaths::default(),
            std::sync::Arc::new(SystemClock::default()),
        );
        let mut req = request();
        req.posture = ContainmentPosture::Aida;
        assert!(matches!(
            LaunchContext::resolve(&override_ctx, req),
            Err(LaunchRefusal::AgentCmdUnderContainment)
        ));
    }
}
