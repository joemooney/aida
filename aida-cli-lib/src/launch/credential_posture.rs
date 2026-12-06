//! Lane credential posture: which forge and git write credentials a lane
//! launch must withhold (BUG-2633 S2a).
//!
//! The signed-off direction is that implementer lanes hold no push or
//! forge-write credentials and the host publisher is the only write path.
//! This module is the policy half only: the `[lanes] credential_mode` knob
//! and one pure function that turns (role, vehicle, mode) into env removals,
//! env overrides and home-relative mask paths. Applying it is later work
//! (contained Claude wiring beside `launch/contained.rs`'s
//! `host_vendor_state_masks`, native vehicle wiring in `vendors/profile.rs`);
//! until then nothing outside the tests reads it.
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

/// An empty `credential.helper` clears every inherited helper.
// trace:BUG-2633 | ai:claude
const CREDENTIAL_GIT_CONFIG: &[(&str, &str)] = &[("credential.helper", "")];

/// Host-home credential stores: gh's login, SSH keys, git's plaintext store
/// and netrc.
// trace:BUG-2633 | ai:claude
const CREDENTIAL_MASKS: &[&str] = &[".config/gh", ".ssh", ".git-credentials", ".netrc"];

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

    // trace:BUG-2633 | ai:claude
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

    // trace:BUG-2633 | ai:claude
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

    // trace:BUG-2633 | ai:claude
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
        let reference = lane_credential_posture(S::Implementer, V::Aida, M::HostOnly);
        for role in roles {
            for vehicle in [V::Aida, V::Native, V::None] {
                for m in [M::Ambient, M::Warn, M::HostOnly] {
                    let p = lane_credential_posture(role, vehicle, m);
                    let cell = format!("{role:?} {vehicle:?} {m:?}");
                    if role != S::Implementer || m == M::Ambient {
                        assert_eq!(p, CredentialPosture::default(), "{cell}");
                        assert!(p.is_empty(), "{cell}");
                    } else {
                        assert_eq!(p, reference, "{cell}");
                    }
                }
            }
        }
        for var in [
            "GH_TOKEN",
            "GITHUB_TOKEN",
            "GH_ENTERPRISE_TOKEN",
            "GIT_ASKPASS",
            "SSH_AUTH_SOCK",
            "GIT_SSH_COMMAND",
            "GIT_CONFIG_PARAMETERS",
        ] {
            assert!(reference.env_remove.contains(&var), "{var}");
        }
        let o = &reference.env_override;
        assert!(o.contains(&("GIT_TERMINAL_PROMPT", "0")));
        // An override must not be undone by a removal of the same key, and
        // must never replace the seat's forced GIT_CONFIG_COUNT slots.
        assert!(o.iter().all(|(k, _)| !reference.env_remove.contains(k)));
        assert!(o.iter().all(|(k, _)| !k.starts_with("GIT_CONFIG_")));
        assert_eq!(reference.git_config, [("credential.helper", "")]);
        let masks = [".config/gh", ".ssh", ".git-credentials", ".netrc"];
        let masks: Vec<PathBuf> = masks.iter().map(PathBuf::from).collect();
        assert_eq!(reference.mask_paths, masks);
    }
}
