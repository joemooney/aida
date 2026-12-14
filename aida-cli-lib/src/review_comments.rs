//! The private-context gate for inline PR comments. `review prepare` seals the
//! external work-item context it actually used, together with the comments it
//! emits, into one bundle. Publishing verifies that seal before anything else
//! and never rebuilds the context from mutable inputs (title, branch, config).
// trace:STORY-4170 | ai:claude

use aida_core::review_engine::RawReviewFinding;
use anyhow::Result;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};

pub(crate) const BUNDLE_SCHEMA: &str = "aida.review.comments.bundle/v1";
/// Exit code of every private-context refusal: nothing reaches the forge.
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) const REFUSED_EXIT_CODE: i32 = 2;
const DIGEST_FIELD: &str = "context_digest";

/// The external work-item context prepare used for this review.
// trace:STORY-4170 | ai:claude
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PrivateContext {
    pub merge_base: Option<String>,
    pub head: Option<String>,
    /// Commit subjects scanned for work-item keys.
    pub commit_subjects: Vec<String>,
    /// Explicitly selected `--work-item` keys.
    pub work_items: Vec<String>,
    /// Keys detected in the PR title, branch and commit subjects.
    pub detected: Vec<String>,
    /// `provider:key` of every resolved non-AIDA item.
    pub resolved_external: Vec<String>,
    pub private_item_resolved: bool,
    /// Explicit keys: a failed lookup already stops prepare.
    pub strict: bool,
    /// Lookups that failed, timed out or were skipped: the context is incomplete.
    pub unavailable: Vec<String>,
    /// Producers this run cannot verify or that may read local files, and resumed runs.
    pub producer_refusals: Vec<String>,
}

/// What `prepare` issued for one sealed bundle, kept in the checkout's run
/// state and never inside the bundle: the bundle alone authorizes nothing.
// trace:STORY-4170 | ai:claude
#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct SealRecord {
    digest: String,
    head: Option<String>,
    /// `None` when publishable; otherwise why not.
    refusal: Option<String>,
}

// trace:STORY-4170 | ai:claude
fn record_path(root: &Path, digest: &str) -> PathBuf {
    let hex = digest.trim_start_matches("sha256:");
    root.join(".aida")
        .join("review-seals")
        .join(format!("{hex}.json"))
}

/// Why comments written under this context may not be published.
// trace:STORY-4170 | ai:claude
fn refusal_of(ctx: &PrivateContext) -> Option<String> {
    if !ctx.producer_refusals.is_empty() {
        return Some(ctx.producer_refusals.join("; "));
    }
    if !ctx.unavailable.is_empty() {
        let why = ctx.unavailable.join("; ");
        return Some(format!("a work-item provider was unavailable ({why})"));
    }
    (ctx.private_item_resolved || !ctx.resolved_external.is_empty()).then(|| {
        let private = ctx.resolved_external.join(", ");
        format!("private work-item context was used ({private})")
    })
}

/// The comments `review prepare` emits, sealed with the context it used.
// trace:STORY-4170 | ai:claude
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CommentsBundle {
    pub schema: String,
    pub context: PrivateContext,
    pub comments: Vec<RawReviewFinding>,
    /// `sha256:<hex>` of this bundle's JSON without this field.
    pub context_digest: Option<String>,
}

/// A refusal of the private-context gate; maps to exit 2.
/// S1a-B wires `publish_entry` to the command; until then only tests call it.
// trace:STORY-4170 | ai:claude
#[cfg_attr(not(test), allow(dead_code))]
#[derive(Debug)]
pub(crate) struct ContextRefusal(pub(crate) String);
impl std::fmt::Display for ContextRefusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "comment publication refused: {}", self.0)
    }
}
impl std::error::Error for ContextRefusal {}

/// Digest of a bundle's JSON with `context_digest` removed. Object keys are
/// serialized in one fixed order, so producer and consumer agree byte for byte.
// trace:STORY-4170 | ai:claude
fn digest_of(mut value: serde_json::Value) -> Option<String> {
    value.as_object_mut()?.remove(DIGEST_FIELD);
    let bytes = serde_json::to_vec(&value).ok()?;
    Some(format!("sha256:{:x}", Sha256::digest(bytes)))
}

/// Seal the context and the comments into one bundle and record, under the
/// checkout's run state, the digest, head and verdict prepare issued.
// trace:STORY-4170 | ai:claude
pub(crate) fn seal(
    root: &Path,
    context: PrivateContext,
    comments: Vec<RawReviewFinding>,
) -> Result<CommentsBundle> {
    let mut bundle = CommentsBundle {
        schema: BUNDLE_SCHEMA.to_string(),
        context,
        comments,
        context_digest: None,
    };
    let digest = digest_of(serde_json::to_value(&bundle)?);
    let digest = digest.ok_or_else(|| anyhow::anyhow!("cannot seal bundle"))?;
    let record = SealRecord {
        digest: digest.clone(),
        head: bundle.context.head.clone(),
        refusal: refusal_of(&bundle.context),
    };
    let path = record_path(root, &digest);
    std::fs::create_dir_all(path.parent().unwrap_or(root))?;
    std::fs::write(&path, serde_json::to_vec(&record)?)?;
    bundle.context_digest = Some(digest);
    Ok(bundle)
}

/// Verify a bundle exactly as given. A missing or wrong digest, no seal record
/// prepare issued for that digest and head, an incomplete context (any lookup
/// unavailable, strict or not), a resolved private item or a producer
/// refusal refuses.
// trace:STORY-4170 | ai:claude
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) fn verify(
    root: &Path,
    raw: &[u8],
) -> std::result::Result<CommentsBundle, ContextRefusal> {
    let refuse = |why: &str| ContextRefusal(why.to_string());
    let value: serde_json::Value =
        serde_json::from_slice(raw).map_err(|_| refuse("the input is not a comments bundle"))?;
    let claimed = value.get(DIGEST_FIELD).and_then(|d| d.as_str());
    let claimed = claimed.ok_or_else(|| refuse("the bundle carries no sealed context digest"))?;
    let digest = digest_of(value.clone());
    let digest = digest.filter(|d| d == claimed);
    let digest = digest.ok_or_else(|| refuse("the sealed context digest does not match"))?;
    let record = std::fs::read(record_path(root, &digest)).ok();
    let record: Option<SealRecord> = record.and_then(|r| serde_json::from_slice(&r).ok());
    let record = record.filter(|r| r.digest == digest);
    let record = record.ok_or_else(|| refuse("review prepare issued no seal for this bundle"))?;
    let bundle: CommentsBundle =
        serde_json::from_value(value).map_err(|_| refuse("the bundle does not parse"))?;
    if bundle.schema != BUNDLE_SCHEMA {
        return Err(refuse("unknown comments bundle schema"));
    }
    if record.head != bundle.context.head {
        return Err(refuse("the seal was issued for another head"));
    }
    match record.refusal.or_else(|| refusal_of(&bundle.context)) {
        Some(why) => Err(refuse(&why)),
        None => Ok(bundle),
    }
}

/// The publish entry point: the gate runs first and `publish` (the forge
/// writer) runs only with a verified bundle.
// trace:STORY-4170 | ai:claude
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) fn publish_entry<T>(
    root: &Path,
    raw: &[u8],
    publish: impl FnOnce(CommentsBundle) -> Result<T>,
) -> Result<T> {
    publish(verify(root, raw)?)
}

// trace:STORY-4170 | ai:claude
#[cfg(test)]
mod tests {
    use super::*;
    use crate::review_prepare::enrich_linked_specs_with_work_items as enrich_specs;
    use crate::review_prepare::{seal_comments, LinkedSpecAcceptance, ReviewPrepareArgs};
    use crate::review_work_items::EffectiveWorkItemConfig;
    use serde_json::{json, Value};

    fn finding(message: &str) -> RawReviewFinding {
        let f =
            json!({"path": "src/a.rs", "severity": "high", "category": "bug", "message": message});
        serde_json::from_value(f).unwrap()
    }

    /// The checkout whose run state holds the seals these tests issue.
    fn root() -> &'static Path {
        static ROOT: std::sync::OnceLock<tempfile::TempDir> = std::sync::OnceLock::new();
        ROOT.get_or_init(|| tempfile::tempdir().unwrap()).path()
    }

    fn sealed(context: PrivateContext) -> Value {
        let comments = vec![finding("keyless prose")];
        serde_json::to_value(seal(root(), context, comments).unwrap()).unwrap()
    }

    /// Runs the publish entry point with a recording forge stub; returns
    /// whether it refused with exit 2 and how many forge calls it made.
    fn publish(bundle: &Value) -> (bool, usize) {
        let mut calls = 0;
        let raw = serde_json::to_vec(bundle).unwrap();
        let out = publish_entry(root(), &raw, |_| {
            calls += 1;
            Ok(())
        });
        let refused = out.is_err_and(|e| e.downcast_ref::<ContextRefusal>().is_some());
        (refused && REFUSED_EXIT_CODE == 2, calls)
    }

    /// An operator tracker script outside the checkout.
    fn tracker(body: &str) -> String {
        let path = root().join(format!("tracker-{}", body.len()));
        std::fs::write(&path, format!("#!/bin/sh\n{body}\n")).unwrap();
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        path.to_string_lossy().into_owned()
    }

    /// Enrichment with a custom provider that cannot run (provider unavailable).
    fn enrich(work_item: Option<&str>) -> (Result<()>, PrivateContext) {
        enrich_with("/nonexistent/x", work_item, "PAY-1 change", &mut vec![])
    }

    /// The production enrichment of a PR titled `title` with the tracker `cmd`.
    fn enrich_with(
        cmd: &str,
        work_item: Option<&str>,
        title: &str,
        specs: &mut Vec<LinkedSpecAcceptance>,
    ) -> (Result<()>, PrivateContext) {
        let root = tempfile::tempdir().unwrap();
        let cfg = EffectiveWorkItemConfig {
            enabled: true,
            jira_base_url: None,
            jira_projects: Default::default(),
            jira_ac_field: None,
            work_item_cmd: Some(vec![cmd.to_string()]),
            max_items: 5,
        };
        let args = ReviewPrepareArgs {
            work_item: work_item.map(str::to_string),
            ..Default::default()
        };
        let pr = (title.to_string(), "feature/pay".to_string());
        let mut ctx = PrivateContext::default();
        let r = enrich_specs(
            root.path(),
            &args,
            &cfg,
            None,
            None,
            Some(&pr),
            specs,
            &mut ctx,
        );
        (r, ctx)
    }

    #[test]
    fn story_4170_valid_sealed_bundle_passes_the_gate() {
        let ctx = PrivateContext {
            merge_base: Some("a".repeat(40)),
            head: Some("b".repeat(40)),
            commit_subjects: vec!["change".into()],
            ..Default::default()
        };
        assert_eq!(publish(&sealed(ctx)), (false, 1));
    }

    #[test]
    fn story_4170_edited_context_or_comment_refuses_with_zero_forge_calls() {
        let private = PrivateContext {
            head: Some("c".repeat(40)),
            resolved_external: vec!["jira:PAY-1".into()],
            private_item_resolved: true,
            ..Default::default()
        };
        assert_eq!(publish(&sealed(private.clone())), (true, 0));
        let mut edited = sealed(private);
        edited["context"]["resolved_external"] = json!([]);
        edited["context"]["private_item_resolved"] = json!(false);
        assert_eq!(
            publish(&edited),
            (true, 0),
            "an edited context must not verify"
        );
        // The clean context substituted into the bundle carrying the keyless
        // private prose, its digest recomputed: prepare issued no seal for it.
        edited[DIGEST_FIELD] = json!(digest_of(edited.clone()));
        assert_eq!(publish(&edited), (true, 0), "a recomputed digest");
        let mut comment = sealed(PrivateContext::default());
        comment["comments"][0]["message"] = json!("edited prose");
        assert_eq!(
            publish(&comment),
            (true, 0),
            "an edited comment must not verify"
        );
    }

    #[test]
    fn story_4170_missing_digest_refuses_with_zero_forge_calls() {
        let mut bundle = sealed(PrivateContext::default());
        bundle["context_digest"] = Value::Null;
        assert_eq!(publish(&bundle), (true, 0));
        bundle.as_object_mut().unwrap().remove("context_digest");
        assert_eq!(publish(&bundle), (true, 0));
    }

    #[test]
    fn story_4170_provider_unavailable_refuses_in_both_modes() {
        // Non-strict: a detected key whose lookup fails is recorded, not skipped.
        let (r, ctx) = enrich(None);
        r.unwrap();
        assert_eq!(ctx.detected, vec!["PAY-1".to_string()]);
        assert!(
            !ctx.strict && ctx.unavailable[0].starts_with("PAY-1: "),
            "{ctx:?}"
        );
        assert_eq!(publish(&sealed(ctx)), (true, 0));
        // A failed provider answers "no item", which is unavailable, not a miss.
        let (r, ctx) = enrich_with(&tracker("exit 1"), None, "PAY-1 x", &mut Vec::new());
        r.unwrap();
        assert!(ctx.unavailable[0].starts_with("PAY-1: "), "{ctx:?}");
        assert_eq!(publish(&sealed(ctx)), (true, 0));
        // Strict: prepare itself stops, and a sealed strict context refuses too.
        assert!(enrich(Some("PAY-1")).0.is_err());
        let strict = PrivateContext {
            work_items: vec!["PAY-1".into()],
            strict: true,
            unavailable: vec!["PAY-1: provider unavailable".into()],
            ..Default::default()
        };
        assert_eq!(publish(&sealed(strict)), (true, 0));
    }

    /// Production enrichment, prepare's sealing step and the bundle's
    /// production JSON, then the gate with a counting continuation.
    #[test]
    fn story_4170_prepare_to_verify_through_production_json() {
        // A tracker that resolves every key to the canonical ID STORY-1.
        let cmd = tracker(r#"echo '{"id":"STORY-1","provider":"linear","title":"private"}'"#);
        let spec = |id: &str, provider: Option<&str>| LinkedSpecAcceptance {
            spec_id: id.into(),
            title: "t".into(),
            status: "s".into(),
            acceptance_markdown: String::new(),
            external_provider: provider.map(str::to_string),
        };
        let run = |mut specs: Vec<LinkedSpecAcceptance>, title: &str| {
            let (r, ctx) = enrich_with(&cmd, None, title, &mut specs);
            r.unwrap();
            let mut bundle = crate::review_report::tests::sample_bundle();
            bundle.linked_specs = specs;
            seal_comments(root(), &mut bundle, ctx).unwrap();
            publish(&serde_json::to_value(&bundle).unwrap()["comments_bundle"])
        };
        assert_eq!(run(vec![spec("STORY-1", None)], "tidy"), (false, 1));
        // A non-AIDA item linked before enrichment, which then skips its key.
        assert_eq!(run(vec![spec("PAY-1", Some("jira"))], "PAY-1 x"), (true, 0));
        // A resolved private alias the prompt dedups against a local spec.
        assert_eq!(run(vec![spec("STORY-1", None)], "LIN-9 x"), (true, 0));
    }
}
