//! `aida pr lane <N>`: which landing lane a pull request would take. A
//! report only: it writes nothing and no gate reads it.
// trace:STORY-3530 | ai:claude
use crate::forge::ChangeMetadata;
use crate::gate::landing_lane::{decide, Lane, LaneDecision, LanePr};
use anyhow::{Context, Result};
use std::path::Path;

#[path = "pr_lane_args.rs"]
pub(crate) mod pr_lane_args;
pub(crate) use pr_lane_args::LaneArgs;

const NOTICE: &str = "This report changes no gate: every approval and merge rule still applies.";
/// Bound on the local Git reads; a read it cuts off is Slow.
const GIT_BUDGET: std::time::Duration = std::time::Duration::from_secs(30);

pub(crate) fn run(args: &LaneArgs) -> Result<()> {
    let root = crate::find_main_worktree_root()?;
    let meta = crate::forge::forge_for(&root)
        .change_metadata(args.n, &mut crate::network_retry::NoopSink)
        .with_context(|| format!("could not read pull request {}", args.n))?;
    let json = args.json || crate::output_format::output_format_is_json();
    println!("{}", report(&root, args.n, &meta, json)?);
    Ok(())
}

fn report(root: &Path, n: u64, meta: &ChangeMetadata, json: bool) -> Result<String> {
    let pr = LanePr {
        base: &meta.base_ref,
        cross_repository: meta.is_cross_repository,
    };
    let decision = crate::forge_lookup::with_forge_lookup_deadline(GIT_BUDGET, || {
        decide(root, &pr, &meta.head_sha)
    });
    let LaneDecision {
        lane,
        head,
        trusted_sha,
        config_blob,
        reason,
        machinery_hits,
    } = &decision;
    let lane = match lane {
        Lane::Fast => "fast",
        Lane::Slow(_) => "slow",
    };
    if json {
        return Ok(serde_json::to_string_pretty(&serde_json::json!({
            "number": n, "lane": lane, "reason": reason, "machinery_hits": machinery_hits,
            "head": head, "trusted_sha": trusted_sha, "config_blob": config_blob,
            "changes_gate": false, "notice": NOTICE,
        }))?);
    }
    let mut out = format!("PR {n}: {lane} lane\nReason: {}\n", printable(reason));
    if !machinery_hits.is_empty() {
        out.push_str("Machinery files:\n");
        for path in machinery_hits {
            out.push_str(&format!("  {}\n", printable(path)));
        }
    }
    let trusted = trusted_sha.as_deref().unwrap_or("unresolved");
    out.push_str(&format!(
        "Head: {}\nDefault branch: {trusted}\n{NOTICE}",
        printable(head)
    ));
    Ok(out)
}

/// File names come from the change; keep control characters off the terminal.
fn printable(text: &str) -> String {
    text.chars()
        .map(|c| if c.is_control() { '\u{fffd}' } else { c })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_git::submodule::{git, repo};

    fn files(dir: &Path, out: &mut Vec<(std::path::PathBuf, Vec<u8>)>) {
        for entry in std::fs::read_dir(dir).unwrap().flatten() {
            let path = entry.path();
            if path.is_dir() {
                files(&path, out);
            } else {
                out.push((path.clone(), std::fs::read(&path).unwrap()));
            }
        }
        out.sort();
    }

    #[test]
    fn pr_lane_reports_and_writes_nothing() {
        let temp = repo();
        let root = temp.path();
        let main = git(root, &["rev-parse", "HEAD"]);
        git(root, &["update-ref", "refs/remotes/origin/main", &main]);
        let default = "refs/remotes/origin/HEAD";
        git(root, &["symbolic-ref", default, "refs/remotes/origin/main"]);
        std::fs::write(root.join("build.rs"), "fn main() {}\n").unwrap();
        git(root, &["add", "build.rs"]);
        git(root, &["commit", "-qm", "change"]);
        let ledger = root.join(".aida/gate-ledger");
        std::fs::create_dir_all(&ledger).unwrap();
        let head = git(root, &["rev-parse", "HEAD"]);
        let meta = ChangeMetadata {
            state: crate::forge::ChangeState::Open,
            title: String::new(),
            author: None,
            merged_at: None,
            base_ref: "main".into(),
            head_ref: "topic".into(),
            head_sha: head.clone(),
            is_draft: false,
            is_cross_repository: false,
            head_repo: None,
        };
        let (mut before, mut after) = (Vec::new(), Vec::new());
        files(root, &mut before);
        let human = report(root, 7, &meta, false).unwrap();
        let json = report(root, 7, &meta, true).unwrap();
        files(root, &mut after);
        assert_eq!(before, after);
        assert_eq!(std::fs::read_dir(&ledger).unwrap().count(), 0);
        for want in ["PR 7: slow lane", "  build.rs\n", &head, &main, NOTICE] {
            assert!(human.contains(want), "{want}: {human}");
        }
        let json: serde_json::Value = serde_json::from_str(&json).unwrap();
        assert_eq!(json["lane"], "slow");
        assert_eq!(json["machinery_hits"], serde_json::json!(["build.rs"]));
        assert_eq!(json["changes_gate"], false);
        assert_eq!(printable("a\u{1b}[2Jb"), "a\u{fffd}[2Jb");
        let cli = crate::TEST_CLI.try_parse_from(["aida", "pr", "lane", "7", "--json"]);
        let args = cli.unwrap().command.registered::<crate::pr_cmd::PrArgs>();
        assert!(matches!(&args.inner, crate::pr_cmd::PrCommand::Lane(a) if a.n == 7 && a.json));
    }
}
