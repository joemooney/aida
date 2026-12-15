//! Retire terminal batch waits without completing their owning spec.
// trace:BUG-2525 | ai:codex
use crate::gate::review_verdict as rv;
use std::path::Path;

// trace:TASK-3798 | ai:codex
#[cfg(test)]
thread_local! {
    static CURRENT_READS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

fn change_from_review_url(root: &Path, url: &str) -> Option<crate::gate::ledger::ChangeKey> {
    let origin = crate::forge::origin_url(root)?;
    let host = crate::forge::forge_host_of(&origin)?;
    let project = crate::forge::project_path_of(&origin)?;
    let prefix = format!("https://{host}/{project}/");
    let tail = url.strip_prefix(&prefix)?;
    let (forge, number) = if let Some(n) = tail.strip_prefix("pull/") {
        (crate::gate::ledger::ChangeForge::Pr, n)
    } else {
        (
            crate::gate::ledger::ChangeForge::Mr,
            tail.strip_prefix("-/merge_requests/")?,
        )
    };
    let number = number.split(['/', '#', '?']).next()?.parse::<u64>().ok()?;
    (number > 0).then_some(crate::gate::ledger::ChangeKey { forge, number })
}

/// Close waits belonging to terminal batches independently of spec completion.
/// Unknown forge evidence and open changes retain the wait. Explicit change
/// identity survives a moved PR head; index-only matches require head evidence.
/// This annotates the old review; it grants no approval or spec completion.
// trace:BUG-2525 | ai:codex
pub(crate) fn reconcile_waiting_verdicts(project_root: &Path, keys: Option<&[String]>) {
    use crate::forge_observed::Observed;
    let forge = crate::forge::forge_for(project_root);
    let kind = forge.kind();
    reconcile_waiting_verdicts_with(project_root, keys, |change| {
        use crate::gate::ledger::ChangeForge;
        if !matches!(
            (kind, change.forge),
            (crate::forge::ForgeKind::GitHub, ChangeForge::Pr)
                | (crate::forge::ForgeKind::GitLab, ChangeForge::Mr)
        ) {
            return None;
        }
        match forge.observe_change_metadata(change.number, &mut crate::network_retry::NoopSink) {
            Observed::Known(Ok(meta)) => Some((meta.state, meta.head_sha)),
            _ => None,
        }
    });
}

// A missed candidate in this lossy scan leaves an old wait open until a later
// sweep. Candidate discovery approves nothing and completes nothing.
// trace:TASK-3798 | ai:codex
fn waiting_candidates(root: &Path) -> Vec<String> {
    use crate::gate::ledger::{self, ChangeKey};
    use std::collections::HashSet;
    const MAX_LEDGER_BYTES: u64 = 64 * 1024 * 1024;
    let mut keys = rv::verdict_keys(root);
    // Publications have a separate committed spec index. Keep the full walk
    // when their namespace exists or its absence cannot be established.
    if aida_core::store_locate::detect_distributed_store_from(root).is_some_and(|store| {
        let mut cmd = aida_core::git_ops::host_fetch_git_command(&store);
        cmd.args(["ls-tree", "HEAD", "--", "reviews/v1/changes"]);
        use crate::gate::kernel_deps::bounded_review_output;
        use std::time::Duration;
        bounded_review_output(cmd, Duration::from_secs(10), 4096)
            .is_none_or(|out| !out.status.success() || !out.stdout.is_empty())
    }) {
        return keys;
    }
    let mut changes = HashSet::new();
    let mut labels = HashSet::new();
    let ledger_root = ledger::store_root(root).ok();
    if let Some(ledger_root) = &ledger_root {
        let recorded = ledger::project::recorded_keys(ledger_root);
        // Check ledger and spec index sizes before the candidate scan reads either.
        // trace:TASK-3798 | ai:codex
        let oversized = |path| {
            std::fs::metadata(path)
                .is_ok_and(|meta| meta.is_file() && meta.len() > MAX_LEDGER_BYTES)
        };
        if recorded.iter().any(|key| match ChangeKey::parse(key) {
            Some(change) => oversized(ledger::store::ledger_file(ledger_root, change)),
            None => {
                let unbound = ledger::store::unbound_file(ledger_root, key);
                oversized(unbound.with_extension("json")) || oversized(unbound)
            }
        }) {
            return keys;
        }
        // Skipping ownership filtering can only add candidates for current_verdict to decide.
        for key in recorded {
            let events = match ChangeKey::parse(&key) {
                Some(change) => ledger::store::read_file(ledger_root, change),
                None => ledger::store::read_unbound(ledger_root, &key),
            };
            for event in events {
                let word = event
                    .verdict_record()
                    .and_then(|record| record.get("verdict"))
                    .and_then(serde_json::Value::as_str);
                if word.map(rv::VerdictKind::parse) == Some(rv::VerdictKind::Waiting) {
                    changes.extend(ChangeKey::parse(&event.change));
                    labels.insert(event.change.trim().to_ascii_uppercase());
                    labels.extend(event.spec.map(|spec| spec.trim().to_ascii_uppercase()));
                }
            }
        }
    }
    keys.retain(|key| {
        let file_wait = match rv::read_verdict_body(rv::verdict_path(root, key)) {
            Ok(body) => {
                let text = body.to_ascii_lowercase().replace([' ', '_', '-'], "");
                text.contains("waiting") || text.contains(r"\u")
            }
            Err(error) => error.kind() != std::io::ErrorKind::NotFound,
        };
        if file_wait || labels.contains(&key.trim().to_ascii_uppercase()) {
            return true;
        }
        if let Some(change) = ChangeKey::parse(key) {
            return changes.contains(&change);
        }
        ledger_root.as_ref().is_some_and(|root| {
            let indexed = ledger::project::changes_for_spec(root, key);
            let bound = ledger::bindings::bound_changes_lossy(root, key).unwrap_or_default();
            let mut related = indexed.into_iter().chain(bound);
            related.any(|change| changes.contains(&change))
        })
    });
    keys
}

// Injectable observation keeps regression tests independent of PATH and live APIs.
// trace:BUG-2525 | ai:codex
pub(crate) fn reconcile_waiting_verdicts_with(
    project_root: &Path,
    keys: Option<&[String]>,
    mut observe: impl FnMut(
        crate::gate::ledger::ChangeKey,
    ) -> Option<(crate::forge::ChangeState, String)>,
) {
    use crate::forge::ChangeState;
    use crate::gate::ledger::{self, ChangeKey};
    // Share one re-validated gate-ledger discovery across verdict reads.
    // trace:BUG-2551 BUG-2543 | ai:claude
    let _discovery = ledger::checked::DiscoveryScope::enter();
    let mut observations = std::collections::HashMap::new();
    let candidates = keys
        .map(<[String]>::to_vec)
        .unwrap_or_else(|| waiting_candidates(project_root));
    for key in candidates {
        #[cfg(test)]
        CURRENT_READS.set(CURRENT_READS.get() + 1);
        let Some(source) = rv::current_verdict(project_root, &key) else {
            continue;
        };
        let Some(verdict) = rv::parse_recorded_verdict(&source.body) else {
            continue;
        };
        if verdict.kind != rv::VerdictKind::Waiting || verdict.is_closed() {
            continue;
        }
        let Some(head) = verdict
            .reviewed_sha
            .as_deref()
            .filter(|s| !s.trim().is_empty())
        else {
            continue;
        };
        let mut changes = Vec::new();
        let mut explicitly_named = ChangeKey::parse(&key).is_some();
        if let Some(change) = ChangeKey::parse(&key) {
            changes.push(change);
        } else {
            // Verified publication projections carry their repository-bound
            // change in the receipt identity, even without a local index.
            let signed_source = crate::gate::review_publication::current(project_root, &[&key])
                .is_some_and(|signed| signed.body == source.body && signed.source == source.source);
            if let Some(receipt) = verdict
                .attestation
                .as_ref()
                .and_then(|a| a.receipt_id.as_deref())
                .filter(|_| signed_source)
            {
                if let Some(change) = receipt
                    .strip_prefix("publication:")
                    .and_then(|r| r.split(':').next())
                    .and_then(ChangeKey::parse)
                {
                    explicitly_named = true;
                    changes.push(change);
                }
            }
            if changes.is_empty() {
                if let Some(url) = &verdict.comment_url {
                    // A foreign URL is not evidence for a same-number local PR.
                    // Nor may an invalid explicit URL fall back to the spec index.
                    let Some(change) = change_from_review_url(project_root, url) else {
                        continue;
                    };
                    explicitly_named = true;
                    changes.push(change);
                }
            }
            // An explicit review URL identifies the batch. Only fall back to
            // the spec index when the round does not name its own change.
            if changes.is_empty() {
                if let Ok(root) = ledger::store_root(project_root) {
                    changes.extend(ledger::project::changes_for_spec(&root, &key));
                }
            }
        }
        for change in changes {
            let observation = observations
                .entry(change)
                .or_insert_with(|| observe(change));
            let Some((state, terminal_head)) = observation else {
                continue;
            };
            if matches!(state, ChangeState::Merged | ChangeState::Closed)
                && (explicitly_named || rv::same_reviewed_sha(head, terminal_head))
            {
                if let Err(error) = rv::close_terminal_wait(project_root, &key, change, &source) {
                    eprintln!("warning: could not close terminal batch review for {key}: {error}");
                }
                break;
            }
        }
    }
}

// trace:BUG-2525 | ai:codex
#[cfg(test)]
mod tests {
    use super::*;

    // trace:TASK-3798 | ai:codex
    const HEAD: &str = "1111111111111111111111111111111111111111";
    fn legacy(root: &Path, key: &str, verdict: &str) {
        let path = rv::verdict_path(root, key);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let body = serde_json::json!({"verdict": verdict, "reviewed_sha": HEAD});
        std::fs::write(path, body.to_string()).unwrap();
    }

    // trace:TASK-3798 | ai:codex
    #[test]
    fn sweep_reads_only_wait_candidates() {
        use crate::test_git::submodule::{commit, git, repo};
        let repo = repo();
        let root = repo.path();
        legacy(root, "TASK-1", "approved");
        for n in 2..=32 {
            legacy(root, &format!("PR-{n}"), "approved");
        }
        legacy(root, "PR-33", "WaItInG");
        std::fs::write(root.join(".aida/config.toml"), "store_path = '.'").unwrap();
        CURRENT_READS.set(0);
        reconcile_waiting_verdicts_with(root, None, |_| None);
        assert_eq!(CURRENT_READS.get(), 1, "current_verdict calls");

        let path = root.join("reviews/v1/changes/PR-34/fixture.json");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, "{}").unwrap();
        git(root, &["add", "reviews"]);
        commit(root, "publication name");
        assert_eq!(waiting_candidates(root).len(), 34);
    }

    // trace:TASK-3798 | ai:codex
    #[test]
    fn sweep_matches_full_walk() {
        use crate::gate::ledger::{self, ChangeKey, EventBody, GateEvent};
        let _env = crate::test_env::EnvVarsGuard::apply(&[("AIDA_CONTAINED", None)]);
        for full in [true, false] {
            let temp = tempfile::tempdir().unwrap();
            let root = temp.path();
            legacy(root, "PR-8", "WaI-T_iNg");
            legacy(root, "TASK-3", "approved");
            std::fs::write(rv::verdict_path(root, "PR-10"), [0xff]).unwrap();
            let change = ChangeKey::pr(7);
            let body = serde_json::json!({"verdict": "waiting", "reviewed_sha": HEAD});
            let record = serde_json::from_value(body).unwrap();
            let unbound = crate::gate::canon::GateSpec::with_key("TASK-4", None);
            ledger::store::append_unbound(root, &unbound, &record).unwrap();
            let mut event = GateEvent::new(change, EventBody::Verdict { record });
            event.spec = Some("TASK-1".into());
            ledger::store::append_one(root, event).unwrap();
            ledger::project::index_spec(root, "TASK-2", change).unwrap();
            ledger::bindings::bind(root, "TASK-3", change).unwrap();
            let expected = [
                "PR-10", "PR-7", "PR-8", "TASK-1", "TASK-2", "TASK-3", "TASK-4",
            ];
            assert_eq!(waiting_candidates(root), expected);
            let summary = "unrelated history ".repeat(256);
            for number in 20..23 {
                let change = ChangeKey::pr(number);
                let history = (0..64)
                    .map(|round| {
                        let body = serde_json::json!({
                            "verdict": "approved", "reviewed_sha": HEAD,
                            "summary": summary, "review_round": round
                        });
                        let record = serde_json::from_value(body).unwrap();
                        GateEvent::new(change, EventBody::Verdict { record })
                    })
                    .collect();
                ledger::store::append(root, change, history).unwrap();
            }
            assert_eq!(waiting_candidates(root), expected);
            for path in [
                ledger::store::ledger_file(root, ChangeKey::pr(20)),
                ledger::store::unbound_file(root, "TASK-4"),
                ledger::ledger_dir(root).join("by-spec/TASK-2.json"),
            ] {
                let file = std::fs::File::options().write(true).open(path).unwrap();
                let original_len = file.metadata().unwrap().len();
                file.set_len(64 * 1024 * 1024 + 1).unwrap();
                assert_eq!(waiting_candidates(root), rv::verdict_keys(root));
                file.set_len(original_len).unwrap();
            }
            let mut keys = rv::verdict_keys(root);
            let observe = |_| Some((crate::forge::ChangeState::Merged, HEAD.into()));
            reconcile_waiting_verdicts_with(root, full.then_some(&keys), observe);
            keys.retain(|key| rv::read_recorded_verdict(root, key).is_some_and(|v| v.is_closed()));
            assert_eq!(keys, ["PR-7", "PR-8", "TASK-1"]);
        }
    }

    #[test]
    fn bug_2525_review_urls_require_exact_repository() {
        let tmp = tempfile::tempdir().unwrap();
        assert!(std::process::Command::new("git")
            .args(["init", "-q"])
            .arg(tmp.path())
            .status()
            .unwrap()
            .success());
        assert!(std::process::Command::new("git")
            .current_dir(tmp.path())
            .args(["remote", "add", "origin", "git@github.com:owner/repo.git"])
            .status()
            .unwrap()
            .success());
        assert_eq!(
            change_from_review_url(
                tmp.path(),
                "https://github.com/owner/repo/pull/7#issuecomment-1"
            ),
            Some(crate::gate::ledger::ChangeKey::pr(7))
        );
        for url in [
            "https://github.com/other/repo/pull/7",
            "https://evil.example/owner/repo/pull/7",
            "https://github.com/owner/repo-extra/pull/7",
            "https://github.com/owner/repo/pull/7junk",
            "https://github.com/owner/repo/pull/0",
        ] {
            assert!(change_from_review_url(tmp.path(), url).is_none(), "{url}");
        }
        let dir = tmp.path().join(".aida/review-verdicts");
        std::fs::create_dir_all(&dir).unwrap();
        let forged = crate::gate::review_verdict::RecorderAttestation {
            receipt_id: Some("publication:PR-7:forged:00000000-0000-0000-0000-000000000000".into()),
            ..Default::default()
        };
        std::fs::write(
            dir.join("TASK-3448.json"),
            serde_json::json!({
                "verdict":"waiting", "reviewed_sha":"1111111111111111111111111111111111111111",
                "summary":"external wait", "comment_url":"https://github.com/other/repo/pull/7",
                "recorder_attestation":forged
            })
            .to_string(),
        )
        .unwrap();
        reconcile_waiting_verdicts_with(tmp.path(), Some(&["TASK-3448".into()]), |_| {
            panic!("a self-asserted publication identity cannot bypass repository validation")
        });
        assert!(!rv::read_recorded_verdict(tmp.path(), "TASK-3448")
            .unwrap()
            .is_closed());
    }
}
