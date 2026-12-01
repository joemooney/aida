//! Retire terminal batch waits without completing their owning spec.
// trace:BUG-2525 | ai:codex
use crate::gate::review_verdict as rv;
use std::path::Path;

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
pub(crate) fn reconcile_waiting_verdicts(project_root: &Path, keys: Option<&[String]>) -> bool {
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
    })
}

// Enumerate names fallibly, including JSON paths the actual read might
// refuse. A directory or an entry error cannot stand in for an empty set.
// trace:BUG-2589 | ai:codex
fn verdict_stems(dir: &Path, extensions: &[&str]) -> anyhow::Result<Vec<String>> {
    use std::io::ErrorKind::NotFound;
    match std::fs::symlink_metadata(dir) {
        Ok(meta) => anyhow::ensure!(
            meta.is_dir(),
            "{} is not a verdict directory",
            dir.display()
        ),
        Err(error) if error.kind() == NotFound => return Ok(Vec::new()),
        Err(error) => return Err(error.into()),
    }
    let mut stems = Vec::new();
    for entry in std::fs::read_dir(dir)? {
        let path = entry?.path();
        if path
            .extension()
            .and_then(|e| e.to_str())
            .is_some_and(|e| extensions.contains(&e))
        {
            let stem = path
                .file_stem()
                .and_then(|s| s.to_str())
                .ok_or_else(|| anyhow::anyhow!("invalid verdict filename {}", path.display()))?;
            stems.push(stem.to_owned());
        }
    }
    Ok(stems)
}

fn checked_verdict_keys(root: &Path, ledger_root: &Path) -> anyhow::Result<Vec<String>> {
    use crate::gate::ledger::{self, ChangeKey};
    let dir = ledger::ledger_dir(ledger_root);
    let mut keys = verdict_stems(&root.join(".aida/review-verdicts"), &["json"])?;
    keys.extend(
        verdict_stems(&dir, &["jsonl"])?
            .into_iter()
            .filter_map(|key| ChangeKey::parse(&key).map(|change| change.as_key())),
    );
    keys.extend(
        verdict_stems(&dir.join("by-spec"), &["json", "jsonl"])?
            .into_iter()
            .filter_map(|key| ledger::project::spec_key(&key)),
    );
    keys.extend(crate::gate::review_publication::checked_recorded_change_keys(root)?);
    keys.sort_unstable();
    keys.dedup();
    Ok(keys)
}

// Use the checked payloads for projection and retain the exact source for the
// existing compare-and-close writer.
// trace:BUG-2589 | ai:codex
fn checked_verdict(
    root: &Path,
    ledger_root: &Path,
    discovery: &mut Option<crate::gate::ledger::checked::Discovery>,
    key: &str,
) -> anyhow::Result<Option<(rv::CurrentVerdict, bool)>> {
    use crate::gate::{
        ledger::{self, ChangeKey},
        review_publication,
    };
    let path = rv::verdict_path(root, key);
    let file = rv::checked_legacy_verdict_body(&path)?;
    let mut budget = ledger::checked::Budget::default();
    let events = match discovery {
        Some(discovery) => {
            if let Some(change) = ChangeKey::parse(key) {
                ledger::project::change_verdict_events(
                    discovery
                        .change_events(change, &mut budget)
                        .map_err(|e| anyhow::anyhow!("{e}"))?,
                    key,
                )
            } else {
                let mut events = discovery
                    .events_for(&[key.to_owned()], &mut budget)
                    .map_err(|e| anyhow::anyhow!("{e}"))?
                    .pop()
                    .expect("one label")
                    .1;
                // The checked alias reader orders across timestamps. Restore
                // ledger append order before the ordinary single-key fold.
                events.sort_by(|a, b| a.change.cmp(&b.change).then(a.seq.cmp(&b.seq)));
                ledger::project::merge_spec_verdict_events(events, key)
            }
        }
        None => Vec::new(),
    };
    for event in &events {
        if let Some(record) = event.verdict_record() {
            anyhow::ensure!(
                rv::parse_ledger_record(record).is_some(),
                "invalid ledger verdict {}#{}",
                event.change,
                event.seq
            );
        }
    }
    let annotation = events
        .iter()
        .rev()
        .filter_map(|event| event.verdict_record())
        .find(|record| record.contains_key("terminal_wait_source"))
        .cloned();
    let signed = review_publication::current_for(root, &[key], None)?;
    let is_signed = signed.is_some();
    let current = signed.or_else(|| {
        rv::project_local_current(
            path,
            file,
            ledger::project::newest_review_of(events),
            Some(ledger_root),
        )
    });
    Ok(current.map(|mut current| {
        if let Some(body) = annotation
            .as_ref()
            .and_then(|record| rv::terminal_wait_overlay_body(key, &current.body, record))
        {
            current.body = body;
        }
        (current, is_signed)
    }))
}

// Injectable observation keeps regression tests independent of PATH and live APIs.
// trace:BUG-2525 | ai:codex
pub(crate) fn reconcile_waiting_verdicts_with(
    project_root: &Path,
    keys: Option<&[String]>,
    mut observe: impl FnMut(
        crate::gate::ledger::ChangeKey,
    ) -> Option<(crate::forge::ChangeState, String)>,
) -> bool {
    use crate::forge::ChangeState;
    use crate::gate::ledger::{self, ChangeKey};
    // Every `aida pull` auto-bump walks every verdict key here: share one
    // re-validated gate-ledger discovery across them, not one per key.
    // trace:BUG-2551 BUG-2543 | ai:claude
    let _discovery = ledger::checked::DiscoveryScope::enter();
    let evidence = (|| -> anyhow::Result<_> {
        let root = ledger::store_root(project_root)?;
        let discovery = ledger::checked::discover(&root).map_err(|e| anyhow::anyhow!("{e}"))?;
        let keys = match keys {
            Some(keys) => keys.to_vec(),
            None => checked_verdict_keys(project_root, &root)?,
        };
        Ok((root, discovery, keys))
    })();
    let (ledger_root, mut discovery, candidates) = match evidence {
        Ok(evidence) => evidence,
        Err(error) => {
            eprintln!("warning: waiting verdict discovery refused: {error:#}");
            return false;
        }
    };
    let mut observations = std::collections::HashMap::new();
    let mut complete = true;
    for key in candidates {
        let (source, signed_source) =
            match checked_verdict(project_root, &ledger_root, &mut discovery, &key) {
                Ok(Some(source)) => source,
                Ok(None) => continue,
                Err(error) => {
                    complete = false;
                    eprintln!("warning: waiting verdict {key} refused: {error:#}");
                    continue;
                }
            };
        let Some(verdict) = rv::parse_recorded_verdict(&source.body) else {
            complete = false;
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
            // the checked spec bindings when the round names no change.
            if changes.is_empty() {
                if let Some(discovery) = &mut discovery {
                    match discovery.spec_entries(&key, &mut ledger::checked::Budget::default()) {
                        Ok((_, bound)) => changes.extend(bound),
                        Err(error) => {
                            complete = false;
                            eprintln!(
                                "warning: waiting verdict bindings for {key} refused: {error}"
                            );
                            continue;
                        }
                    }
                }
            }
        }
        for change in changes {
            let observation = observations
                .entry(change)
                .or_insert_with(|| observe(change));
            let Some((state, terminal_head)) = observation else {
                complete = false;
                continue;
            };
            if matches!(state, ChangeState::Merged | ChangeState::Closed)
                && (explicitly_named || rv::same_reviewed_sha(head, terminal_head))
            {
                match rv::close_terminal_wait(project_root, &key, change, &source) {
                    Ok(true) => {}
                    Ok(false) => complete = false,
                    Err(error) => {
                        complete = false;
                        eprintln!(
                            "warning: could not close terminal batch review for {key}: {error}"
                        );
                    }
                }
                break;
            }
        }
    }
    complete
}

// trace:BUG-2525 | ai:codex
#[cfg(test)]
mod tests {
    use super::*;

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
