//! STORY-HOME-903 D4 F1: the fast/slow landing-lane classifier.
//!
//! ```toml
//! [landing.lanes]
//! mode = "by-path"                       # or "review-all"; anything else is Slow
//! machinery = ["aida-cli-lib/src/**"]    # globs; a hit makes the PR Slow
//! ```
//!
//! Fast requires well-formed `by-path` config and a nonempty diff outside the
//! machinery globs and built-in floor. [`decide`] reads both through Git and is
//! Slow for whatever it cannot establish. No gate calls it.
// mandate-gate
// trace:STORY-HOME-903 | ai:codex
#![cfg_attr(not(test), allow(dead_code))]

use super::unset_mode::{raw_changes, RawChange};
use std::path::Path;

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
enum LanesMode {
    ReviewAll,
    ByPath,
}

/// A well-formed `[landing.lanes]` section.
#[derive(Debug, Clone)]
pub(crate) struct LanesConfig {
    mode: LanesMode,
    machinery: Vec<glob::Pattern>,
}

/// Why [`classify`] treats the lanes config as Slow.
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
            Self::Absent => write!(f, "the default branch has no .aida/config.toml file"),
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
        // Machinery globs do not support backslash escapes or brace sets.
        let pattern = (!abnormal(glob) && !glob.contains(['\\', '{', '}']))
            .then(|| glob::Pattern::new(glob).ok())
            .flatten()
            .ok_or_else(|| LanesConfigError::BadGlob(glob.to_string()))?;
        machinery.push(pattern);
    }
    Ok(LanesConfig { mode, machinery })
}

/// Reject NUL and empty, `.` or `..` components on either side of matching.
fn abnormal(path: &str) -> bool {
    path.contains('\0') || path.split('/').any(|part| matches!(part, "" | "." | ".."))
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

/// What the forge says about a pull request and local Git cannot.
pub(crate) struct LanePr<'a> {
    pub(crate) base: &'a str,
    pub(crate) fork: bool,
}

/// The lane of one exact head, with the evidence it was judged on.
#[derive(Debug)]
pub(crate) struct LaneDecision {
    pub(crate) lane: Lane,
    pub(crate) head: String,
    /// The default-branch commit that supplied the config and the diff base.
    pub(crate) trusted_sha: Option<String>,
    pub(crate) config_blob: Option<String>,
    pub(crate) reason: String,
    /// Every changed path on the built-in floor or the project's list.
    pub(crate) machinery_hits: Vec<String>,
}

/// Judge `head_sha` against the trusted default branch, from local Git only.
/// Whatever cannot be read or established is Slow, with the reason.
// trace:STORY-3530 | ai:claude
pub(crate) fn decide(root: &Path, pr: &LanePr, head_sha: &str) -> LaneDecision {
    let mut decision = LaneDecision {
        lane: Lane::Slow("not judged".into()),
        head: head_sha.to_owned(),
        trusted_sha: None,
        config_blob: None,
        reason: "no changed path is machinery".into(),
        machinery_hits: Vec::new(),
    };
    decision.lane = judge(root, pr, head_sha, &mut decision).unwrap_or_else(Lane::Slow);
    if let Lane::Slow(why) = &decision.lane {
        decision.reason = why.clone();
    }
    decision
}

fn judge(root: &Path, pr: &LanePr, head: &str, seen: &mut LaneDecision) -> Result<Lane, String> {
    use crate::trusted_config::{config_present_at_sha, read_config_at_sha};
    let trusted = &crate::trusted_config::local_trusted_default_branch_sha(root)
        .ok_or("the default branch cannot be resolved in this clone")?;
    seen.trusted_sha = Some(trusted.clone());
    if pr.fork {
        return Err("the head is from another repository".into());
    }
    let default = super::dispatch_authority::resolve_verified_local_default_branch(root)
        .map_err(|e| format!("{e:#}"))?;
    if pr.base != default {
        return Err(format!("the base `{}` is not `{default}`", pr.base));
    }
    let body = read_config_at_sha(root, trusted);
    if body.is_none() && config_present_at_sha(root, trusted) != Some(false) {
        return Err("the default branch's config cannot be read".into());
    }
    let entry = format!("{trusted}:.aida/config.toml");
    seen.config_blob = git(root, &["rev-parse", &entry]).map(|(_, blob)| blob);

    // Equal only for a full commit ID, so no ref or option reaches Git below.
    let commit = format!("{head}^{{commit}}");
    let found = git(root, &["rev-parse", "--verify", "--quiet", &commit]);
    if found != Some((true, head.to_owned())) {
        return Err("the head commit is not in this clone; fetch it and retry".into());
    }
    // With several merge bases, a diff against one can hide a reverted path.
    let (_, bases) = git(root, &["merge-base", "--all", trusted, head])
        .ok_or("Git could not find the merge base")?;
    let base = match bases.lines().collect::<Vec<_>>()[..] {
        [base] => base,
        [] => return Err("the head shares no history with the default branch".into()),
        _ => return Err("the head has more than one merge base".into()),
    };
    let changes =
        raw_changes(lane_git(root), trusted, head).ok_or("Git could not read the changed files")?;
    let paths: Vec<String> = changes.iter().map(|(_, path)| path.clone()).collect();
    let config = parse(body.as_deref());
    let floor = BUILTIN_FLOOR.iter().map(|g| glob::Pattern::new(g));
    let mut globs: Vec<_> = floor.filter_map(Result::ok).collect();
    globs.extend(config.iter().flat_map(|c| c.machinery.clone()));
    let hits = paths.iter().filter(|p| first_match(p, &globs).is_some());
    seen.machinery_hits = hits.cloned().collect();
    if let Some(why) = changes.iter().find_map(special_mode) {
        return Err(why);
    }
    let lane = classify(&paths, &config);
    if lane == Lane::Fast {
        refuse_source_mounts(root, [base, head], &paths)?;
    }
    Ok(lane)
}

/// A gate Git command that reports a missing object instead of fetching it.
/// The gate's empty graft file makes Git print a hint; [`git`] reads any
/// message as a failure, so that one hint is off.
fn lane_git(root: &Path) -> std::process::Command {
    let mut cmd = super::mandate_gates::gate_git_command(root);
    cmd.args(["-c", "advice.graftFileDeprecated=false"]);
    cmd.env("GIT_NO_LAZY_FETCH", "1");
    cmd
}

/// One Git read: whether it exited 0 rather than 1 (no match), and its trimmed
/// output. `None` for any other end, and for an exit 1 that printed an error:
/// `git grep` also exits 1 for a blob it cannot read. Only a deadline set by
/// the caller limits the time.
fn git(root: &Path, args: &[&str]) -> Option<(bool, String)> {
    let mut cmd = lane_git(root);
    cmd.args(args);
    let out = crate::forge_lookup::deadline_output(cmd, std::process::Command::output).ok()?;
    let code = out.status.code().filter(|code| matches!(code, 0 | 1))?;
    if code == 1 && !out.stderr.is_empty() {
        return None;
    }
    let text = String::from_utf8(out.stdout).ok()?;
    Some((code == 0, text.trim().to_owned()))
}

/// Only adding, deleting or editing a regular file can be Fast.
fn special_mode(([old, new], path): &RawChange) -> Option<String> {
    let regular = |m: &String| matches!(m.as_str(), "000000" | "100644" | "100755");
    if !regular(old) || !regular(new) {
        return Some(format!("`{path}` is a symlink, submodule or special file"));
    }
    (old != new && old != "000000" && new != "000000")
        .then(|| format!("`{path}` changes its file mode"))
}

/// `#[path = "..."]` (also inside `cfg_attr`) and `include!`, as a POSIX ERE.
const SOURCE_MOUNT: &str = concat!(
    r##"(^|[[,(/])[[:space:]]*(r#)?path[[:space:]]*(/[*/]|=[[:space:]]*(r?#*"|/[*/]|$))"##,
    r"|#!?\[[[:space:]]*(r#)?path|(^|[^A-Za-z0-9_])include[[:space:]]*(!|/[*/])"
);

/// A mount can pull a file into machinery. Both whole sides of each changed
/// Rust file are searched: an edit inside a longer mount need not show it.
fn refuse_source_mounts(root: &Path, revs: [&str; 2], paths: &[String]) -> Result<(), String> {
    let rust = paths
        .iter()
        .filter(|p| p.to_ascii_lowercase().ends_with(".rs"));
    let rust: Vec<String> = rust.map(|p| format!(":(top,literal){p}")).collect();
    if rust.is_empty() {
        return Ok(());
    }
    let mut args = vec!["grep", "-laE", SOURCE_MOUNT, revs[0], revs[1], "--"];
    args.extend(rust.iter().map(String::as_str));
    match git(root, &args) {
        Some((false, _)) => Ok(()),
        Some(_) => Err("a changed Rust file uses `#[path]` or `include!`".into()),
        None => Err("Git could not search the changed Rust files".into()),
    }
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
        for path in ["docs/{locale}.md", "a\\b.md"] {
            assert_eq!(classify(&paths(&[path]), &config), Lane::Fast, "{path}");
        }
    }

    #[test]
    fn one_machinery_hit_makes_the_whole_change_slow() {
        let config = parse(Some(BY_PATH));
        for path in ["aida-cli-lib/src/gate/ship.rs", "aida-core/{a}\\b.md"] {
            let diff = paths(&["aida-review/src/lib.rs", path]);
            let why = slow(classify(&diff, &config));
            assert!(why.contains("is machinery") && why.contains(path), "{why}");
        }
    }

    #[test]
    fn an_empty_diff_is_slow() {
        assert!(slow(classify(&[], &parse(Some(BY_PATH)))).contains("empty"));
    }

    #[test]
    fn a_floor_hit_is_slow_with_an_empty_machinery_list() {
        let floor_hits = ".aida/config.toml .github/workflows/ci.yml .gitlab-ci.yml \
            .gitlab/ci/merge.yml Cargo.toml aida-review/Cargo.toml build.rs a/b/build.rs \
            .github/{a}\\b.yml";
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
            format!(r"{lanes}['a\b'] => `a\b` is invalid"),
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
        for path in ["", "../a.rs", "docs//a.md", "/etc/x", "./a.md", "a\0b"] {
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

    fn git(repo: &Path, args: &[&str]) -> String {
        let user = ["-c", "user.name=a", "-c", "user.email=a@example.test"];
        let mut cmd = aida_testkit::test_git::git_command();
        let out = cmd.current_dir(repo).args(user).args(args).output();
        let out = out.unwrap();
        assert!(out.status.success(), "git {args:?}: {out:?}");
        String::from_utf8(out.stdout).unwrap().trim().to_owned()
    }

    fn write(repo: &Path, path: &str, text: &str) {
        std::fs::create_dir_all(repo.join(path).parent().unwrap()).unwrap();
        std::fs::write(repo.join(path), text).unwrap();
    }

    fn mv(repo: &Path, from: &str, to: &str) {
        git(repo, &["mv", &format!("{from}.rs"), &format!("{to}.rs")]);
    }

    fn commit(repo: &Path) -> String {
        git(repo, &["add", "-A"]);
        git(repo, &["commit", "-qm", "change"]);
        git(repo, &["rev-parse", "HEAD"])
    }

    /// A clone whose trusted `origin/main` holds `config`, on branch `topic`.
    fn project(config: &str) -> tempfile::TempDir {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        git(root, &["init", "-qb", "topic"]);
        write(root, ".aida/config.toml", config);
        write(root, "aida-core/a.rs", "fn core() { /* body */ }\n");
        write(root, "sat/a.rs", "fn satellite() { /* body */ }\n");
        write(root, "sat/m.rs", "include!(\n\"a\")");
        let (main, head) = ("refs/remotes/origin/main", "refs/remotes/origin/HEAD");
        git(root, &["update-ref", main, &commit(root)]);
        git(root, &["symbolic-ref", head, main]);
        temp
    }

    fn on(root: &Path, base: &str, fork: bool, head: &str) -> LaneDecision {
        decide(root, &LanePr { base, fork }, head)
    }

    #[test]
    fn landing_lane_judges_each_kind_of_change() {
        use std::os::unix::fs::{symlink, PermissionsExt};
        let cases: [(&str, fn(&Path)); 10] = [
            ("no changed", |r| write(r, "sat/a.rs", "let path = 1;\n")),
            ("core/b.rs` is machinery", |r| mv(r, "sat/a", "aida-core/b")),
            ("core/a.rs` is machinery", |r| mv(r, "aida-core/a", "sat/b")),
            ("core/a.rs` is machinery", |r| {
                std::fs::remove_file(r.join("aida-core/a.rs")).unwrap()
            }),
            ("special", |r| symlink("a.rs", r.join("sat/l")).unwrap()),
            ("special file", |r| {
                let link = format!("160000,{},sat/link", git(r, &["rev-parse", "HEAD"]));
                git(r, &["update-index", "--add", "--cacheinfo", &link]);
                std::fs::create_dir(r.join("sat/link")).unwrap();
            }),
            ("changes its file mode", |r| {
                let mode = std::fs::Permissions::from_mode(0o755);
                std::fs::set_permissions(r.join("sat/a.rs"), mode).unwrap();
            }),
            ("uses `#[", |r| write(r, "sat/n.rs", "(a,\npath = \"\"")),
            ("uses `#[", |r| write(r, "sat/m.rs", "include!(\n\"b\")")),
            ("uses `#[", |r| write(r, "sat/m.rs", "fn m() {}\n")),
        ];
        for (at, (want, edit)) in cases.into_iter().enumerate() {
            let temp = project(BY_PATH);
            edit(temp.path());
            let got = on(temp.path(), "main", false, &commit(temp.path()));
            assert_eq!(got.lane == Lane::Fast, at == 0, "{want}: {got:?}");
            assert!(got.reason.contains(want), "{want}: {got:?}");
            let hit = want.contains("` is machinery");
            assert_eq!(got.machinery_hits.len(), hit as usize, "{got:?}");
        }
    }

    #[test]
    fn landing_lane_without_evidence_is_slow() {
        let temp = project(BY_PATH);
        let root = temp.path();
        write(root, "docs/a.md", "a\n");
        let head = commit(root);
        let check = |base: &str, fork: bool, head: &str, want: &str| {
            let why = slow(on(root, base, fork, head).lane);
            assert!(why.contains(want), "{want}: {why}");
        };
        assert_eq!(on(root, "main", false, &head).lane, Lane::Fast);
        check("release", false, &head, "the base `release` is not `main`");
        check("main", true, &head, "another repository");
        for missing in [&"0123456789".repeat(4), "topic", &head[..12], ""] {
            check("main", false, missing, "not in this clone");
        }
        let tree = format!("{head}^{{tree}}");
        let new = ["commit-tree", &tree, "-mx"];
        let join = |parents: &[&str]| git(root, &[&new, parents].concat());
        check("main", false, &join(&[]), "shares no history");
        let other = join(&["-p", "origin/main"]);
        let main = join(&["-p", &head, "-p", &other]);
        git(root, &["update-ref", "refs/remotes/origin/main", &main]);
        let tip = join(&["-p", &other, "-p", &head]);
        check("main", false, &tip, "more than one merge base");
    }

    #[test]
    fn landing_lane_failed_mount_search_is_slow() {
        let temp = project(BY_PATH);
        let root = temp.path();
        write(
            root,
            "sat/a.rs",
            "#[path = \"../aida-core/a.rs\"]\nmod a;\n",
        );
        let head = commit(root);
        let why = slow(on(root, "main", false, &head).lane);
        assert!(why.contains("uses `#[path]`"), "{why}");

        // Without the blob the diff still reads, and `git grep` exits 1.
        let blob = git(root, &["rev-parse", &format!("{head}:sat/a.rs")]);
        let object = root.join(".git/objects").join(&blob[..2]).join(&blob[2..]);
        std::fs::remove_file(object).unwrap();
        let why = slow(on(root, "main", false, &head).lane);
        assert!(why.contains("could not search"), "{why}");

        // For an unknown revision `git grep` exits 128.
        let unknown = "0123456789".repeat(4);
        let found = refuse_source_mounts(root, ["origin/main", &unknown], &paths(&["sat/m.rs"]));
        assert!(found.unwrap_err().contains("could not search"));
    }

    #[test]
    fn landing_lane_config_comes_from_trusted_main_only() {
        let temp = project(&BY_PATH.replace("by-path", "review-all"));
        let root = temp.path();
        write(root, "docs/a.md", "a\n");
        let head = commit(root);
        let emptied = "[landing.lanes]\nmode = \"by-path\"\nmachinery = []\n";
        write(root, ".aida/config.toml", emptied);
        let emptied = commit(root);
        write(root, ".aida/config.toml", BY_PATH);
        for (head, want) in [(head, "review-all"), (emptied, "built-in `.aida/**`")] {
            let why = slow(on(root, "main", false, &head).lane);
            assert!(why.contains(want), "{want}: {why}");
        }
    }
}
