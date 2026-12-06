//! STORY-HOME-903 D4 F1: the fast/slow landing-lane classifier.
//!
//! ```toml
//! [landing.lanes]
//! mode = "by-path"                       # or "review-all"; anything else is Slow
//! machinery = ["aida-cli-lib/src/**"]    # globs; a hit makes the PR Slow
//! ```
//!
//! Fast only when the config is well formed, `mode` is exactly `by-path`, the
//! diff is non-empty and no path matches `machinery` or the non-configurable
//! built-in floor (so editing the list or CI is always Slow); every doubt is
//! Slow. `#[path]`/`include!` targets of machinery are invisible to a path
//! classifier: F2 handles them or classifies Slow. Pure: F2 reads git.
// trace:STORY-HOME-903 trace:TASK-4303 | ai:claude — no callers until F2's `decide`.
#![cfg_attr(not(test), allow(dead_code))]

/// Always machinery, whatever the project's list says.
pub(crate) const BUILTIN_FLOOR: &[&str] = &[
    ".aida/**",
    ".github/**",
    ".gitlab-ci.yml",
    ".gitlab/**",
    "**/Cargo.toml",
    "**/build.rs",
];

/// The lane a change lands in.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Lane {
    /// Lands without an independent approval.
    Fast,
    /// Needs an independent approval; the reason says why.
    Slow(String),
}

/// `[landing.lanes] mode`: `review-all` (every change needs an independent
/// approval) or `by-path` (a change touching no machinery path is Fast).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum LanesMode {
    ReviewAll,
    ByPath,
}

/// A well-formed `[landing.lanes]` section.
#[derive(Debug, Clone)]
pub(crate) struct LanesConfig {
    pub(crate) mode: LanesMode,
    pub(crate) machinery: Vec<glob::Pattern>,
}

/// Why the lanes config cannot be used ([`classify`] treats each as Slow);
/// the `Display` text is the reason.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum LanesConfigError {
    Absent,
    Unparseable(String),
    MissingSection,
    BadMode(String),
    MissingMachinery,
    EmptyMachinery,
    MachineryNotStrings,
    /// Not a normal relative glob, or does not compile.
    BadGlob(String),
}

impl std::fmt::Display for LanesConfigError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Absent => write!(f, "the default branch has no .aida/config.toml"),
            Self::Unparseable(e) => write!(f, "the config does not parse ({e})"),
            Self::MissingSection => write!(f, "`[landing.lanes]` is missing"),
            Self::BadMode(m) => write!(f, "`[landing.lanes] mode` is {m}, not a known value"),
            Self::MissingMachinery => write!(f, "`[landing.lanes] machinery` is missing"),
            Self::EmptyMachinery => write!(f, "`[landing.lanes] machinery` is empty"),
            Self::MachineryNotStrings => write!(f, "`[landing.lanes] machinery` is not strings"),
            Self::BadGlob(g) => write!(f, "`[landing.lanes] machinery` entry `{g}` is invalid"),
        }
    }
}

/// Parse `[landing.lanes]` from a trusted config body (`None`: no config).
// trace:TASK-4303 | ai:claude
pub(crate) fn parse(body: Option<&str>) -> Result<LanesConfig, LanesConfigError> {
    let body = body.ok_or(LanesConfigError::Absent)?;
    let value: toml::Value = body
        .parse()
        .map_err(|e: toml::de::Error| LanesConfigError::Unparseable(e.message().to_string()))?;
    let section = value
        .get("landing")
        .and_then(|l| l.get("lanes"))
        .and_then(toml::Value::as_table)
        .ok_or(LanesConfigError::MissingSection)?;
    let mode = match section.get("mode") {
        None => return Err(LanesConfigError::BadMode("missing".into())),
        Some(toml::Value::String(s)) if s == "by-path" => LanesMode::ByPath,
        Some(toml::Value::String(s)) if s == "review-all" => LanesMode::ReviewAll,
        Some(toml::Value::String(s)) => return Err(LanesConfigError::BadMode(format!("`{s}`"))),
        Some(_) => return Err(LanesConfigError::BadMode("not a string".into())),
    };
    let items = section
        .get("machinery")
        .ok_or(LanesConfigError::MissingMachinery)?
        .as_array()
        .ok_or(LanesConfigError::MachineryNotStrings)?;
    if items.is_empty() {
        return Err(LanesConfigError::EmptyMachinery);
    }
    let mut machinery = Vec::with_capacity(items.len());
    for item in items {
        let glob = item.as_str().ok_or(LanesConfigError::MachineryNotStrings)?;
        let pattern = (!abnormal(glob))
            .then(|| glob::Pattern::new(glob).ok())
            .flatten()
            .ok_or_else(|| LanesConfigError::BadGlob(glob.to_string()))?;
        machinery.push(pattern);
    }
    Ok(LanesConfig { mode, machinery })
}

/// Not a normal repository-relative path: such a glob or path would never
/// match the other side, so it must not silently loosen the list.
fn abnormal(path: &str) -> bool {
    path.contains('\0')
        || path.contains(['\\', '{', '}']) // `glob` has no brace sets: never matches
        || path.split('/').any(|part| matches!(part, "" | "." | ".."))
}

/// The first of `globs` that `path` matches (`*` never crosses a `/`).
fn first_match<'a>(
    path: &str,
    globs: impl IntoIterator<Item = &'a glob::Pattern>,
) -> Option<String> {
    let options = glob::MatchOptions {
        require_literal_separator: true,
        ..glob::MatchOptions::new()
    };
    globs
        .into_iter()
        .find(|g| g.matches_with(path, options))
        .map(|g| g.as_str().to_string())
}

/// The lane of a change whose repository-relative changed paths are `paths`.
/// Pure: no git, no file reads.
// trace:TASK-4303 | ai:claude
pub(crate) fn classify(paths: &[String], config: &Result<LanesConfig, LanesConfigError>) -> Lane {
    if paths.is_empty() {
        return Lane::Slow("the change is empty".into());
    }
    if let Some(path) = paths.iter().find(|p| abnormal(p)) {
        return Lane::Slow(format!("`{path}` is not a normal repository path"));
    }
    let floor: Vec<glob::Pattern> = BUILTIN_FLOOR
        .iter()
        .map(|g| glob::Pattern::new(g).expect("built-in floor glob compiles"))
        .collect();
    for path in paths {
        if let Some(glob) = first_match(path, &floor) {
            return Lane::Slow(format!("`{path}` is machinery (built-in `{glob}`)"));
        }
    }
    let config = match config {
        Ok(config) => config,
        Err(e) => return Lane::Slow(e.to_string()),
    };
    if config.mode == LanesMode::ReviewAll {
        return Lane::Slow("`[landing.lanes] mode` is review-all".into());
    }
    for path in paths {
        if let Some(glob) = first_match(path, &config.machinery) {
            return Lane::Slow(format!("`{path}` is machinery (`{glob}`)"));
        }
    }
    Lane::Fast
}

#[cfg(test)]
mod tests {
    // trace:TASK-4303 | ai:claude
    use super::*;

    const BY_PATH: &str =
        "[landing.lanes]\nmode = \"by-path\"\nmachinery = [\"aida-cli-lib/src/**\", \"aida-core/**\"]\n";

    fn paths(ps: &[&str]) -> Vec<String> {
        ps.iter().map(|p| p.to_string()).collect()
    }

    fn lanes(machinery: &[&str]) -> Result<LanesConfig, LanesConfigError> {
        Ok(LanesConfig {
            mode: LanesMode::ByPath,
            machinery: machinery
                .iter()
                .map(|g| glob::Pattern::new(g).unwrap())
                .collect(),
        })
    }

    fn slow(lane: Lane) -> String {
        match lane {
            Lane::Slow(why) => why,
            Lane::Fast => panic!("expected Slow, got Fast"),
        }
    }

    #[test]
    fn satellite_only_is_fast() {
        let config = parse(Some(BY_PATH));
        let diff = paths(&["aida-review/src/lib.rs", "docs/review.md", "README.md"]);
        assert_eq!(classify(&diff, &config), Lane::Fast);
    }

    #[test]
    fn one_machinery_hit_makes_the_whole_change_slow() {
        let config = parse(Some(BY_PATH));
        let diff = paths(&["aida-review/src/lib.rs", "aida-cli-lib/src/gate/ship.rs"]);
        let why = slow(classify(&diff, &config));
        assert!(why.contains("aida-cli-lib/src/gate/ship.rs"), "{why}");
    }

    #[test]
    fn an_empty_diff_is_slow() {
        assert!(slow(classify(&[], &parse(Some(BY_PATH)))).contains("empty"));
    }

    #[test]
    fn a_floor_hit_is_slow_with_an_empty_machinery_list() {
        let floor_hits = ".aida/config.toml .github/workflows/ci.yml .gitlab-ci.yml \
            .gitlab/ci/merge.yml Cargo.toml aida-review/Cargo.toml build.rs a/b/build.rs";
        for path in floor_hits.split_whitespace() {
            let why = slow(classify(&paths(&["docs/a.md", path]), &lanes(&[])));
            assert!(why.contains("built-in"), "{path}: {why}");
        }
        // The floor is component-exact, not a substring match.
        let near = paths(&["docs/aida/x.md", "src/Cargo.toml.md", "src/build.rs.txt"]);
        assert_eq!(classify(&near, &lanes(&[])), Lane::Fast);
    }

    #[test]
    fn review_all_is_slow() {
        let body = "[landing.lanes]\nmode = \"review-all\"\nmachinery = [\"core/**\"]\n";
        let why = slow(classify(&paths(&["docs/a.md"]), &parse(Some(body))));
        assert!(why.contains("review-all"), "{why}");
    }

    #[test]
    fn each_malformed_config_arm_is_slow() {
        let none = slow(classify(&paths(&["docs/a.md"]), &parse(None)));
        assert!(none.contains("has no .aida/config.toml"), "{none}");
        // Each case is `<config body> => <expected reason fragment>`.
        let lanes = "[landing.lanes]\nmode = \"by-path\"\nmachinery = ";
        for case in [
            "[landing.lanes => does not parse".to_string(),
            "[landing]\nmode = \"ci-gated\" => `[landing.lanes]` is missing".into(),
            "[landing]\nlanes = 1 => `[landing.lanes]` is missing".into(),
            "[landing.lanes]\nmachinery = [\"a/**\"] => mode` is missing".into(),
            "[landing.lanes]\nmode = \"By-Path\"\nmachinery = [\"a\"] => is `By-Path`".into(),
            "[landing.lanes]\nmode = 1\nmachinery = [\"a/**\"] => is not a string".into(),
            "[landing.lanes]\nmode = \"by-path\" => machinery` is missing".into(),
            format!("{lanes}[] => is empty"),
            format!("{lanes}\"a/**\" => not strings"),
            format!("{lanes}[\"a\", 2] => not strings"),
            format!("{lanes}[\"a/[\"] => `a/[` is invalid"),
            format!("{lanes}[\"./a/**\"] => `./a/**` is invalid"),
            format!("{lanes}[\"/a/**\"] => `/a/**` is invalid"),
            format!("{lanes}[\"{{a,b}}/**\"] => `{{a,b}}/**` is invalid"),
        ] {
            let (body, want) = case.split_once(" => ").unwrap();
            let config = parse(Some(body));
            assert!(config.is_err(), "{body:?}");
            let why = slow(classify(&paths(&["docs/a.md"]), &config));
            assert!(why.contains(want), "{body:?}: {why}");
        }
    }

    #[test]
    fn a_non_normal_changed_path_is_slow() {
        let config = parse(Some(BY_PATH));
        for path in [
            "../a.rs",
            "docs//a.md",
            "/etc/x",
            "./a.md",
            "a\\b.md",
            "a\0b",
        ] {
            let why = slow(classify(&paths(&["docs/b.md", path]), &config));
            assert!(why.contains("not a normal"), "{path:?}: {why}");
        }
    }

    #[test]
    fn a_single_star_does_not_cross_directories() {
        let config = lanes(&["core/*.rs"]);
        assert!(slow(classify(&paths(&["core/a.rs"]), &config)).contains("`core/*.rs`"));
        assert_eq!(classify(&paths(&["core/sub/a.rs"]), &config), Lane::Fast);
    }
}
