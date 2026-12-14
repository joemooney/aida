//! The private-context gate for inline PR comments. `review prepare` seals the
//! external work-item context it actually used, together with the comments it
//! emits, into one bundle. Publishing verifies that seal before anything else
//! and never rebuilds the context from mutable inputs (title, branch, config).
// trace:STORY-4170 | ai:claude

use aida_core::review_engine::RawReviewFinding;
use anyhow::Result;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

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

/// Seal the context and the comments into one bundle.
// trace:STORY-4170 | ai:claude
pub(crate) fn seal(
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
    bundle.context_digest = Some(digest.ok_or_else(|| anyhow::anyhow!("cannot seal bundle"))?);
    Ok(bundle)
}

/// Verify a bundle exactly as given. A missing or wrong digest, an incomplete
/// context (any lookup unavailable, strict or not) or a resolved private item
/// refuses.
// trace:STORY-4170 | ai:claude
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) fn verify(raw: &[u8]) -> std::result::Result<CommentsBundle, ContextRefusal> {
    let refuse = |why: &str| ContextRefusal(why.to_string());
    let value: serde_json::Value =
        serde_json::from_slice(raw).map_err(|_| refuse("the input is not a comments bundle"))?;
    let claimed = value.get(DIGEST_FIELD).and_then(|d| d.as_str());
    let claimed = claimed.ok_or_else(|| refuse("the bundle carries no sealed context digest"))?;
    if digest_of(value.clone()).as_deref() != Some(claimed) {
        return Err(refuse(
            "the sealed context digest does not match the bundle",
        ));
    }
    let bundle: CommentsBundle =
        serde_json::from_value(value).map_err(|_| refuse("the bundle does not parse"))?;
    if bundle.schema != BUNDLE_SCHEMA {
        return Err(refuse("unknown comments bundle schema"));
    }
    let ctx = &bundle.context;
    let (unavailable, private) = (ctx.unavailable.join("; "), ctx.resolved_external.join(", "));
    if !ctx.unavailable.is_empty() {
        return Err(refuse(&format!(
            "a work-item provider was unavailable ({unavailable})"
        )));
    }
    if ctx.private_item_resolved || !ctx.resolved_external.is_empty() {
        return Err(refuse(&format!(
            "private work-item context was used ({private})"
        )));
    }
    Ok(bundle)
}

/// The publish entry point: the gate runs first and `publish` (the forge
/// writer) runs only with a verified bundle.
// trace:STORY-4170 | ai:claude
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) fn publish_entry<T>(
    raw: &[u8],
    publish: impl FnOnce(CommentsBundle) -> Result<T>,
) -> Result<T> {
    publish(verify(raw)?)
}

// trace:STORY-4170 | ai:claude
#[cfg(test)]
mod tests {
    use super::*;
    use crate::review_prepare::{enrich_linked_specs_with_work_items, ReviewPrepareArgs};
    use crate::review_work_items::EffectiveWorkItemConfig;
    use serde_json::{json, Value};

    fn finding(message: &str) -> RawReviewFinding {
        let f =
            json!({"path": "src/a.rs", "severity": "high", "category": "bug", "message": message});
        serde_json::from_value(f).unwrap()
    }

    fn sealed(context: PrivateContext) -> Value {
        serde_json::to_value(seal(context, vec![finding("keyless prose")]).unwrap()).unwrap()
    }

    /// Runs the publish entry point with a recording forge stub; returns
    /// whether it refused with exit 2 and how many forge calls it made.
    fn publish(bundle: &Value) -> (bool, usize) {
        let mut calls = 0;
        let raw = serde_json::to_vec(bundle).unwrap();
        let out = publish_entry(&raw, |_| {
            calls += 1;
            Ok(())
        });
        let refused = out.is_err_and(|e| e.downcast_ref::<ContextRefusal>().is_some());
        (refused && REFUSED_EXIT_CODE == 2, calls)
    }

    /// Enrichment with a custom provider that cannot run (provider unavailable).
    fn enrich(work_item: Option<&str>) -> (Result<()>, PrivateContext) {
        let root = tempfile::tempdir().unwrap();
        let cfg = EffectiveWorkItemConfig {
            enabled: true,
            jira_base_url: None,
            jira_projects: Default::default(),
            jira_ac_field: None,
            work_item_cmd: Some(vec!["/nonexistent/aida-tracker".to_string()]),
            max_items: 5,
        };
        let args = ReviewPrepareArgs {
            work_item: work_item.map(str::to_string),
            ..Default::default()
        };
        let pr = ("PAY-1 change".to_string(), "feature/pay".to_string());
        let mut ctx = PrivateContext::default();
        let r = enrich_linked_specs_with_work_items(
            root.path(),
            &args,
            &cfg,
            None,
            None,
            Some(&pr),
            &mut Vec::new(),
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
}
