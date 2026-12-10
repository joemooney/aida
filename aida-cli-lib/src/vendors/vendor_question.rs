//! Whether `aida agent new` asks which vendor to start, and with what default.
// trace:STORY-3801 | ai:codex
use aida_core::vendors::{profile, LaunchVendor};

/// One supported interactive vendor; `blocked` says why it cannot start here.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct VendorRow {
    pub label: &'static str,
    pub token: &'static str,
    pub blocked: Option<String>,
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum VendorDecision {
    /// Ask. `options` holds the default first, then the other startable
    /// vendors, then the blocked ones (shown with their reason, not selectable).
    Ask {
        options: Vec<VendorRow>,
        default: &'static str,
    },
    /// No question. `None` keeps the historical fallback unchanged.
    Use(Option<String>),
}

/// Pure decision: the given vendor wins, no terminal or fewer than two
/// startable vendors keeps today's default, otherwise ask.
// trace:STORY-3801 | ai:codex
pub(crate) fn decide_vendor(
    given: Option<&str>,
    is_tty: bool,
    rows: &[VendorRow],
    configured: Option<&str>,
) -> VendorDecision {
    if let Some(given) = given {
        return VendorDecision::Use(Some(given.to_string()));
    }
    if !is_tty {
        return VendorDecision::Use(configured.map(str::to_string));
    }
    let startable: Vec<&VendorRow> = rows.iter().filter(|r| r.blocked.is_none()).collect();
    if startable.len() < 2 {
        let only = startable.first().map(|r| r.token.to_string());
        return VendorDecision::Use(configured.map(str::to_string).or(only));
    }
    let wanted = configured
        .and_then(|c| LaunchVendor::parse(c.trim()).ok())
        .unwrap_or(LaunchVendor::Claude)
        .as_str();
    let default = startable
        .iter()
        .find(|r| r.token == wanted)
        .unwrap_or(&startable[0])
        .token;
    let mut options: Vec<VendorRow> = rows.to_vec();
    options.sort_by_key(|r| (r.token != default, r.blocked.is_some()));
    VendorDecision::Ask { options, default }
}

/// The supported interactive vendors with why each cannot start here, if so.
// trace:STORY-3801 | ai:codex
pub(crate) fn installed_vendor_rows(project_root: &std::path::Path) -> Vec<VendorRow> {
    let selection = crate::init_cmd::read_enabled_agent_selection(project_root);
    crate::agent_launch::agent_type_picker_choices()
        .into_iter()
        .map(|(label, token)| {
            let executable = LaunchVendor::parse(token)
                .map(|v| profile(v).executable)
                .unwrap_or(token);
            let blocked = if selection
                .is_some_and(|s| !crate::agent_launch::agent_selection_allows_agent_type(s, token))
            {
                Some("disabled by `[agents] enabled`".to_string())
            } else if crate::which_binary(executable).is_none() {
                Some(format!("not installed (`{executable}` is not on PATH)"))
            } else {
                None
            };
            VendorRow {
                label,
                token,
                blocked,
            }
        })
        .collect()
}

#[cfg(test)]
mod story_3801_vendor_question_tests {
    use super::*;

    fn rows(blocked: [Option<&str>; 3]) -> Vec<VendorRow> {
        let tokens = ["claude", "codex", "antigravity"];
        let zipped = tokens.into_iter().zip(blocked);
        let to_row = |(token, b): (&'static str, Option<&str>)| VendorRow {
            label: token,
            token,
            blocked: b.map(str::to_string),
        };
        zipped.map(to_row).collect()
    }

    fn use_(vendor: Option<&str>) -> VendorDecision {
        VendorDecision::Use(vendor.map(str::to_string))
    }

    #[test]
    fn story_3801_two_installed_tty_asks_with_configured_default_first() {
        let two = rows([None, None, Some("not installed")]);
        let asked = decide_vendor(None, true, &two, Some("codex"));
        let VendorDecision::Ask { options, default } = asked else {
            panic!("expected a question, got {asked:?}");
        };
        assert_eq!(
            (default, options[0].token, options[1].token),
            ("codex", "codex", "claude")
        );
        let fallback = decide_vendor(None, true, &two, None);
        assert!(matches!(
            fallback,
            VendorDecision::Ask {
                default: "claude",
                ..
            }
        ));
    }

    #[test]
    fn story_3801_given_vendor_or_no_tty_or_one_installed_never_asks() {
        let two = rows([None, None, None]);
        assert_eq!(
            decide_vendor(Some("codex"), true, &two, Some("claude")),
            use_(Some("codex"))
        );
        assert_eq!(
            decide_vendor(None, false, &two, Some("codex")),
            use_(Some("codex"))
        );
        assert_eq!(decide_vendor(None, false, &two, None), use_(None));
        let one = rows([Some("not installed"), None, Some("not installed")]);
        assert_eq!(decide_vendor(None, true, &one, None), use_(Some("codex")));
    }

    #[test]
    fn story_3801_blocked_vendor_shows_reason_and_is_not_default() {
        let disabled = Some("disabled by `[agents] enabled`");
        let asked = decide_vendor(None, true, &rows([None, disabled, None]), Some("codex"));
        let VendorDecision::Ask { options, default } = asked else {
            panic!("expected a question, got {asked:?}");
        };
        assert_eq!(default, "claude");
        let last = options.last().unwrap();
        assert_eq!((last.token, last.blocked.as_deref()), ("codex", disabled));
    }
}
