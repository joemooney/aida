//! Whether `aida agent new` asks which vendor to start, and with what default.
// trace:STORY-3801 | ai:codex
use crate::agent_launch::AgentLaunchConfig;
use crate::agent_launch_args::AgentNewOptions;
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

/// Whether the vendor and reasoning questions may be asked: a person is at
/// the terminal and the project did not set `[agents] ask = false`.
// trace:STORY-3801 | ai:claude
pub(crate) fn questions_on(project_root: &std::path::Path, interactive: bool) -> bool {
    interactive && aida_core::agents_config::resolve_agent_new_ask(project_root)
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

/// The reasoning-level choice that passes no option to the vendor.
pub(crate) const VENDOR_DEFAULT: &str = "vendor default";

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum EffortDecision {
    /// Ask. `options` holds the default first, then the remaining choices.
    Ask {
        options: Vec<String>,
        default: String,
    },
    /// No question. `None` passes no reasoning option, as before.
    Use(Option<String>),
}

/// Pure decision: a given level wins, no terminal or a vendor without a
/// reasoning option keeps today's launch, otherwise ask with the configured
/// level (or the vendor's own default) first.
// trace:STORY-3801 | ai:claude
pub(crate) fn decide_effort(
    given: Option<&str>,
    is_tty: bool,
    levels: Option<&[&str]>,
    configured: Option<&str>,
) -> EffortDecision {
    let levels = levels.filter(|levels| !levels.is_empty());
    let (true, None, Some(levels)) = (is_tty, given, levels) else {
        return EffortDecision::Use(given.map(str::to_string));
    };
    let default = configured
        .filter(|c| levels.contains(c))
        .unwrap_or(VENDOR_DEFAULT);
    let rest = std::iter::once(VENDOR_DEFAULT).chain(levels.iter().copied());
    let options = std::iter::once(default)
        .chain(rest.filter(|level| *level != default))
        .map(str::to_string)
        .collect();
    let default = default.to_string();
    EffortDecision::Ask { options, default }
}

/// The level a picked choice passes; "vendor default" passes none.
// trace:STORY-3801 | ai:claude
pub(crate) fn effort_for_choice(choice: &str) -> Option<String> {
    (choice != VENDOR_DEFAULT).then(|| choice.to_string())
}

/// What `aida agent new` left open for its launcher to ask. Every other
/// launcher sees the default, which asks nothing.
// trace:STORY-3801 | ai:claude
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct OpenQuestions {
    pub vendor_typed: bool,
    pub vendor_asked: bool,
    pub role_typed: bool,
    pub effort: bool,
}

static OPEN_QUESTIONS: std::sync::Mutex<Option<OpenQuestions>> = std::sync::Mutex::new(None);

fn open_questions() -> std::sync::MutexGuard<'static, Option<OpenQuestions>> {
    OPEN_QUESTIONS.lock().unwrap_or_else(|e| e.into_inner())
}

pub(crate) fn set_open_questions(open: OpenQuestions) {
    *open_questions() = Some(open);
}

pub(crate) fn take_open_questions() -> OpenQuestions {
    open_questions().take().unwrap_or_default()
}

/// Whether the reasoning level is still open: a person is at the terminal and
/// the command line named no level, model, role, resume target or `--bg`.
// trace:STORY-3801 | ai:claude
pub(crate) fn effort_open(options: &AgentNewOptions, interactive: bool) -> bool {
    interactive
        && !options.bg
        && [
            &options.effort,
            &options.model,
            &options.role,
            &options.resume,
        ]
        .iter()
        .all(|given| given.is_none())
}

/// The reasoning levels this launch can take; `None` when the vendor has no
/// such option or the assembled flags already set one.
// trace:STORY-3801 | ai:claude
pub(crate) fn launch_effort_levels(
    agent_type: &str,
    args: &[String],
) -> Option<&'static [&'static str]> {
    let review = super::review_runner::review_vendor(agent_type).ok()?;
    let flags = args.split(|a| a == "--").next().unwrap_or_default();
    let set = (0..flags.len()).any(|i| review.effort_arg_count(&flags[i..]) > 0);
    (!set && (review.effort_as_config || review.effort_flag.is_some())).then_some(review.efforts)
}

/// The level configured for this vendor and the role's seat.
// trace:STORY-3801 | ai:claude
pub(crate) fn configured_effort(
    project_root: &std::path::Path,
    config: &AgentLaunchConfig,
    role: Option<&str>,
) -> Option<String> {
    use aida_core::agents_config::{resolve_agent_tuning, AgentSeat::*};
    let vendor = profile(LaunchVendor::parse(config.agent_type).ok()?).session_name;
    let seat = [Implementer, Reviewer, Advisor, Integrator, Product, Trivial]
        .into_iter()
        .find(|seat| role.map(str::trim) == Some(seat.as_str()))?;
    resolve_agent_tuning(project_root, vendor, seat).effort
}

/// The one-line `aida agent new` command that repeats this choice without
/// questions: the typed arguments with the picked vendor after `new` and the
/// picked level after the vendor.
// trace:STORY-3801 | ai:claude
pub(crate) fn repeat_command(
    args: &[String],
    vendor: Option<&str>,
    effort: Option<&str>,
) -> String {
    let mut words: Vec<String> = args.to_vec();
    let new_at = words
        .windows(2)
        .position(|w| w[0] == "agent" && w[1] == "new")
        .map_or(words.len(), |at| at + 2)
        .min(words.len());
    let vendor_at = match vendor {
        Some(vendor) => {
            words.insert(new_at, vendor.to_string());
            new_at
        }
        None => words[new_at..]
            .iter()
            .position(|w| !w.starts_with('-'))
            .map_or(words.len(), |i| new_at + i),
    };
    if let Some(effort) = effort {
        let at = (vendor_at + 1).min(words.len());
        words.splice(at..at, ["--effort".to_string(), effort.to_string()]);
    }
    let quoted = words.iter().map(|w| crate::cast_recording::shell_quote(w));
    std::iter::once("aida".to_string())
        .chain(quoted)
        .collect::<Vec<_>>()
        .join(" ")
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

    const LEVELS: &[&str] = &["low", "medium", "high"];

    fn ask(options: &[&str], default: &str) -> EffortDecision {
        let options = options.iter().map(|o| o.to_string()).collect();
        let default = default.to_string();
        EffortDecision::Ask { options, default }
    }

    #[test]
    fn story_3801_effort_asked_at_tty_with_configured_or_vendor_default_first() {
        assert_eq!(
            decide_effort(None, true, Some(LEVELS), Some("high")),
            ask(&["high", VENDOR_DEFAULT, "low", "medium"], "high")
        );
        let unconfigured = ask(&[VENDOR_DEFAULT, "low", "medium", "high"], VENDOR_DEFAULT);
        assert_eq!(decide_effort(None, true, Some(LEVELS), None), unconfigured);
        let unknown = decide_effort(None, true, Some(LEVELS), Some("turbo"));
        assert_eq!(unknown, unconfigured);
    }

    #[test]
    fn story_3801_given_effort_or_no_tty_or_no_levels_never_asks_effort() {
        let given = decide_effort(Some("low"), true, Some(LEVELS), Some("high"));
        assert_eq!(given, EffortDecision::Use(Some("low".to_string())));
        let no_tty = decide_effort(None, false, Some(LEVELS), Some("high"));
        assert_eq!(no_tty, EffortDecision::Use(None));
        for levels in [None, Some(&[][..])] {
            assert_eq!(
                decide_effort(None, true, levels, Some("high")),
                EffortDecision::Use(None)
            );
        }
    }

    #[test]
    fn story_3801_effort_is_open_only_for_an_undecided_interactive_launch() {
        let given = |set: fn(&mut AgentNewOptions)| {
            let mut options = AgentNewOptions::default();
            set(&mut options);
            options
        };
        assert!(effort_open(&AgentNewOptions::default(), true));
        assert!(!effort_open(&AgentNewOptions::default(), false));
        for decided in [
            given(|o| o.effort = Some("low".into())),
            given(|o| o.model = Some("m".into())),
            given(|o| o.role = Some("implementer".into())),
            given(|o| o.resume = Some("latest".into())),
            given(|o| o.bg = true),
        ] {
            assert!(!effort_open(&decided, true), "{decided:?}");
        }
    }

    #[test]
    fn story_3801_vendor_default_choice_passes_no_effort_argument() {
        assert_eq!(effort_for_choice(VENDOR_DEFAULT), None);
        assert_eq!(effort_for_choice("high"), Some("high".to_string()));
    }

    #[test]
    fn story_3801_repeat_command_reproduces_vendor_and_level() {
        let args = |words: &[&str]| words.iter().map(|w| w.to_string()).collect::<Vec<_>>();
        let bare = args(&["agent", "new", "--role", "implementer"]);
        assert_eq!(
            repeat_command(&bare, Some("codex"), Some("high")),
            "aida agent new codex --effort high --role implementer"
        );
        assert_eq!(
            repeat_command(&bare, Some("codex"), None),
            "aida agent new codex --role implementer"
        );
        let explicit = args(&["agent", "new", "--git-read-only", "claude", "--name", "a b"]);
        assert_eq!(
            repeat_command(&explicit, None, Some("max")),
            "aida agent new --git-read-only claude --effort max --name 'a b'"
        );
    }

    #[test]
    fn story_3801_agents_ask_false_turns_both_questions_off() {
        use aida_core::agents_config::resolve_agent_new_ask_from as ask_from;
        let tmp = tempfile::tempdir().unwrap();
        let project = tmp.path().join("project");
        std::fs::create_dir_all(project.join(".aida")).unwrap();
        let config = project.join(".aida/config.toml");
        let two = rows([None, None, Some("not installed")]);
        let options = AgentNewOptions::default();
        // Absent (no file, or no key): both questions stay open at a terminal.
        assert!(ask_from(None, Some(&config), None));
        std::fs::write(&config, "[agents]\nvendor = \"codex\"\n").unwrap();
        let on = ask_from(None, Some(&config), None);
        let asked = decide_vendor(None, on, &two, Some("codex"));
        assert!(matches!(asked, VendorDecision::Ask { .. }), "{asked:?}");
        assert!(effort_open(&options, on));
        // The project file wins over any global `~/.aida/agents.toml`.
        std::fs::write(&config, "[agents]\nvendor = \"codex\"\nask = false\n").unwrap();
        let off = questions_on(&project, true);
        assert_eq!(
            decide_vendor(None, off, &two, Some("codex")),
            use_(Some("codex"))
        );
        assert!(!effort_open(&options, off));
        // `ask = true` and a malformed value keep today's behaviour.
        for body in ["[agents]\nask = true\n", "[agents]\nask = \"no\"\n"] {
            std::fs::write(&config, body).unwrap();
            assert!(ask_from(None, Some(&config), None), "{body}");
        }
        assert!(!questions_on(&project, false));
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
