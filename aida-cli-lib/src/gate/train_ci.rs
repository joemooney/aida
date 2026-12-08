//! Decide whether one train can reuse its PR's CI proof.
// mandate-gate
// trace:TASK-HOME-2140 | ai:codex

pub(crate) const MERGE_HOLD_GATE: &str = "merge-hold-gate";

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum TrainCi {
    Always,
    SkipIdentical,
    SkipDisjoint,
}

#[derive(Clone, Copy)]
pub(crate) struct MainCi {
    // Slice 3 classifies FULL runs that actually built, skipping cancelled runs.
    pub newest_finished_build_green: bool,
    pub newer_red_job: bool,
    pub first_parent_commits_since_green: Option<usize>,
}

pub(crate) struct Evidence<'a> {
    // Slice 3 converts landing_policy::TrainCi with an exhaustive match and no catch-all arm.
    pub setting: TrainCi,
    pub prs: usize,
    // Slice 3 supplies Ok(()) only after ci_tested::read succeeds for the same PR and head.
    pub proof: Result<(), &'a str>,
    pub identical_tree: bool,
    // Paths are repository-relative Git names, with renames split.
    pub pr_paths: Option<&'a [String]>,
    pub main_paths: Option<&'a [String]>,
    pub required_checks: Option<&'a [String]>,
    pub main: Option<MainCi>,
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Decision<'a> {
    Run(&'a str),
    Skip(&'static str),
}

pub(crate) fn decide(evidence: Evidence<'_>) -> Decision<'_> {
    use Decision::{Run, Skip};

    if evidence.setting == TrainCi::Always {
        return Run("always");
    }
    if evidence.prs != 1 {
        return Run("train does not have exactly one PR");
    }
    if let Err(reason) = evidence.proof {
        return Run(reason);
    }
    let Some(checks) = evidence.required_checks else {
        return Run("required checks unreadable");
    };
    if checks.iter().any(|check| check != MERGE_HOLD_GATE) {
        return Run("required CI job");
    }
    let (Some(pr), Some(main)) = (evidence.pr_paths, evidence.main_paths) else {
        return Run("changed paths unreadable");
    };
    if pr.iter().chain(main).any(|path| changes_proof(path)) {
        return Run("CI proof path changed");
    }
    let Some(state) = evidence
        .main
        .filter(|state| state.newest_finished_build_green)
    else {
        return Run("main's newest finished FULL build is red or unknown");
    };
    if state.newer_red_job {
        return Run("newer red job on main");
    }
    if evidence.identical_tree {
        return Skip("identical");
    }
    if evidence.setting == TrainCi::SkipIdentical {
        return Run("trees differ");
    }
    if pr.iter().any(|path| main.contains(path)) {
        return Run("changed paths overlap");
    }
    match state.first_parent_commits_since_green {
        Some(0..=5) => Skip("disjoint"),
        Some(_) => Run("more than five commits since green main"),
        None => Run("commits since green main unknown"),
    }
}

const RUST_CI_INPUTS: &str = "Cargo.toml Cargo.lock build.rs rust-toolchain rust-toolchain.toml \
    clippy.toml .clippy.toml rustfmt.toml .rustfmt.toml";
// trace:TASK-HOME-2148 | ai:codex
pub(crate) fn changes_proof(path: &str) -> bool {
    let name = path.rsplit('/').next().unwrap_or(path);
    [".github/", "scripts/", "tests/", ".cargo/", ".config/"]
        .iter()
        .any(|prefix| path.starts_with(prefix))
        // trace:TASK-4347 | ai:codex
        || path.starts_with("aida-ci-guards/")
        || path.starts_with("proto/")
        || path == "aida-cli/tests/bug_1934_bwrap_presenter.rs"
        || matches!(path, "Makefile" | ".aida/config.toml")
        || RUST_CI_INPUTS.split_whitespace().any(|input| input == name)
        || path.starts_with("docs/") && (path.ends_with(".py") || path.ends_with(".sh"))
}

#[cfg(test)]
mod tests {
    use super::{Decision::*, TrainCi::*, *};

    #[test]
    fn train_ci_decisions() {
        let pr = ["src/pr.rs".into()];
        let main = ["src/main.rs".into()];
        let gate = [".github/workflows/ci.yml".into()];
        let checks = [MERGE_HOLD_GATE.into()];
        let ci_job = [MERGE_HOLD_GATE.into(), "unknown required check".into()];
        let green = MainCi {
            newest_finished_build_green: true,
            newer_red_job: false,
            first_parent_commits_since_green: Some(5),
        };
        let base = Evidence {
            setting: SkipDisjoint,
            prs: 1,
            proof: Ok(()),
            identical_tree: false,
            pr_paths: Some(&pr),
            main_paths: Some(&main),
            required_checks: Some(&checks),
            main: Some(green),
        };
        macro_rules! case {
            ($want:expr, $($field:ident: $value:expr),* $(,)?) => {
                ($want, Evidence { $($field: $value,)* ..base })
            };
        }
        let archive = ["docs/v0.15.0-Cargo.toml".into()];
        let dev = ["src/dev_build.rs".into()];
        let rows = [
            case!(Skip("disjoint"), pr_paths: Some(&archive), main_paths: Some(&dev)),
            case!(Skip("disjoint"), pr_paths: Some(&dev), main_paths: Some(&archive)),
            case!(Run("always"), setting: Always, prs: 0),
            case!(Run("train does not have exactly one PR"), prs: 0, proof: Err("no proof")),
            case!(Run("train does not have exactly one PR"), prs: 2),
            case!(Run("no proof"), proof: Err("no proof"), required_checks: None),
            case!(Run("required checks unreadable"), required_checks: None),
            case!(Run("required CI job"), required_checks: Some(&ci_job), pr_paths: None),
            case!(Run("changed paths unreadable"), pr_paths: None),
            case!(Run("changed paths unreadable"), main_paths: None),
            case!(Run("CI proof path changed"), pr_paths: Some(&gate)),
            case!(Run("CI proof path changed"), main: None, main_paths: Some(&gate)),
            case!(Run("main's newest finished FULL build is red or unknown"), main: None),
            case!(Run("main's newest finished FULL build is red or unknown"), main: Some(MainCi { newest_finished_build_green: false, ..green })),
            case!(Run("newer red job on main"), main: Some(MainCi { newer_red_job: true, ..green }), identical_tree: true),
            case!(Run("trees differ"), setting: SkipIdentical, main_paths: Some(&pr)),
            case!(Run("changed paths overlap"), main_paths: Some(&pr)),
            case!(Run("more than five commits since green main"), main: Some(MainCi { first_parent_commits_since_green: Some(6), ..green })),
            case!(Run("commits since green main unknown"), main: Some(MainCi { first_parent_commits_since_green: None, ..green })),
            case!(Skip("identical"), main: Some(MainCi { first_parent_commits_since_green: None, ..green }), identical_tree: true),
            case!(Skip("identical"), setting: SkipIdentical, identical_tree: true),
            case!(Skip("disjoint"), required_checks: Some(&[])),
        ];
        for (index, (expected, evidence)) in rows.into_iter().enumerate() {
            assert_eq!(decide(evidence), expected, "row {}", index + 1);
        }

        let new_paths =
            "aida-ci-guards/src/lib.rs docs/showcase/build.py docs/cli/generate-glossary.sh
            nested/Cargo.toml nested/Cargo.lock nested/build.rs nested/rust-toolchain
            nested/rust-toolchain.toml nested/clippy.toml nested/.clippy.toml
            nested/rustfmt.toml nested/.rustfmt.toml";
        let mut failures = Vec::new();
        for path in [
            ".github/workflows/ci.yml",
            "scripts/check-ci-gates.py",
            "tests/test_showcase_build.py",
            ".cargo/config.toml",
            ".config/nextest.toml",
            "proto/aida.proto",
            "aida-cli/tests/bug_1934_bwrap_presenter.rs",
            "Makefile",
            ".aida/config.toml",
        ]
        .into_iter()
        .chain(new_paths.split_whitespace())
        {
            let changed = [path.to_string()];
            for (side, (expected, evidence)) in [
                (
                    "PR",
                    case!(Run("CI proof path changed"), pr_paths: Some(&changed), setting: SkipIdentical, identical_tree: true),
                ),
                (
                    "main",
                    case!(Run("CI proof path changed"), main_paths: Some(&changed)),
                ),
            ] {
                let actual = decide(evidence);
                if actual != expected {
                    failures.push(format!(
                        "{side}: {path}: expected {expected:?}, got {actual:?}"
                    ));
                }
            }
        }
        assert!(failures.is_empty(), "{}", failures.join("\n"));
    }
}
