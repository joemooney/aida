//! What an implementer lane may see of the host's credentials. Pure policy:
//! `[lanes] credential_mode` and `lane_credential_posture`; no launch uses it
//! yet. The environment is an allow list of exact names (no prefix rule).
//!
//! Known remainders: a proxy variable can carry a user name and password
//! (allowed: a lane behind a proxy has no network without it); `~/.npmrc` and
//! `~/.docker/config.json` are not masked; `XDG_RUNTIME_DIR` leads to keyring
//! and SSH agent sockets even with `SSH_AUTH_SOCK` withheld; `CARGO_HOME` can
//! move Cargo's credentials file away from the masked path. The slice that
//! wires this policy must decide about the last two.
// trace:TASK-4306 | ai:claude

use std::fmt;

use aida_core::agents_config::AgentSeat;
use aida_core::launch_policy::{Owned, AMBIENT_AIDA_KEYS, OWNED_KEYS};

use crate::session::ContainmentPosture;
use crate::vendors::profile::{VendorProfile, COMMON};

/// The project knob `[lanes] credential_mode`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) enum LaneCredentialMode {
    #[default]
    Ambient,
    Warn,
    HostOnly,
}

/// A present `[lanes] credential_mode` AIDA cannot honour; never ambient.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum CredentialModeError {
    LanesNotTable,
    NotString,
    Unknown(String),
}

impl fmt::Display for CredentialModeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        const ALLOWED: &str = "must be \"ambient\", \"warn\" or \"host-only\"";
        match self {
            Self::LanesNotTable => write!(f, "[lanes] must be a table"),
            Self::NotString => write!(f, "[lanes] credential_mode {ALLOWED}"),
            Self::Unknown(v) => {
                let v = aida_core::toml_quote::toml_string(v);
                write!(
                    f,
                    "[lanes] credential_mode = {v} is not supported; it {ALLOWED}"
                )
            }
        }
    }
}

impl std::error::Error for CredentialModeError {}

impl LaneCredentialMode {
    /// Absent table or key is ambient; anything present but invalid errs.
    // trace:TASK-4306 | ai:claude
    pub(crate) fn from_config(cfg: &toml::Value) -> Result<Self, CredentialModeError> {
        let Some(lanes) = cfg.get("lanes") else {
            return Ok(Self::Ambient);
        };
        let lanes = lanes.as_table().ok_or(CredentialModeError::LanesNotTable)?;
        match lanes.get("credential_mode").map(toml::Value::as_str) {
            None => Ok(Self::Ambient),
            Some(None) => Err(CredentialModeError::NotString),
            Some(Some("ambient")) => Ok(Self::Ambient),
            Some(Some("warn")) => Ok(Self::Warn),
            Some(Some("host-only")) => Ok(Self::HostOnly),
            Some(Some(other)) => Err(CredentialModeError::Unknown(other.to_string())),
        }
    }
}

/// One side of the posture. Names and paths only, never values. Empty means
/// "change nothing".
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub(crate) struct CredentialScope {
    /// The child sees only names `lane_env_allowed` accepts.
    pub(crate) env_allow_list: bool,
    /// Names the launcher must point at an empty directory it owns.
    pub(crate) empty_config_dirs: Vec<&'static str>,
    /// Paths relative to the host home the child must not read.
    pub(crate) masks: Vec<&'static str>,
    /// The vehicle cannot mount masks: the wiring must refuse or report it.
    pub(crate) masks_unenforceable: bool,
    /// Appended to the seat's forced `GIT_CONFIG_COUNT` keys, never replacing them.
    pub(crate) git_config: Vec<(&'static str, &'static str)>,
    /// Set in the child after the allow list.
    pub(crate) env_set: Vec<(&'static str, &'static str)>,
}

/// `enforce`: what a launcher must apply. `report`: what enforcement would withhold.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub(crate) struct CredentialPosture {
    pub(crate) enforce: CredentialScope,
    pub(crate) report: CredentialScope,
}

/// `COMMON` names withheld from a scoped lane; `XDG_CONFIG_HOME` is set by the launcher.
const WITHHELD_COMMON: &[&str] = &[
    "SSH_AUTH_SOCK",
    "GIT_SSH_COMMAND",
    "GIT_CONFIG_GLOBAL",
    "XDG_CONFIG_HOME",
];

/// Whether a scoped lane of `vendor` may see `key`. Exact names only.
// trace:TASK-4306 | ai:claude
pub(crate) fn lane_env_allowed(vendor: Option<&VendorProfile>, key: &str) -> bool {
    let common = COMMON.contains(&key) && !WITHHELD_COMMON.contains(&key);
    let own = vendor.is_some_and(|v| v.own_keys().contains(&key));
    let aida = AMBIENT_AIDA_KEYS.contains(&key)
        || OWNED_KEYS
            .iter()
            .any(|(k, how)| *k == key && *how == Owned::Forwarded);
    common || own || aida
}

fn scope(masks_unenforceable: bool) -> CredentialScope {
    CredentialScope {
        env_allow_list: true,
        empty_config_dirs: vec!["XDG_CONFIG_HOME", "GH_CONFIG_DIR", "GLAB_CONFIG_DIR"],
        masks: vec![
            ".config/gh",
            ".config/glab-cli",
            ".ssh",
            ".git-credentials",
            ".config/git/credentials",
            ".netrc",
            ".cargo/credentials.toml",
            ".cargo/credentials",
        ],
        masks_unenforceable,
        git_config: vec![("credential.helper", ""), ("core.askPass", "")],
        env_set: vec![("GIT_TERMINAL_PROMPT", "0"), ("GCM_INTERACTIVE", "never")],
    }
}

/// The credential posture of one lane launch. Pure. A mode error, an unknown
/// role or an unknown vehicle gives the strictest posture.
// trace:TASK-4306 | ai:claude
pub(crate) fn lane_credential_posture(
    role: Option<AgentSeat>,
    vehicle: Option<ContainmentPosture>,
    mode: &Result<LaneCredentialMode, CredentialModeError>,
) -> CredentialPosture {
    let masks_unenforceable = match vehicle {
        Some(ContainmentPosture::Aida) => false,
        Some(ContainmentPosture::Native) | Some(ContainmentPosture::None) | None => true,
    };
    let scoped = match role {
        // Trivial also writes and publishes work.
        Some(AgentSeat::Implementer) | Some(AgentSeat::Trivial) | None => true,
        Some(AgentSeat::Reviewer)
        | Some(AgentSeat::Advisor)
        | Some(AgentSeat::Integrator)
        | Some(AgentSeat::Product) => false,
    };
    let unknown = role.is_none() || vehicle.is_none();
    let (enforce, report) = match mode {
        Ok(_) if unknown => (true, true),
        Ok(LaneCredentialMode::Ambient) => (false, false),
        Ok(LaneCredentialMode::Warn) => (false, scoped),
        Ok(LaneCredentialMode::HostOnly) | Err(_) => (scoped, scoped),
    };
    let side = |on: bool| on.then(|| scope(masks_unenforceable)).unwrap_or_default();
    CredentialPosture {
        enforce: side(enforce),
        report: side(report),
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

    /// The literal expected result, independent of the module's constants.
    fn posture(enforce: bool, report: bool, masks_unenforceable: bool) -> CredentialPosture {
        let full = CredentialScope {
            env_allow_list: true,
            empty_config_dirs: vec!["XDG_CONFIG_HOME", "GH_CONFIG_DIR", "GLAB_CONFIG_DIR"],
            masks: ".config/gh .config/glab-cli .ssh .git-credentials .config/git/credentials \
                    .netrc .cargo/credentials.toml .cargo/credentials"
                .split_whitespace()
                .collect(),
            masks_unenforceable,
            git_config: vec![("credential.helper", ""), ("core.askPass", "")],
            env_set: vec![("GIT_TERMINAL_PROMPT", "0"), ("GCM_INTERACTIVE", "never")],
        };
        let side = |on: bool| on.then(|| full.clone()).unwrap_or_default();
        CredentialPosture {
            enforce: side(enforce),
            report: side(report),
        }
    }

    // trace:TASK-4306 | ai:claude
    #[test]
    fn credential_mode_parser_values_errors_and_default() {
        let set = |v: &str| mode(&format!("[lanes]\ncredential_mode = {v}\n"));
        assert_eq!(set("\"ambient\""), Ok(M::Ambient));
        assert_eq!(set("\"warn\""), Ok(M::Warn));
        assert_eq!(set("\"host-only\" # c"), Ok(M::HostOnly));
        assert_eq!(
            (mode(""), mode("[lanes]\nx = 1\n")),
            (Ok(M::Ambient), Ok(M::Ambient))
        );
        for bad in ["hostonly", "Host-Only", " warn", "", "off"] {
            let want = Err(CredentialModeError::Unknown(bad.into()));
            assert_eq!(set(&toml::Value::from(bad).to_string()), want, "{bad:?}");
        }
        assert_eq!(set("true"), Err(CredentialModeError::NotString));
        assert_eq!(mode("lanes = 1\n"), Err(CredentialModeError::LanesNotTable));
    }

    // trace:TASK-4306 | ai:claude
    #[test]
    fn credential_posture_every_role_vehicle_and_mode() {
        let roles = [S::Implementer, S::Trivial, S::Reviewer, S::Advisor];
        for role in roles.into_iter().chain([S::Integrator, S::Product]) {
            let scoped = matches!(role, S::Implementer | S::Trivial);
            for vehicle in [V::Aida, V::Native, V::None] {
                let unenf = vehicle != V::Aida;
                let table = [
                    (M::Ambient, posture(false, false, unenf)),
                    (M::Warn, posture(false, scoped, unenf)),
                    (M::HostOnly, posture(scoped, scoped, unenf)),
                ];
                for (m, want) in table {
                    let got = lane_credential_posture(Some(role), Some(vehicle), &Ok(m));
                    assert_eq!(got, want, "{role:?} {vehicle:?} {m:?}");
                }
            }
        }
        let warn = lane_credential_posture(Some(S::Implementer), Some(V::Aida), &Ok(M::Warn));
        assert_eq!(warn.enforce, CredentialScope::default());
        assert_ne!(warn.report, CredentialScope::default());
    }

    // trace:TASK-4306 | ai:claude
    #[test]
    fn credential_posture_unknown_role_vehicle_or_mode_error_is_strictest() {
        let err = || Err(CredentialModeError::Unknown("off".into()));
        let cases = [
            (None, Some(V::Native), Ok(M::Ambient), true),
            (None, Some(V::Aida), Ok(M::Ambient), false),
            (Some(S::Implementer), None, Ok(M::Ambient), true),
            (Some(S::Implementer), Some(V::Aida), err(), false),
            (Some(S::Trivial), None, err(), true),
        ];
        for (role, vehicle, m, unenf) in cases {
            let got = lane_credential_posture(role, vehicle, &m);
            assert_eq!(
                got,
                posture(true, true, unenf),
                "{role:?} {vehicle:?} {m:?}"
            );
        }
    }

    // trace:TASK-4306 | ai:claude
    #[test]
    fn lane_env_allow_list_withholds_tokens_and_passes_exact_names() {
        use aida_core::vendors::LaunchVendor as L;
        let p = VendorProfile::for_vendor;
        let (claude, codex, agy) = (p(L::Claude), p(L::Codex), p(L::Agy));
        let withheld = "CI_JOB_TOKEN GITLAB_TOKEN GH_TOKEN AIDA_GITHUB_TOKEN AIDA_GITLAB_TOKEN \
                        SSH_AUTH_SOCK FOO_TOKEN GIT_SSH_COMMAND GIT_CONFIG_GLOBAL AIDA_ROLE \
                        XDG_CONFIG_HOME GH_CONFIG_DIR GLAB_CONFIG_DIR";
        for (name, vendor) in [
            ("claude", Some(&claude)),
            ("codex", Some(&codex)),
            ("agy", Some(&agy)),
            ("none", None),
        ] {
            for key in withheld.split_whitespace() {
                assert!(!lane_env_allowed(vendor, key), "{name} {key}");
            }
            for key in ["PATH", "HTTPS_PROXY", "AIDA_ROLE_INSTANCE", "AIDA_BIN"] {
                assert!(lane_env_allowed(vendor, key), "{name} {key}");
            }
        }
        assert!(lane_env_allowed(Some(&codex), "OPENAI_API_KEY"));
        assert!(lane_env_allowed(Some(&claude), "ANTHROPIC_API_KEY"));
        assert!(!lane_env_allowed(Some(&claude), "OPENAI_API_KEY"));
        assert!(!lane_env_allowed(None, "OPENAI_API_KEY"));
    }
}
