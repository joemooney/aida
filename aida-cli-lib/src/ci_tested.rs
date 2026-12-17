// trace:TASK-HOME-2139 | ai:codex
use crate::forge::tier_runs::{latest_runs_at, outcome};
use crate::forge::CI_AGGREGATOR_CHECK;
use anyhow::{ensure, Context, Result};
use serde_json::Value;
use std::{path::Path, process::Command, time::Duration};
const WORKFLOW: &str = ".github/workflows/ci.yml";
#[derive(Debug)]
pub(crate) struct TestedMerge {
    pub commit: String,
    pub run: (u64, u64),
    pub base: String,
    pub tree: String,
    scratch: tempfile::TempDir,
}

/// Read proof for a PR targeting the named origin default branch. An error means unknown.
pub(crate) fn read(
    root: &Path,
    pr: u64,
    head: &str,
    target: (&str, &str),
    api: impl FnMut(&str) -> Result<Vec<u8>>,
) -> Result<TestedMerge> {
    read_with_scratch(root, pr, head, target, api, tempfile::tempdir)
}

fn read_with_scratch(
    root: &Path,
    pr: u64,
    head: &str,
    (default_branch, tip): (&str, &str),
    mut api: impl FnMut(&str) -> Result<Vec<u8>>,
    make_scratch: impl FnOnce() -> std::io::Result<tempfile::TempDir>,
) -> Result<TestedMerge> {
    let selection = latest_runs_at(head, pr, default_branch, &mut api)?;
    // trace:TASK-HOME-2139 | ai:codex
    ensure!(
        !selection.ci_workflow_ids.contains(&0),
        "invalid CI workflow ID 0"
    );
    ensure!(
        selection.ci_workflow_ids.len() <= 1,
        "ambiguous CI workflow IDs"
    );
    let run = selection
        .selected
        .iter()
        .filter(|run| run.path == WORKFLOW && run.tier == "FULL")
        .max_by_key(|run| (run.number, run.attempt, run.id))
        .context("no FULL CI run")?;
    let order = Some((run.number, run.attempt, run.id));
    ensure!(selection.newest_unavailable_ci < order, "unavailable tier");
    ensure!(run.conclusion == "success", "FULL CI is {}", run.conclusion);
    let mut build = run
        .jobs
        .iter()
        .filter(|job| job["name"] == CI_AGGREGATOR_CHECK);
    let job = build.next().context("missing Build job")?;
    ensure!(
        build.next().is_none(),
        "duplicate Build job {CI_AGGREGATOR_CHECK}"
    );
    let state = outcome(job)?;
    ensure!(state == "success", "Build job is {state}");
    let job = run
        .jobs
        .iter()
        .find(|job| job["name"] == "ci-tier: full")
        .context("missing ci-tier: full job")?;
    let state = outcome(job)?;
    ensure!(state == "success", "ci-tier: full job is {state}");
    let steps = job["steps"].as_array();
    let mut markers = steps.into_iter().flatten().filter_map(|step| {
        let name = step["name"].as_str().unwrap_or_default();
        let marker_prefix = name
            .get(.."ci-tested:".len())
            .is_some_and(|prefix| prefix.eq_ignore_ascii_case("ci-tested:"));
        (name.is_empty() || name.starts_with("ci-tested") || marker_prefix).then_some((name, step))
    });
    let (name, marker) = markers.next().context("missing ci-tested step")?;
    ensure!(markers.next().is_none(), "duplicate ci-tested step");
    let merge = name.strip_prefix("ci-tested: ").unwrap_or_default();
    ensure!(is_sha(merge), "malformed ci-tested step");
    let state = outcome(marker).unwrap_or("malformed");
    ensure!(state == "success", "ci-tested step is {state}");
    let bytes = api(&format!("git/commits/{merge}")).context("read tested commit")?;
    let commit: Value = serde_json::from_slice(&bytes).context("malformed tested commit")?;
    ensure!(commit["sha"] == merge, "different tested commit");
    let Some([first, second]) = commit["parents"].as_array().map(Vec::as_slice) else {
        anyhow::bail!("expected two tested parents");
    };
    ensure!(second["sha"] == head, "second parent differs from PR head");
    let base = first["sha"].as_str().filter(|s| is_sha(s));
    let tree = commit["tree"]["sha"].as_str().filter(|s| is_sha(s));
    let base = base.context("invalid tested base")?;
    let tree = tree.context("invalid tested tree")?;
    ensure!(is_sha(tip), "invalid origin tip");
    let scratch = make_scratch().context("create scratch directory")?;
    // Isolate generated objects and ignore repository-specific merge drivers.
    let script = r#"
        exec 3>&2 2>/dev/null
        objects=$(git rev-parse --path-format=absolute --git-path objects && printf .) || { echo "Git object path unavailable" >&3; exit 1; }
        case "${objects%??}" in *'
'*) echo "newline in Git object path" >&3; exit 2;; esac
        git -C "$1" init --quiet --bare --template= || { echo "scratch repository unavailable" >&3; exit 1; }
        printf '%s' "${objects%?}" > "$1/objects/info/alternates" || { echo "cannot write Git alternates" >&3; exit 1; }
        git -C "$1" merge-base --is-ancestor "$2" "$3" || { echo "tested base ancestry unavailable" >&3; exit 1; }
        git -C "$1" merge-tree --write-tree --no-messages "$2" "$4" || { echo "git merge-tree failed" >&3; exit 1; }
    "#;
    let probe = scratch.path().to_str().context("invalid scratch path")?;
    let local = shell(root, &["-ec", script, "", probe, base, tip, head])?;
    let local = local.trim();
    ensure!(local == tree, "tested tree differs from local merge tree");
    Ok(TestedMerge {
        commit: merge.into(),
        run: (run.id, run.attempt),
        base: base.into(),
        tree: tree.into(),
        scratch,
    })
}

// trace:TASK-4347 | ai:codex
pub(crate) struct Comparison {
    pub pr: Vec<String>,
    pub main: Vec<String>,
    pub plain_tree: String,
}

pub(crate) fn compare(proof: &TestedMerge, tip: &str, head: &str) -> Result<Option<Comparison>> {
    let script = r#"
        diff_paths() { git diff-tree -r --name-only --no-renames --ignore-submodules=none -z "$1" "$2"; }
        diff_paths "$1^{tree}" "$2"; printf '\000'
        diff_paths "$1^{tree}" "$3^{tree}"; printf '\000'
        git merge-tree --write-tree --no-messages "$3" "$4" || {
            [ "$?" = 1 ] || exit 2
            echo conflicts
        }
    "#;
    let output = shell(
        proof.scratch.path(),
        &["-ec", script, "", &proof.base, &proof.tree, tip, head],
    )?;
    let mut fields = output.split('\0');
    let [pr, main] = [(); 2].map(|()| {
        fields
            .by_ref()
            .take_while(|path| !path.is_empty())
            .map(str::to_owned)
            .collect()
    });
    match fields.next().and_then(|field| field.lines().last()) {
        Some("conflicts") => Ok(None),
        Some(tree) if is_sha(tree) => Ok(Some(Comparison {
            pr,
            main,
            plain_tree: tree.into(),
        })),
        _ => anyhow::bail!("invalid merge tree"),
    }
}

fn is_sha(sha: &str) -> bool {
    sha.len() == 40 && sha.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

fn shell(root: &Path, args: &[&str]) -> Result<String> {
    let mut cmd = Command::new("sh");
    let env = [("GIT_CONFIG_NOSYSTEM", "1"), ("GIT_ATTR_NOSYSTEM", "1")];
    cmd.env_clear().envs(env).current_dir(root).args(args);
    let limit = crate::forge_lookup::remaining_call_budget(Duration::from_secs(30))?;
    let out = crate::kernel::command_output_with_timeout(cmd, limit)
        .context("command unavailable or timed out")?;
    let error = String::from_utf8_lossy(&out.stderr);
    ensure!(out.status.success(), "Git probe failed: {error}");
    String::from_utf8(out.stdout).context("Git output is not UTF-8")
}

#[cfg(test)]
// trace:TASK-b6b1278890774ef993d2ebc327862470-2139.AC2 | ai:codex
#[test]
fn ci_tested_recorded_responses() {
    use crate::forge::tier_runs::fixture::HEAD as MERGE;
    use serde_json::json;
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("repo");
    std::fs::create_dir(&root).unwrap();
    let setup = r#"
        git init -q --template= --object-format=sha1
        git config user.name CI && git config user.email ci@example.test
        echo root > shared; git add shared; git -c maintenance.auto=false -c gc.auto=0 commit -qm root
        echo base > shared; git -c maintenance.auto=false -c gc.auto=0 commit -qam base; git update-ref refs/remotes/origin/main HEAD
        git checkout -q --detach HEAD^; echo clash > shared; git -c maintenance.auto=false -c gc.auto=0 commit -qam clash
        git rev-parse HEAD; git checkout -q --detach HEAD^
        echo head > feature; git add feature; git -c maintenance.auto=false -c gc.auto=0 commit -qm head
        git rev-parse refs/remotes/origin/main HEAD HEAD^{tree}
        git merge-tree --write-tree refs/remotes/origin/main HEAD
    "#;
    let seed = shell(&root, &["-ec", setup]).unwrap();
    let mut ids = seed.lines();
    let [clash, base, head, wrong_tree, tree] = [(); 5].map(|_| ids.next().unwrap());
    let step = |name, state| json!({"name":name,"status":"completed","conclusion":state});
    let marker = step(format!("ci-tested: {MERGE}"), "success");
    let mixed = step(format!("CI-Tested: {MERGE}"), "success");
    let skipped = step(format!("ci-tested: {MERGE}"), "skipped");
    let cases = json!([
        {"why":""},
        {"why":"invalid CI workflow ID 0","workflow_id":0},
        {"why":"no FULL","tier":"fast","steps":[skipped]},
        {"why":"no FULL","workflow":".github/workflows/other.yml"},
        {"why":"FULL CI is failure","newer":"failure"},
        {"why":"FULL CI is cancelled","newer":"cancelled"},
        {"why":"FULL CI is in_progress","newer":"in_progress"},
        {"why":"unavailable tier","newer":"cancelled","empty":true},
        {"why":"ambiguous CI workflow IDs","other_id":2},
        {"why":"ambiguous CI workflow IDs","other_id":2,"label":"skipped"},
        {"why":"invalid pinned run identity","other_id":"2"},
        {"why":"invalid pinned run identity","other_id":null},
        {"why":"ci-tier: full job is in_progress","tier_status":"in_progress"},
        {"why":"ci-tier: full job is failure","tier_conclusion":"failure"},
        {"why":"Build job is in_progress","build_status":"in_progress"},
        {"why":"duplicate Build job Build (ubuntu-latest)","extra_build":"success"},
        {"why":"duplicate Build job Build (ubuntu-latest)","extra_build":"failure"},
        {"why":"missing ci-tested step","steps":[]},
        {"why":"step is skipped","steps":[skipped]},
        {"why":"step is failure","steps":[step(format!("ci-tested: {MERGE}"), "failure")]},
        {"why":"duplicate ci-tested step","steps":[marker,marker]},
        {"why":"duplicate ci-tested step","steps":[marker,mixed]},
        {"why":"malformed ci-tested step","steps":[mixed]},
        {"why":"malformed ci-tested step","steps":[step("ci-tested".into(), "success")]},
        {"why":"malformed ci-tested step","steps":[step(String::new(), "success")]},
        {"why":"malformed ci-tested step","steps":[step(format!("ci-tested: {}", MERGE.to_uppercase()), "success")]},
        {"why":"read tested commit","api_error":true},
        {"why":"expected two tested parents","parents":[{"sha":base}]},
        {"why":"second parent differs","parents":[{"sha":base},{"sha":base}]},
        {"why":"ancestry","parents":[{"sha":clash},{"sha":head}]},
        {"why":"git merge-tree failed","head":clash},
        {"why":"tested tree differs","tree":wrong_tree},
        {"why":"newline in Git object path","newline":true},
        {"why":"cannot write Git alternates","alternates":true},
    ]);
    for case in cases.as_array().unwrap() {
        let head = case["head"].as_str().unwrap_or(head);
        let tier = case["tier"].as_str().unwrap_or("full");
        let workflow = case["workflow"].as_str().unwrap_or(WORKFLOW);
        let make_run = |id, state| {
            json!({
                "id":id,"name":"CI","path":workflow,"event":"pull_request","head_sha":head,
                "pull_requests":[{"number":1,"base":{"ref":"main"}}],"head_repository":{"id":1},
                "head_branch":"feature","workflow_id":case["workflow_id"].as_u64().unwrap_or(1),"run_attempt":1,"run_number":id,
                "status":if state=="in_progress" {state} else {"completed"},"conclusion":state
            })
        };
        let mut runs = vec![make_run(10, "success")];
        runs.extend(case["newer"].as_str().map(|state| make_run(11, state)));
        if let Some(workflow_id) = case.get("other_id") {
            let mut other = make_run(11, case["label"].as_str().unwrap_or("success"));
            other["workflow_id"] = workflow_id.clone();
            other["run_number"] = json!(1);
            runs.push(other);
        }
        let steps = case.get("steps").cloned().unwrap_or(json!([marker]));
        let commit = json!({
            "sha":MERGE,
            "parents":case.get("parents").cloned().unwrap_or(json!([{"sha":base},{"sha":head}])),
            "tree":{"sha":case["tree"].as_str().unwrap_or(tree)}
        });
        let api = |path: &str| {
            let payload = match path.split('?').next().unwrap() {
                "actions/runs" => json!({"total_count":runs.len(),"workflow_runs":runs}),
                "actions/runs/11/attempts/1/jobs" if case["empty"] == true => {
                    json!({"total_count":0,"jobs":[]})
                }
                "actions/runs/11/attempts/1/jobs" if case["label"] == "skipped" => {
                    json!({"total_count":1,"jobs":[{"id":1,"run_id":11,"head_sha":head,
                        "name":"label event (CI tier unchanged)","status":"completed","conclusion":"skipped"}]})
                }
                jobs @ ("actions/runs/10/attempts/1/jobs" | "actions/runs/11/attempts/1/jobs") => {
                    let id = jobs.split('/').nth(2).unwrap().parse::<u64>()?;
                    let mut jobs = vec![
                        json!({"id":1,"run_id":id,"head_sha":head,"name":format!("ci-tier: {tier}"),"steps":steps,
                            "status":case["tier_status"].as_str().unwrap_or("completed"),"conclusion":case["tier_conclusion"].as_str().unwrap_or("success")}),
                        json!({"id":2,"run_id":id,"head_sha":head,"name":CI_AGGREGATOR_CHECK,"steps":[marker],
                            "status":case["build_status"].as_str().unwrap_or("completed"),"conclusion":"success"}),
                    ];
                    if let Some(conclusion) = case["extra_build"].as_str() {
                        jobs.push(json!({"id":3,"run_id":id,"head_sha":head,"name":CI_AGGREGATOR_CHECK,"status":"completed","conclusion":conclusion}));
                    }
                    json!({"total_count":jobs.len(),"jobs":jobs})
                }
                _ if path == format!("git/commits/{MERGE}") => {
                    ensure!(case["api_error"] != true, "expired");
                    commit.clone()
                }
                _ => panic!("unexpected endpoint {path}"),
            };
            Ok(serde_json::to_vec(&payload)?)
        };
        // trace:TASK-b6b1278890774ef993d2ebc327862470-2139.AC3 | ai:codex
        if case["other_id"] == 2 && case["label"].is_null() {
            let selection = latest_runs_at(head, 1, "main", api).unwrap();
            assert_eq!(selection.ci_workflow_ids, [1, 2].into());
            assert_eq!(selection.selected.len(), 2);
            for (run, id) in selection.selected.iter().zip([10, 11]) {
                assert_eq!((run.id, run.tier, run.bucket()), (id, "FULL", "pass"));
            }
        }
        let result = if case["newline"] == true {
            let newline = dir.path().join("repo\n");
            std::fs::rename(&root, &newline).unwrap();
            let result = read(&newline, 1, head, ("main", base), api);
            std::fs::rename(newline, &root).unwrap();
            result
        } else if case["alternates"] == true {
            read_with_scratch(&root, 1, head, ("main", base), api, || {
                let scratch = tempfile::tempdir()?;
                std::fs::create_dir_all(scratch.path().join("objects/info/alternates"))?;
                Ok(scratch)
            })
        } else {
            read(&root, 1, head, ("main", base), api)
        };
        let why = case["why"].as_str().unwrap();
        if why.is_empty() {
            let p = result.unwrap();
            assert_eq!([&*p.commit, &*p.base, &*p.tree], [MERGE, base, tree]);
            let paths = compare(&p, base, head).unwrap().unwrap();
            assert!(paths.plain_tree == p.tree && paths.main.is_empty());
        } else {
            let err = result.expect_err(why);
            assert!(format!("{err:#}").contains(why), "{why}: {err:#}");
        }
    }
}

#[cfg(test)]
#[test]
fn task_4347_git_comparison() {
    let scratch = tempfile::tempdir().unwrap();
    let script = r#"
        git init -q --template= --object-format=sha1
        git config user.name CI; git config user.email ci@example.test
        commit() { git add -A; git -c maintenance.auto=false -c gc.auto=0 commit -qm change; }
        echo base >shared; commit; base=$(git rev-parse HEAD)
        git checkout -q --detach; mkdir a; echo pr >a/b; echo pr >>shared; commit
        original=$(git rev-parse HEAD)
        for case in same disjoint overlap rename revert conflict merged; do
            git checkout -q --detach "$base"
            case "$case" in
                disjoint|merged) echo main >other; commit;;
                overlap) echo pr >>shared; echo main >other; commit;;
                rename) git mv shared renamed; commit;;
                revert) echo main >other; commit; git -c maintenance.auto=false -c gc.auto=0 revert --no-edit HEAD >&2;;
                conflict) echo main >a; commit;;
            esac
            tip=$(git rev-parse HEAD)
            git checkout -q --detach "$original"
            if [ "$case" = merged ]; then git -c maintenance.auto=false -c gc.auto=0 merge --no-edit "$tip" >&2; fi
            printf '%s %s %s %s\n' "$base" "$tip" "$(git rev-parse HEAD)" "$(git rev-parse HEAD^{tree})"
        done
    "#;
    let rows = shell(scratch.path(), &["-ec", script]).unwrap();
    let mut proof = TestedMerge {
        run: (0, 0),
        commit: String::new(),
        base: String::new(),
        tree: String::new(),
        scratch,
    };
    let expected =
        "same:|diff:other|diff:other shared|diff:renamed shared|same:|conflict|same:other";
    let expected: Vec<_> = expected.split('|').collect();
    assert_eq!(rows.lines().count(), expected.len());
    for (row, expected) in rows.lines().zip(expected) {
        let mut ids = row.split_whitespace();
        let [base, tip, head, tree] = [(); 4].map(|_| ids.next().unwrap());
        proof.base = base.into();
        proof.tree = tree.into();
        let actual = compare(&proof, tip, head)
            .unwrap()
            .map_or("conflict".into(), |c| {
                assert!(c.pr.iter().any(|p| p == "a/b") && c.pr.iter().any(|p| p == "shared"));
                let kind = if c.plain_tree == proof.tree {
                    "same"
                } else {
                    "diff"
                };
                format!("{kind}:{}", c.main.join(" "))
            });
        assert_eq!(actual, expected, "{row}");
    }
}
