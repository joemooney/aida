//! The project's landing policy: the `[landing]` section of
//! `.aida/config.toml`. Every landing choice is a setting; the defaults are
//! the CI-gated behaviour AIDA had before the setting existed.
//!
//! The policy relaxes or tightens what a merge waits for, so it is read only
//! from the config on the trusted default branch, never from a feature
//! branch's own copy. A missing, unreadable or malformed value falls back to
//! its default (the stricter behaviour) with a warning; it never fails open.
// trace:STORY-2897 | ai:claude

use std::path::Path;

/// The check every required-check set must contain (advisor condition C1).
pub(crate) const MERGE_HOLD_GATE: &str = crate::ci_gate::HOLD_GATE_CHECK;

/// What a merge into the default branch waits for.
// trace:STORY-2897 | ai:claude
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) enum LandingMode {
    /// A merge waits for CI on the head (and full CI where the repo tiers
    /// it). The default.
    #[default]
    CiGated,
    /// A merge waits for an independent approval at the exact head and no
    /// hold; CI runs after the merge.
    ReviewGated,
}

/// Who performs the merge.
// trace:STORY-2897 | ai:claude
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) enum Merger {
    /// Anyone who passes the gates. The default. In `review-gated` mode the
    /// merging session must also have authored none of the change (as it
    /// must under `Advisor`).
    #[default]
    AnyNonAuthor,
    /// Only the advisor seat (or the operator at a terminal) merges; other
    /// seats report a ready change.
    Advisor,
}

/// Which default-branch commits the live binary is promoted from.
// trace:STORY-2897 | ai:claude
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) enum PromoteFrom {
    /// A clean default-branch checkout equal to its remote. The default.
    #[default]
    CleanMain,
    /// Additionally, every required CI check is green on that exact commit.
    GreenMain,
    /// Every test failing at the commit also fails at the promoted commit,
    /// and the smoke test passes (`promotion_failures`). Missing CI evidence
    /// refuses; it never weakens to `clean-main`.
    // trace:STORY-2912 | ai:claude
    NoNewFailures,
}

// trace:BUG-2725 | ai:codex
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) enum CiBaseFreshness {
    #[default]
    Strict,
    CleanMerge,
}

// trace:TASK-HOME-2140 | ai:codex
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) enum TrainCi {
    #[default]
    Always,
    SkipIdentical,
    SkipDisjoint,
}

macro_rules! setting_enum {
    ($ty:ident, $key:literal, [$($variant:ident => $word:literal),+ $(,)?]) => {
        impl $ty {
            /// The accepted setting values, default first.
            pub(crate) const ALLOWED: &'static [&'static str] = &[$($word),+];

            pub(crate) fn as_str(self) -> &'static str {
                match self {
                    $(Self::$variant => $word),+
                }
            }

            /// Parse a configured value; an unknown one names the allowed values.
            pub(crate) fn parse(value: &str) -> Result<Self, String> {
                match value.trim() {
                    $($word => Ok(Self::$variant),)+
                    other => Err(format!(
                        "`[landing] {}` is set to `{other}`, which is not a known value; \
                         allowed values: {}",
                        $key,
                        Self::ALLOWED.join(", ")
                    )),
                }
            }
        }
    };
}

setting_enum!(LandingMode, "mode", [CiGated => "ci-gated", ReviewGated => "review-gated"]);
setting_enum!(CiBaseFreshness, "ci_base_freshness", [Strict => "strict", CleanMerge => "clean-merge"]);
setting_enum!(TrainCi, "train_ci", [Always => "always", SkipIdentical => "skip-identical", SkipDisjoint => "skip-disjoint"]);
setting_enum!(Merger, "merger", [AnyNonAuthor => "any-non-author", Advisor => "advisor"]);
setting_enum!(PromoteFrom, "promote_live_binary_from", [CleanMain => "clean-main", GreenMain => "green-main", NoNewFailures => "no-new-failures"]);

/// The default required checks of a CI-gated default branch.
pub(crate) const DEFAULT_CI_GATED_CHECKS: &[&str] = &[MERGE_HOLD_GATE, "Build (ubuntu-latest)"];
/// The default required checks of a review-gated default branch.
pub(crate) const DEFAULT_REVIEW_GATED_CHECKS: &[&str] = &[MERGE_HOLD_GATE];

/// The default `red_main.fix_window`: two hours.
pub(crate) const DEFAULT_RED_MAIN_FIX_WINDOW: std::time::Duration =
    std::time::Duration::from_secs(2 * 3600);

/// The automatic train's member cap when `max_prs_per_train` is unset.
// trace:TASK-3912 | ai:claude
pub(crate) const DEFAULT_AUTO_TRAIN_MAX: usize = 10;

/// The `[landing]` key that lets the automatic train land supervised PRs
/// under an active mandate.
// trace:STORY-3181 | ai:claude
pub(crate) const AUTO_TRAIN_SUPERVISED_KEY: &str = "auto_train_supervised_under_mandate";

/// The resolved `[landing]` policy.
// trace:STORY-2897 | ai:claude
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct LandingPolicy {
    pub(crate) pr_display_ttl: std::time::Duration,
    pub(crate) watch_host: Option<String>,
    pub(crate) mode: LandingMode,
    pub(crate) ci_base_freshness: CiBaseFreshness,
    pub(crate) train_ci: TrainCi,
    pub(crate) merger: Merger,
    pub(crate) promote_from: PromoteFrom,
    /// `required_checks.ci_gated`: the forge's required checks in CI-gated
    /// mode, and the full CI set that green-main promotion reads.
    pub(crate) ci_gated_checks: Vec<String>,
    /// `required_checks.review_gated`.
    pub(crate) review_gated_checks: Vec<String>,
    /// `red_main.fix_window`: how long a confirmed red main may wait for a
    /// fix before the red-main watch recommends a revert.
    // trace:STORY-2897 | ai:claude
    pub(crate) red_main_fix_window: std::time::Duration,
    pub(crate) report_fix_item: bool,
    /// `max_prs_per_train`: at most this many PRs per automatic train; the
    /// rest wait for the next one. `None` (unset) keeps
    /// [`DEFAULT_AUTO_TRAIN_MAX`].
    // trace:TASK-3912 | ai:claude
    pub(crate) max_prs_per_train: Option<usize>,
    /// `auto_train_supervised_under_mandate`: whether the automatic train
    /// may land a supervised PR that an active mandate covers. Off (the
    /// default), the automatic pass refuses every supervised PR.
    // trace:STORY-3181 | ai:claude
    pub(crate) auto_train_supervised_under_mandate: bool,
    pub(crate) promotion_holds: bool, // trace:TASK-4027 | ai:codex
    /// Values that fell back to their default, each with its reason.
    pub(crate) warnings: Vec<String>,
    /// Keys the config sets validly (`required_checks.<mode>` for lists).
    pub(crate) explicit: Vec<&'static str>,
    /// Keys the config sets but that fell back to their default.
    pub(crate) invalid: Vec<&'static str>,
}

/// Where an effective `[landing]` value came from.
// trace:STORY-2897 | ai:claude
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Origin {
    Default,
    Explicit,
    Invalid,
}

impl Default for LandingPolicy {
    fn default() -> Self {
        Self {
            pr_display_ttl: std::time::Duration::from_secs(10),
            watch_host: None,
            mode: LandingMode::default(),
            ci_base_freshness: Default::default(),
            train_ci: Default::default(),
            merger: Merger::default(),
            promote_from: PromoteFrom::default(),
            ci_gated_checks: owned(DEFAULT_CI_GATED_CHECKS),
            review_gated_checks: owned(DEFAULT_REVIEW_GATED_CHECKS),
            red_main_fix_window: DEFAULT_RED_MAIN_FIX_WINDOW,
            report_fix_item: false,
            max_prs_per_train: None,
            auto_train_supervised_under_mandate: false,
            promotion_holds: false,
            warnings: Vec::new(),
            explicit: Vec::new(),
            invalid: Vec::new(),
        }
    }
}

fn owned(names: &[&str]) -> Vec<String> {
    names.iter().map(|s| s.to_string()).collect()
}

// trace:TASK-3903 | ai:codex
// trace:BUG-2894 | ai:codex
pub(crate) fn registered_watch_host(store: &Path, host: &str) -> anyhow::Result<bool> {
    let nodes = aida_core::node::NodeRegistry::load(&store.join("registry/nodes.toml"))?;
    if let Some(entry) = nodes.get(host) {
        return Ok(entry.retired_at.is_none());
    }
    // The shared registry folds case and includes retired rows. Refuse a
    // differently spelled row before consulting it for label or root IDs.
    if host.len() != 32
        || !host.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
        || nodes
            .nodes
            .iter()
            .any(|row| row.id.eq_ignore_ascii_case(host))
    {
        return Ok(false);
    }
    Ok(aida_core::allocation_authority::registered_node_ids(store)?.contains(host))
}

impl LandingPolicy {
    /// How many PRs the automatic train admits into one train.
    // trace:TASK-3912 | ai:claude
    pub(crate) fn auto_train_max(&self) -> usize {
        self.max_prs_per_train.unwrap_or(DEFAULT_AUTO_TRAIN_MAX)
    }

    // trace:TASK-3903 | ai:codex
    pub(crate) fn watch_host_advisory(&self, store: &Path) -> Option<String> {
        if let Some(warning) = self
            .warnings
            .iter()
            .find(|w| w.starts_with("[landing] watch_host "))
        {
            return Some(warning.clone());
        }
        if let Some(host) = &self.watch_host {
            return match registered_watch_host(store, host) {
                Ok(true) => None,
                Ok(false) => Some(format!("[landing] watch_host '{host}' is not a registered node; every clone runs the red-main watch")),
                Err(err) => Some(format!("[landing] watch_host '{host}' registry lookup failed: {err}; every clone runs the red-main watch")),
            };
        }
        Some("no landing-watch host is designated; every clone runs the red-main watch (set [landing] watch_host to dedupe)".into())
    }

    pub(crate) fn clean_merge_train(&self) -> bool {
        self.mode == LandingMode::CiGated && self.ci_base_freshness == CiBaseFreshness::CleanMerge
    }

    /// Parse the `[landing]` section of a config body. Never fails: a bad
    /// value keeps its default and records a warning.
    // trace:STORY-2897 | ai:claude
    pub(crate) fn from_config(config: Option<&toml::Value>) -> Self {
        let mut policy = Self::default();
        let Some(section) = config.and_then(|c| c.get("landing")) else {
            return policy;
        };
        if !section.is_table() {
            policy
                .warnings
                .push("`[landing]` must be a table; landing uses its defaults".to_string());
            return policy;
        }
        macro_rules! read {
            ($field:ident, $ty:ident, $key:literal) => {
                if let Some(value) = section.get($key) {
                    match value.as_str().map($ty::parse) {
                        Some(Ok(v)) => {
                            policy.$field = v;
                            policy.explicit.push($key);
                        }
                        Some(Err(e)) => {
                            policy.invalid.push($key);
                            policy
                                .warnings
                                .push(format!("{e}; using `{}`", policy.$field.as_str()));
                        }
                        None => {
                            policy.invalid.push($key);
                            policy.warnings.push(format!(
                                "`[landing] {}` must be a string; using `{}`",
                                $key,
                                policy.$field.as_str()
                            ));
                        }
                    }
                }
            };
        }
        // trace:TASK-3903 | ai:codex
        if let Some(value) = section.get("watch_host") {
            if let Some(host) = value
                .as_str()
                .filter(|s| aida_core::node::validate_node_id(s).is_ok())
            {
                policy.watch_host = Some(host.to_owned());
                policy.explicit.push("watch_host");
            } else {
                policy.invalid.push("watch_host");
                policy
                    .warnings
                    .push(format!("[landing] watch_host {value} is not a node id; every clone runs the red-main watch"));
            }
        }
        if let Some(value) = section.get("promotion_holds") {
            match value.as_bool() {
                Some(on) => {
                    policy.promotion_holds = on;
                    policy.explicit.push("promotion_holds");
                }
                None => policy.invalid.push("promotion_holds"),
            }
        }
        if let Some(secs) = section
            .get("pr_display_ttl_secs")
            .and_then(toml::Value::as_integer)
            .and_then(|n| u64::try_from(n).ok())
        {
            policy.pr_display_ttl = std::time::Duration::from_secs(secs);
        }
        read!(mode, LandingMode, "mode");
        // Train routing is not part of `[landing]` yet: say so rather than
        // show a knob that changes nothing.
        if section.get("use_train").is_some() {
            policy.invalid.push("use_train");
            policy.warnings.push(
                "`[landing] use_train` is not yet supported (S1t); train routing is unchanged"
                    .to_string(),
            );
        }
        read!(ci_base_freshness, CiBaseFreshness, "ci_base_freshness");
        read!(train_ci, TrainCi, "train_ci");
        read!(merger, Merger, "merger");
        // trace:TASK-HOME-2143 | ai:codex
        if policy.mode == LandingMode::ReviewGated {
            policy.promote_from = PromoteFrom::GreenMain;
        }
        read!(promote_from, PromoteFrom, "promote_live_binary_from");
        // trace:TASK-3912 | ai:claude
        if let Some(value) = section.get("max_prs_per_train") {
            match value.as_integer().filter(|n| *n >= 1) {
                Some(n) => {
                    policy.max_prs_per_train = Some(usize::try_from(n).unwrap_or(usize::MAX));
                    policy.explicit.push("max_prs_per_train");
                }
                None => {
                    policy.invalid.push("max_prs_per_train");
                    policy.warnings.push(format!(
                        "`[landing] max_prs_per_train` must be a positive integer; using \
                         {DEFAULT_AUTO_TRAIN_MAX}"
                    ));
                }
            }
        }
        // trace:STORY-3181 | ai:claude
        if let Some(value) = section.get(AUTO_TRAIN_SUPERVISED_KEY) {
            match value.as_bool() {
                Some(on) => {
                    policy.auto_train_supervised_under_mandate = on;
                    policy.explicit.push(AUTO_TRAIN_SUPERVISED_KEY);
                }
                None => {
                    policy.invalid.push(AUTO_TRAIN_SUPERVISED_KEY);
                    policy.warnings.push(format!(
                        "`[landing] {AUTO_TRAIN_SUPERVISED_KEY}` must be true or false; using \
                         false"
                    ));
                }
            }
        }
        // trace:STORY-2897 | ai:claude
        if let Some(red_main) = section.get("red_main") {
            if let Some(value) = red_main.get("fix_item") {
                match value.as_str() {
                    Some("report") => policy.report_fix_item = true,
                    Some("off") => {}
                    _ => policy.warnings.push(format!(
                        "`[landing] red_main.fix_item` {value} is unsupported; using `off`"
                    )),
                }
            }
            match red_main.get("fix_window").map(fix_window) {
                None if red_main.is_table() => {}
                Some(Ok(window)) => {
                    policy.red_main_fix_window = window;
                    policy.explicit.push("red_main.fix_window");
                }
                Some(Err(why)) => {
                    policy.invalid.push("red_main.fix_window");
                    policy
                        .warnings
                        .push(format!("`[landing] red_main.fix_window` {why}; using `2h`"));
                }
                None => {
                    policy.invalid.push("red_main.fix_window");
                    policy.warnings.push(
                        "`[landing] red_main` must be a table; using `fix_window = \"2h\"`"
                            .to_string(),
                    );
                }
            }
        }
        if let Some(checks) = section.get("required_checks") {
            if !checks.is_table() {
                policy.invalid.push("required_checks");
                policy.warnings.push(
                    "`[landing] required_checks` must be a table of check lists; using the \
                     default lists"
                        .to_string(),
                );
                return policy;
            }
            for (key, label, default) in [
                (
                    "ci_gated",
                    "required_checks.ci_gated",
                    DEFAULT_CI_GATED_CHECKS,
                ),
                (
                    "review_gated",
                    "required_checks.review_gated",
                    DEFAULT_REVIEW_GATED_CHECKS,
                ),
            ] {
                let Some(value) = checks.get(key) else {
                    continue;
                };
                let field = if key == "ci_gated" {
                    &mut policy.ci_gated_checks
                } else {
                    &mut policy.review_gated_checks
                };
                match check_list(value) {
                    Ok(list) => {
                        *field = list;
                        policy.explicit.push(label);
                    }
                    Err(why) => {
                        *field = owned(default);
                        policy.invalid.push(label);
                        policy.warnings.push(format!(
                            "`[landing] {label}` {why}; using {}",
                            default.join(", ")
                        ));
                    }
                }
            }
        }
        policy
    }

    /// Why the automatic train does not land a supervised PR under this
    /// policy, or `None` once it may. Off, the refusal names the setting.
    /// On, the landing path is not built yet (the mandate cover and the
    /// pre-merge recheck come in later slices), so it still refuses.
    // trace:STORY-3181 | ai:claude
    pub(crate) fn auto_train_supervised_refusal(&self) -> Option<String> {
        Some(if self.auto_train_supervised_under_mandate {
            format!(
                "`[landing] {AUTO_TRAIN_SUPERVISED_KEY}` is on, but this build of the automatic \
                 train does not land supervised PRs yet; a human ships it"
            )
        } else {
            format!(
                "the automatic train does not land supervised PRs (`[landing] \
                 {AUTO_TRAIN_SUPERVISED_KEY}` is off); a human ships it"
            )
        })
    }

    /// Where a knob's effective value came from: `Explicit` when the
    /// default branch's config sets it validly, `Invalid` when it is set but
    /// fell back to its default, `Default` when it is not set.
    // trace:STORY-2897 | ai:claude
    pub(crate) fn origin(&self, key: &str) -> Origin {
        if self.invalid.contains(&key) {
            Origin::Invalid
        } else if self.explicit.contains(&key) {
            Origin::Explicit
        } else {
            Origin::Default
        }
    }

    /// The required-check set the forge should enforce in the current mode.
    pub(crate) fn required_checks(&self) -> &[String] {
        match self.mode {
            LandingMode::CiGated => &self.ci_gated_checks,
            LandingMode::ReviewGated => &self.review_gated_checks,
        }
    }

    /// Whether `aida pr ship` waits for CI on the head before merging.
    pub(crate) fn waits_for_ci(&self) -> bool {
        self.mode == LandingMode::CiGated
    }

    /// Whether only the advisor seat (or the operator at a terminal) may
    /// merge: the internal merger setting, and always in review-gated mode
    /// (operator direction 2026-11-18 10:37: the merger is the advisor).
    // trace:STORY-2903 | ai:claude
    pub(crate) fn advisor_merges(&self) -> bool {
        self.merger == Merger::Advisor || self.mode == LandingMode::ReviewGated
    }
}

/// A `red_main.fix_window` duration (`"2h"`, `"90m"`, `"1h30m"`): at least
/// one minute and at most a week.
// trace:STORY-2897 | ai:claude
fn fix_window(value: &toml::Value) -> Result<std::time::Duration, String> {
    let text = value.as_str().ok_or("must be a duration such as \"2h\"")?;
    let secs = crate::presence::parse_duration_secs(text)
        .ok_or_else(|| format!("is `{text}`, which is not a duration such as \"2h\" or \"90m\""))?;
    if !(60..=7 * 24 * 3600).contains(&secs) {
        return Err(format!("is `{text}`, outside one minute to one week"));
    }
    Ok(std::time::Duration::from_secs(secs))
}

/// PURE: a duration as the settings write it, without losing any part:
/// `2h`, `1h30m`, `1m30s`, `45s`.
// trace:STORY-2897 | ai:claude
pub(crate) fn duration_text(duration: std::time::Duration) -> String {
    let secs = duration.as_secs();
    let (h, m, s) = (secs / 3600, secs % 3600 / 60, secs % 60);
    let mut out = String::new();
    if h > 0 {
        out.push_str(&format!("{h}h"));
    }
    if m > 0 {
        out.push_str(&format!("{m}m"));
    }
    if s > 0 || out.is_empty() {
        out.push_str(&format!("{s}s"));
    }
    out
}

/// A required-check list: non-empty strings, no duplicates, and always
/// containing `merge-hold-gate` (advisor condition C1).
fn check_list(value: &toml::Value) -> Result<Vec<String>, String> {
    let items = value.as_array().ok_or("must be a list of check names")?;
    let mut out: Vec<String> = Vec::new();
    for item in items {
        let name = item
            .as_str()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or("must contain only non-empty check names")?;
        if !out.iter().any(|n| n == name) {
            out.push(name.to_string());
        }
    }
    if !out.iter().any(|n| n == MERGE_HOLD_GATE) {
        return Err(format!("must contain `{MERGE_HOLD_GATE}`"));
    }
    Ok(out)
}

/// The landing policy of the project at `root`, from the default branch's
/// config (local refs only, never the worktree copy). No trusted config
/// means the defaults.
// trace:STORY-2897 | ai:claude
pub(crate) fn load(root: &Path) -> LandingPolicy {
    from_body(crate::trusted_config::read_trusted_config_toml_local(root).as_deref())
}

/// The final merge check needs a readable policy or evidence that it can use
/// the defaults. Keep parsing and local branch selection aligned with `load`.
// trace:TASK-HOME-2159 | ai:codex
pub(crate) fn load_for_merge(root: &Path) -> Result<LandingPolicy, String> {
    use crate::trusted_config;

    if let Some(sha) = trusted_config::local_trusted_default_branch_sha(root) {
        let body = trusted_config::read_config_at_sha_for_merge(root, &sha)?;
        return Ok(from_body(body.as_deref()));
    }
    match trusted_config::findings_default_branch_sha(root) {
        Ok(None) => Ok(LandingPolicy::default()),
        Err(_) if trusted_config::origin_head_target_is_absent(root) => {
            Ok(LandingPolicy::default())
        }
        Ok(Some(_)) => {
            Err("the local default branch commit could not be resolved on the first read".into())
        }
        Err(why) => Err(format!(
            "could not resolve the local default branch commit: {why:#}"
        )),
    }
}

/// The policy of a trusted config body (`None`: no config, the defaults).
// trace:STORY-2897 | ai:claude
pub(crate) fn from_body(body: Option<&str>) -> LandingPolicy {
    let parsed = body.map(str::parse::<toml::Value>);
    match parsed {
        Some(Ok(value)) => LandingPolicy::from_config(Some(&value)),
        Some(Err(e)) => LandingPolicy {
            warnings: vec![format!(
                "the default branch's .aida/config.toml does not parse ({e}). The project's merge settings are not in force. Landing uses its defaults."
            )],
            ..LandingPolicy::default()
        },
        None => LandingPolicy::default(),
    }
}

/// The landing policy for a decision that must not default under
/// uncertainty (the auto-train's choice to run, STORY-2905): no trusted
/// default branch, a config that exists but cannot be read, config that
/// does not parse, or an invalid `mode` is an error, never the ci-gated
/// default. A default branch with no `.aida/config.toml` is the defaults.
// trace:STORY-2905 | ai:claude
pub(crate) fn load_checked(root: &Path) -> Result<LandingPolicy, String> {
    let sha = crate::trusted_config::local_trusted_default_branch_sha(root)
        .ok_or("the default branch cannot be resolved, so its landing policy is unknown")?;
    load_checked_at(root, &sha)
}

// trace:TASK-4347 | ai:codex
pub(crate) fn load_checked_at(root: &Path, sha: &str) -> Result<LandingPolicy, String> {
    let git = |args: &[&str]| {
        let mut cmd = std::process::Command::new("git");
        cmd.arg("-C")
            .arg(root)
            .args(args)
            .env("GIT_NO_REPLACE_OBJECTS", "1");
        crate::forge_lookup::deadline_output(cmd, std::process::Command::output)
            .map_err(|e| format!("git could not run: {e}"))
    };
    let listed = git(&["ls-tree", "--name-only", sha, "--", ".aida/config.toml"])?;
    if !listed.status.success() {
        return Err(format!(
            "the default branch's tree cannot be read ({})",
            String::from_utf8_lossy(&listed.stderr).trim()
        ));
    }
    if listed.stdout.iter().all(u8::is_ascii_whitespace) {
        return Ok(LandingPolicy::default());
    }
    let shown = git(&["show", &format!("{sha}:.aida/config.toml")])?;
    if !shown.status.success() {
        return Err(format!(
            "the default branch's .aida/config.toml cannot be read ({})",
            String::from_utf8_lossy(&shown.stderr).trim()
        ));
    }
    let body = String::from_utf8(shown.stdout)
        .map_err(|_| "the default branch's .aida/config.toml is not UTF-8".to_string())?;
    let value = body
        .parse::<toml::Value>()
        .map_err(|e| format!("the default branch's .aida/config.toml does not parse ({e})"))?;
    // A `landing` key that is not a table is invalid, not absent.
    if value.get("landing").is_some_and(|l| !l.is_table()) {
        return Err("the default branch's `landing` is not a table".to_string());
    }
    let policy = LandingPolicy::from_config(Some(&value));
    if policy.origin("mode") == Origin::Invalid {
        return Err(format!(
            "the default branch's `[landing] mode` is not valid: {}",
            policy.warnings.join("; ")
        ));
    }
    Ok(policy)
}

/// `load`, printing any fallback warnings once to stderr.
pub(crate) fn load_reporting(root: &Path) -> LandingPolicy {
    let policy = load(root);
    for w in &policy.warnings {
        eprintln!("  warning: {w}");
    }
    policy
}

/// `Some(refusal)` when the landing policy that decides a merge changed
/// between the start of a ship and its merge (another merge can land a new
/// `[landing]` on the default branch while this one waits).
// trace:STORY-2897 | ai:claude
pub(crate) fn policy_change_refusal(
    before: &LandingPolicy,
    after: &LandingPolicy,
    subject: &str,
) -> Option<String> {
    let mut changed = Vec::new();
    if before.mode != after.mode {
        changed.push(format!(
            "mode {} -> {}",
            before.mode.as_str(),
            after.mode.as_str()
        ));
    }
    if before.merger != after.merger {
        changed.push(format!(
            "merger {} -> {}",
            before.merger.as_str(),
            after.merger.as_str()
        ));
    }
    // trace:STORY-3181 | ai:claude
    if before.auto_train_supervised_under_mandate != after.auto_train_supervised_under_mandate {
        changed.push(format!(
            "{AUTO_TRAIN_SUPERVISED_KEY} {} -> {}",
            before.auto_train_supervised_under_mandate, after.auto_train_supervised_under_mandate
        ));
    }
    (!changed.is_empty()).then(|| {
        format!(
            "{subject} is not merged here: the landing policy changed while it waited ({}); \
             run the ship again so it is decided under the policy now in force",
            changed.join(", ")
        )
    })
}

#[cfg(test)]
mod story2897_landing_policy_tests {
    use super::*;

    fn parse(body: &str) -> LandingPolicy {
        LandingPolicy::from_config(Some(&body.parse::<toml::Value>().unwrap()))
    }

    #[test]
    fn landing_policy_ignores_git_replacements() {
        use crate::test_env::{run_path_isolated_test, EnvVarsGuard};

        if run_path_isolated_test() {
            return;
        }
        let _env = EnvVarsGuard::apply(&[("GIT_NO_REPLACE_OBJECTS", None)]);
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let git = |args: &[&str]| {
            let out = crate::test_git::git_command()
                .current_dir(root)
                .args(args)
                .output()
                .unwrap();
            assert!(out.status.success(), "git {args:?}: {out:?}");
            String::from_utf8(out.stdout).unwrap().trim().to_owned()
        };
        git(&["init", "--quiet"]);
        git(&["config", "user.name", "Landing Test"]);
        git(&["config", "user.email", "landing@example.com"]);
        git(&["config", "commit.gpgsign", "false"]);
        git(&["commit", "--allow-empty", "-qm", "without config"]);
        let empty = git(&["rev-parse", "HEAD"]);
        let path = ".aida/config.toml";
        std::fs::create_dir(root.join(".aida")).unwrap();
        let commit_config = |body| {
            std::fs::write(root.join(path), body).unwrap();
            git(&["add", "-f", path]);
            git(&["commit", "-qm", "config"]);
            git(&["rev-parse", "HEAD"])
        };
        let default = commit_config("[landing]\n");
        let identical = commit_config("[landing]\ntrain_ci = 'skip-identical'\n");
        let replacement_body = "[landing]\ntrain_ci = 'skip-disjoint'";
        let disjoint = commit_config(replacement_body);
        let spec = |sha: &str| format!("{sha}:{path}");
        let original_blob = git(&["rev-parse", &spec(&default)]);
        let disjoint_blob = git(&["rev-parse", &spec(&disjoint)]);
        for (original, replacement) in [(&original_blob, &disjoint_blob), (&default, &disjoint)] {
            git(&["replace", original, replacement]);
            assert_eq!(git(&["show", &spec(&default)]), replacement_body);
            assert_eq!(
                load_checked_at(root, &default).unwrap().train_ci,
                TrainCi::Always
            );
            git(&["replace", "-d", original]);
        }
        git(&["replace", &identical, &empty]);
        assert!(git(&["ls-tree", "--name-only", &identical, "--", path]).is_empty());
        assert_eq!(
            load_checked_at(root, &identical).unwrap().train_ci,
            TrainCi::SkipIdentical
        );
    }

    #[test]
    fn train_ci_config() {
        assert_eq!(parse("[landing]\n").train_ci, TrainCi::Always);
        for value in TrainCi::ALLOWED {
            let policy = parse(&format!("[landing]\ntrain_ci = {value:?}"));
            assert_eq!(policy.train_ci.as_str(), *value);
            assert_eq!(policy.origin("train_ci"), Origin::Explicit);
        }
        for value in ["\"SKIP-IDENTICAL\"", "true"] {
            let policy = parse(&format!("[landing]\ntrain_ci = {value}"));
            assert_eq!(policy.train_ci, TrainCi::Always);
            assert_eq!(policy.origin("train_ci"), Origin::Invalid);
            assert!(policy.warnings[0].contains("using `always`"));
        }
    }

    #[test]
    fn train_ci_merge_hold_check_matches_landing_policy() {
        assert_eq!(crate::gate::train_ci::MERGE_HOLD_GATE, MERGE_HOLD_GATE);
    }

    // trace:TASK-3912 | ai:claude
    #[test]
    fn max_prs_per_train_caps_the_auto_train_and_defaults_to_today() {
        assert_eq!(
            parse("[landing]\n").auto_train_max(),
            DEFAULT_AUTO_TRAIN_MAX
        );
        let p = parse("[landing]\nmax_prs_per_train = 3 # #4605\n");
        assert_eq!(p.auto_train_max(), 3);
        assert_eq!(p.origin("max_prs_per_train"), Origin::Explicit);
        for bad in ["0", "-2", "\"3\""] {
            let p = parse(&format!("[landing]\nmax_prs_per_train = {bad}\n"));
            assert_eq!(p.auto_train_max(), DEFAULT_AUTO_TRAIN_MAX, "{bad}");
            assert_eq!(p.origin("max_prs_per_train"), Origin::Invalid, "{bad}");
            assert!(p.warnings[0].contains("positive integer"), "{bad}");
        }
    }

    #[test]
    fn no_section_is_the_ci_gated_default() {
        let p = parse("[land]\nwip_max = 10\n");
        assert_eq!(p, LandingPolicy::default());
        assert!(p.waits_for_ci());
        assert_eq!(
            p.required_checks(),
            ["merge-hold-gate", "Build (ubuntu-latest)"]
        );
    }

    #[test]
    fn every_knob_parses_its_values() {
        let p = parse(
            "[landing]\nmode = \"review-gated\"\nmerger = \"advisor\"\n\
             promote_live_binary_from = \"green-main\"\n\
             [landing.required_checks]\nreview_gated = [\"merge-hold-gate\", \"lint\"]\n",
        );
        assert_eq!(p.mode, LandingMode::ReviewGated);
        assert_eq!(p.merger, Merger::Advisor);
        assert_eq!(p.promote_from, PromoteFrom::GreenMain);
        assert!(!p.waits_for_ci());
        assert_eq!(p.required_checks(), ["merge-hold-gate", "lint"]);
        assert!(p.warnings.is_empty(), "{:?}", p.warnings);
        let p = parse("[landing]\npromote_live_binary_from = \"no-new-failures\"\n");
        assert_eq!(p.promote_from, PromoteFrom::NoNewFailures);
        assert!(p.warnings.is_empty(), "{:?}", p.warnings);
        let p = parse("[landing]\nuse_train = \"never\"\n");
        assert_eq!(p.origin("use_train"), Origin::Invalid);
        assert!(
            p.warnings[0].contains("not yet supported (S1t)"),
            "{:?}",
            p.warnings
        );
    }

    #[test]
    fn a_bad_value_falls_back_to_the_stricter_default() {
        let p = parse(
            "[landing]\nmode = \"yolo\"\nmerger = \"anyone\"\n\
             promote_live_binary_from = \"\"\n",
        );
        assert_eq!(p.mode, LandingMode::CiGated);
        assert_eq!(p.merger, Merger::AnyNonAuthor);
        assert_eq!(p.promote_from, PromoteFrom::CleanMain);
        assert_eq!(p.warnings.len(), 3, "{:?}", p.warnings);
        assert!(p.warnings[0].contains("allowed values: ci-gated, review-gated"));
    }

    /// Advisor condition C1.
    #[test]
    fn a_required_check_set_without_the_hold_gate_is_refused() {
        let p = parse(
            "[landing]\nmode = \"review-gated\"\n[landing.required_checks]\n\
             review_gated = [\"lint\"]\nci_gated = []\n",
        );
        assert_eq!(p.review_gated_checks, ["merge-hold-gate"]);
        assert_eq!(
            p.ci_gated_checks,
            ["merge-hold-gate", "Build (ubuntu-latest)"]
        );
        assert_eq!(p.warnings.len(), 2, "{:?}", p.warnings);
        assert!(p
            .warnings
            .iter()
            .all(|w| w.contains("must contain `merge-hold-gate`")));
        let p = parse("[landing.required_checks]\nci_gated = [\"merge-hold-gate\", 7]\n");
        assert_eq!(
            p.ci_gated_checks,
            ["merge-hold-gate", "Build (ubuntu-latest)"]
        );
    }

    #[test]
    fn provenance_tells_explicit_defaults_from_absent_and_invalid() {
        let p = parse(
            "[landing]\nmode = \"ci-gated\"\nmerger = \"anyone\"\n\
             [landing.required_checks]\nreview_gated = [\"merge-hold-gate\"]\n",
        );
        assert_eq!(p.origin("mode"), Origin::Explicit, "explicit default value");
        assert_eq!(p.origin("merger"), Origin::Invalid);
        assert_eq!(p.origin("promote_live_binary_from"), Origin::Default);
        assert_eq!(p.origin("required_checks.review_gated"), Origin::Explicit);
        assert_eq!(p.origin("required_checks.ci_gated"), Origin::Default);
        let review = "[landing]\nmode = \"review-gated\"\n";
        let key = "promote_live_binary_from";
        // trace:TASK-HOME-2143.AC1 | ai:claude
        for bad in ["42", "\"typo\""] {
            let invalid = parse(&format!("{review}{key} = {bad}"));
            assert_eq!(invalid.promote_from, PromoteFrom::GreenMain, "{bad}");
            let warning = &invalid.warnings[0];
            assert!(warning.ends_with("using `green-main`"), "{warning}");
        }
        // trace:TASK-HOME-2143.AC2 | ai:claude
        for explicit in [PromoteFrom::CleanMain, PromoteFrom::NoNewFailures] {
            let p = parse(&format!("{review}{key} = \"{}\"", explicit.as_str()));
            assert_eq!(p.promote_from, explicit);
        }
    }

    #[test]
    fn a_malformed_section_or_check_table_warns() {
        let p = parse("landing = 3\n");
        assert_eq!(p.mode, LandingMode::CiGated);
        assert!(
            p.warnings[0].contains("must be a table"),
            "{:?}",
            p.warnings
        );
        let p = parse("[landing]\nrequired_checks = [\"merge-hold-gate\"]\n");
        assert_eq!(p.origin("required_checks"), Origin::Invalid);
        assert!(
            p.warnings[0].contains("must be a table of check lists"),
            "{:?}",
            p.warnings
        );
    }

    #[test]
    fn a_policy_change_during_the_wait_refuses_the_merge() {
        let before = LandingPolicy {
            mode: LandingMode::ReviewGated,
            ..LandingPolicy::default()
        };
        assert_eq!(
            policy_change_refusal(&before, &before.clone(), "PR-7"),
            None
        );
        let after = LandingPolicy {
            merger: Merger::Advisor,
            ..LandingPolicy::default()
        };
        let why = policy_change_refusal(&before, &after, "PR-7").expect("refused");
        assert!(
            why.contains("mode review-gated -> ci-gated")
                && why.contains("merger any-non-author -> advisor"),
            "{why}"
        );
    }

    // trace:STORY-3181 | ai:claude
    #[test]
    fn story3181_auto_train_supervised_knob_defaults_off_and_refuses() {
        let p = parse("[landing]\n");
        assert!(!p.auto_train_supervised_under_mandate);
        assert_eq!(p.origin(AUTO_TRAIN_SUPERVISED_KEY), Origin::Default);
        let why = p.auto_train_supervised_refusal().expect("off refuses");
        assert!(
            why.contains("`[landing] auto_train_supervised_under_mandate` is off"),
            "{why}"
        );
        let p = parse("[landing]\nauto_train_supervised_under_mandate = true # S6\n");
        assert!(p.auto_train_supervised_under_mandate);
        assert_eq!(p.origin(AUTO_TRAIN_SUPERVISED_KEY), Origin::Explicit);
        // Not yet a landing path: on still refuses, naming the setting.
        let why = p
            .auto_train_supervised_refusal()
            .expect("on refuses until S2");
        assert!(
            why.contains("is on, but") && why.contains(AUTO_TRAIN_SUPERVISED_KEY),
            "{why}"
        );
        for bad in ["\"true\"", "1", "\"yes\""] {
            let p = parse(&format!(
                "[landing]\nauto_train_supervised_under_mandate = {bad}\n"
            ));
            assert!(!p.auto_train_supervised_under_mandate, "{bad}");
            assert_eq!(
                p.origin(AUTO_TRAIN_SUPERVISED_KEY),
                Origin::Invalid,
                "{bad}"
            );
            assert!(p.warnings[0].contains("must be true or false"), "{bad}");
        }
    }

    // trace:STORY-3181 | ai:claude
    #[test]
    fn story3181_a_knob_flip_during_the_wait_refuses_the_merge() {
        let before = LandingPolicy::default();
        let after = from_body(Some(
            "[landing]\nauto_train_supervised_under_mandate = true\n",
        ));
        let why = policy_change_refusal(&before, &after, "PR-9").expect("refused");
        assert!(
            why.contains("auto_train_supervised_under_mandate false -> true"),
            "{why}"
        );
        let why = policy_change_refusal(&after, &before, "PR-9").expect("refused");
        assert!(
            why.contains("auto_train_supervised_under_mandate true -> false"),
            "{why}"
        );
    }

    #[test]
    fn a_project_without_a_trusted_config_uses_the_defaults() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(load(dir.path()), LandingPolicy::default());
    }
}
