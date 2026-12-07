//! Lane credential posture: which forge and git write credentials a lane
//! launch must withhold (BUG-2633 S2a).
//!
//! The signed-off direction is that implementer lanes hold no push or
//! forge-write credentials and the host publisher is the only write path.
//! This module defines `[lanes] credential_mode` and the pure policy for env
//! removals and overrides, Git config, host-home masks and private gh config.
//! Launchers will apply the policy in a later slice.
// trace:BUG-2633 | ai:claude

use std::fmt;
use std::path::PathBuf;

use aida_core::agents_config::AgentSeat;

use crate::session::ContainmentPosture;

/// The project knob `[lanes] credential_mode`.
// trace:BUG-2633 | ai:claude
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) enum LaneCredentialMode {
    /// Today's behaviour: lanes inherit whatever credentials the host has.
    #[default]
    Ambient,
    /// Credentials withheld from implementer lanes, as in host-only; the
    /// staging step where direct-write attempts are also reported.
    Warn,
    /// Credentials withheld; the host publisher is the only write path.
    HostOnly,
}

/// A `[lanes] credential_mode` value AIDA cannot honour. Never resolved to
/// ambient: an unreadable knob must not silently restore credentials.
// trace:BUG-2633 | ai:claude
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum CredentialModeError {
    /// `[lanes]` is present but is not a table.
    LanesNotTable,
    /// `credential_mode` is present but is not a string.
    NotString,
    /// `credential_mode` is a string outside the supported set.
    Unknown(String),
}

impl fmt::Display for CredentialModeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        const ALLOWED: &str = "must be \"ambient\", \"warn\" or \"host-only\"";
        match self {
            Self::LanesNotTable => write!(f, "[lanes] must be a table"),
            Self::NotString => write!(f, "[lanes] credential_mode {ALLOWED}"),
            Self::Unknown(v) => write!(
                f,
                "[lanes] credential_mode = {} is not supported; it {ALLOWED}",
                aida_core::toml_quote::toml_string(v)
            ),
        }
    }
}

impl std::error::Error for CredentialModeError {}

impl LaneCredentialMode {
    /// Parse one knob value. Exact, case-sensitive match: `"Host-Only"` or
    /// `" warn"` is an error, not a guess.
    // trace:BUG-2633 | ai:claude
    pub(crate) fn parse(value: &str) -> Result<Self, CredentialModeError> {
        match value {
            "ambient" => Ok(Self::Ambient),
            "warn" => Ok(Self::Warn),
            "host-only" => Ok(Self::HostOnly),
            other => Err(CredentialModeError::Unknown(other.to_string())),
        }
    }

    /// Read `[lanes] credential_mode` from a parsed project config. Absent
    /// table or key is the default (ambient); anything present but invalid
    /// is a typed error.
    // trace:BUG-2633 | ai:claude
    pub(crate) fn from_config(cfg: &toml::Value) -> Result<Self, CredentialModeError> {
        let Some(lanes) = cfg.get("lanes") else {
            return Ok(Self::default());
        };
        let lanes = lanes.as_table().ok_or(CredentialModeError::LanesNotTable)?;
        match lanes.get("credential_mode") {
            None => Ok(Self::default()),
            Some(v) => Self::parse(v.as_str().ok_or(CredentialModeError::NotString)?),
        }
    }
}

/// What a lane launch must do to its child's credential surface.
// trace:BUG-2633 | ai:claude
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub(crate) struct CredentialPosture {
    /// Variables removed from the child environment.
    pub(crate) env_remove: Vec<&'static str>,
    /// Variables set in the child environment (after removals).
    pub(crate) env_override: Vec<(&'static str, &'static str)>,
    /// Paths relative to the host home that must be unreadable to the child.
    pub(crate) mask_paths: Vec<PathBuf>,
    /// Set the child's `GH_CONFIG_DIR` to an empty, launch-owned directory.
    pub(crate) empty_gh_config_dir: bool,
    /// Set the child's `GLAB_CONFIG_DIR` to an empty, launch-owned directory.
    pub(crate) empty_glab_config_dir: bool,
    /// Git config keys to force through `GIT_CONFIG_COUNT` env. Kept apart
    /// from `env_override` because a second `GIT_CONFIG_COUNT` replaces the
    /// first: wiring must append these to the seat's forced keys
    /// (`seat_clone::sandbox_git_config_env`), never set the count itself.
    pub(crate) git_config: Vec<(&'static str, &'static str)>,
}

impl CredentialPosture {
    pub(crate) fn is_empty(&self) -> bool {
        self.env_remove.is_empty()
            && self.env_override.is_empty()
            && self.mask_paths.is_empty()
            && !self.empty_gh_config_dir
            && !self.empty_glab_config_dir
            && self.git_config.is_empty()
    }
}

/// Forge tokens, credential prompts, SSH agent/command routes and
/// config-injected credential helpers.
// trace:BUG-2633 | ai:claude
const CREDENTIAL_ENV: &[&str] = &[
    "GH_TOKEN",
    "GITHUB_TOKEN",
    "GH_ENTERPRISE_TOKEN",
    "GITHUB_ENTERPRISE_TOKEN",
    "AIDA_GITHUB_TOKEN",
    "AIDA_GITLAB_TOKEN",
    "GITLAB_TOKEN",
    "GITLAB_ACCESS_TOKEN",
    "OAUTH_TOKEN",
    "GIT_ASKPASS",
    "SSH_ASKPASS",
    "SSH_AUTH_SOCK",
    "GIT_SSH",
    "GIT_SSH_COMMAND",
    "GIT_CONFIG_PARAMETERS",
];

/// Never prompt for a credential.
// trace:BUG-2633 | ai:claude
const CREDENTIAL_OVERRIDES: &[(&str, &str)] =
    &[("GIT_TERMINAL_PROMPT", "0"), ("GCM_INTERACTIVE", "never")];

/// Clear inherited credential helpers and disable configured askpass.
// trace:BUG-2633 trace:TASK-4306 | ai:codex
const CREDENTIAL_GIT_CONFIG: &[(&str, &str)] = &[("credential.helper", ""), ("core.askPass", "")];

/// Host-home credential stores: the gh and glab logins, SSH keys, git's two
/// plaintext stores and netrc.
// trace:BUG-2633 | ai:claude
const CREDENTIAL_MASKS: &[&str] = &[
    ".config/gh",
    ".config/glab-cli",
    ".ssh",
    ".git-credentials",
    ".config/git/credentials",
    ".netrc",
];

/// The credential posture for one lane launch. Pure: no env, filesystem or
/// config reads. Only implementer lanes in warn or host-only mode are
/// scoped; every other role keeps its credentials (the integration seat,
/// advisor and reviewers publish or read on the operator's behalf), and
/// ambient mode changes nothing.
///
/// `vehicle` does not change the result today: a native or uncontained
/// vehicle cannot mount masks, so its wiring must refuse or report that gap
/// rather than drop the paths here.
// trace:BUG-2633 | ai:claude
pub(crate) fn lane_credential_posture(
    role: AgentSeat,
    vehicle: ContainmentPosture,
    mode: LaneCredentialMode,
) -> CredentialPosture {
    let _ = vehicle;
    let scoped = matches!(role, AgentSeat::Implementer)
        && matches!(
            mode,
            LaneCredentialMode::Warn | LaneCredentialMode::HostOnly
        );
    if !scoped {
        return CredentialPosture::default();
    }
    CredentialPosture {
        env_remove: CREDENTIAL_ENV.to_vec(),
        env_override: CREDENTIAL_OVERRIDES.to_vec(),
        mask_paths: CREDENTIAL_MASKS.iter().map(PathBuf::from).collect(),
        empty_gh_config_dir: true,
        empty_glab_config_dir: true,
        git_config: CREDENTIAL_GIT_CONFIG.to_vec(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use AgentSeat as S;
    use ContainmentPosture as V;
    use LaneCredentialMode as M;

    fn mode(body: &str) -> Result<M, CredentialModeError> {
        M::from_config(&toml::from_str(body).expect("fixture toml"))
    }

    // trace:BUG-2633 trace:TASK-b6b1278890774ef993d2ebc327862470-2118.acc3c0d4 | ai:codex
    #[test]
    fn credential_mode_parses_supported_values_and_defaults_to_ambient() {
        assert_eq!(
            mode("[lanes]\ncredential_mode = \"ambient\"\n"),
            Ok(M::Ambient)
        );
        assert_eq!(mode("[lanes]\ncredential_mode = \"warn\"\n"), Ok(M::Warn));
        assert_eq!(
            mode("[lanes]\ncredential_mode = \"host-only\" # c\n"),
            Ok(M::HostOnly)
        );
        assert_eq!(mode(""), Ok(M::Ambient));
        assert_eq!(mode("[lanes]\nother = 1\n"), Ok(M::Ambient));
    }

    // trace:BUG-2633 trace:TASK-b6b1278890774ef993d2ebc327862470-2118.acc3c0d4 | ai:codex
    #[test]
    fn credential_mode_unknown_values_are_typed_errors_not_ambient() {
        for bad in ["hostonly", "Host-Only", " warn", "", "ambient ", "off"] {
            let body = format!("[lanes]\ncredential_mode = {}\n", toml::Value::from(bad));
            let want = Err(CredentialModeError::Unknown(bad.to_string()));
            assert_eq!(mode(&body), want, "{bad:?}");
        }
        let not_string = mode("[lanes]\ncredential_mode = true\n");
        assert_eq!(not_string, Err(CredentialModeError::NotString));
        let not_table = mode("lanes = \"host-only\"\n");
        assert_eq!(not_table, Err(CredentialModeError::LanesNotTable));
        let msg = CredentialModeError::Unknown("off".into()).to_string();
        assert!(
            msg.contains("\"off\"") && msg.contains("host-only"),
            "{msg}"
        );
    }

    // trace:BUG-2633 trace:TASK-b6b1278890774ef993d2ebc327862470-2118.acf5d874 | ai:codex
    #[test]
    fn posture_matrix_scopes_only_implementer_in_warn_or_host_only() {
        let roles = [
            S::Implementer,
            S::Reviewer,
            S::Advisor,
            S::Integrator,
            S::Product,
            S::Trivial,
        ];
        let empty = CredentialPosture {
            env_remove: vec![],
            env_override: vec![],
            mask_paths: vec![],
            empty_gh_config_dir: false,
            empty_glab_config_dir: false,
            git_config: vec![],
        };
        let scoped = CredentialPosture {
            env_remove: vec![
                "GH_TOKEN",
                "GITHUB_TOKEN",
                "GH_ENTERPRISE_TOKEN",
                "GITHUB_ENTERPRISE_TOKEN",
                "AIDA_GITHUB_TOKEN",
                "AIDA_GITLAB_TOKEN",
                "GITLAB_TOKEN",
                "GITLAB_ACCESS_TOKEN",
                "OAUTH_TOKEN",
                "GIT_ASKPASS",
                "SSH_ASKPASS",
                "SSH_AUTH_SOCK",
                "GIT_SSH",
                "GIT_SSH_COMMAND",
                "GIT_CONFIG_PARAMETERS",
            ],
            env_override: vec![("GIT_TERMINAL_PROMPT", "0"), ("GCM_INTERACTIVE", "never")],
            mask_paths: [
                ".config/gh",
                ".config/glab-cli",
                ".ssh",
                ".git-credentials",
                ".config/git/credentials",
                ".netrc",
            ]
            .map(PathBuf::from)
            .to_vec(),
            empty_gh_config_dir: true,
            empty_glab_config_dir: true,
            git_config: vec![("credential.helper", ""), ("core.askPass", "")],
        };
        let cases = [
            (M::Ambient, &empty),
            (M::Warn, &scoped),
            (M::HostOnly, &scoped),
        ];
        for role in roles {
            for vehicle in [V::Aida, V::Native, V::None] {
                for (m, implementer_policy) in cases {
                    let p = lane_credential_posture(role, vehicle, m);
                    let cell = format!("{role:?} {vehicle:?} {m:?}");
                    let expected = if role == S::Implementer {
                        implementer_policy
                    } else {
                        &empty
                    };
                    assert_eq!(&p, expected, "{cell}");
                    assert_eq!(p.is_empty(), expected == &empty, "{cell}");
                }
            }
        }
    }
}
