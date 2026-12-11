//! BUG-2942: a review story title is cut to the `aida add` cap with an
//! ellipsis; the `Review PR-N:` prefix the lookups read back stays whole.
// trace:BUG-2942 | ai:claude

use super::bug_2404_add_output_identity_tests::{assert_filed_linked_queued, Fixture, Opts, LOCAL};
use super::*;
use crate::session_start::review_title_matches;

const PREFIX: &str = "Review PR-5802: ";

fn cut(pr_title: &str) -> String {
    let title = review_story_title("PR-5802", pr_title);
    assert!(title.chars().count() <= REVIEW_STORY_TITLE_MAX, "{title}");
    assert!(title.starts_with(PREFIX), "{title}");
    assert!(review_title_matches(&title, ReviewForge::GitHub, 5802));
    title
}

#[test]
fn titles_up_to_the_cap_stay_whole_and_longer_ones_end_in_an_ellipsis() {
    for total in [199, 200] {
        let pr_title = "x".repeat(total - PREFIX.len());
        assert_eq!(cut(&pr_title), format!("{PREFIX}{pr_title}"));
    }
    for total in [201, 300] {
        let title = cut(&"x".repeat(total - PREFIX.len()));
        assert_eq!(title.chars().count(), REVIEW_STORY_TITLE_MAX, "{title}");
        let kept = "x".repeat(REVIEW_STORY_TITLE_MAX - PREFIX.len() - 1);
        assert_eq!(title, format!("{PREFIX}{kept}…"));
    }
}

#[test]
fn a_multi_byte_character_at_the_cut_is_kept_or_dropped_whole() {
    let title = cut(&"é".repeat(300));
    assert!(title.ends_with("é…"), "{title}");
    // 16 + 182 + 3 = 201 characters: the cut lands after the first 日.
    let title = cut(&format!("{}日本語", "a".repeat(182)));
    assert_eq!(title.chars().count(), REVIEW_STORY_TITLE_MAX);
    assert!(title.ends_with("a日…"), "{title}");
}

#[test]
fn the_prefix_stays_whole_for_a_github_pr_and_a_gitlab_mr() {
    let long = "word ".repeat(80);
    assert!(cut(&long).ends_with('…'));
    let mr = review_story_title(&format_review_label(ReviewForge::GitLab, 77), &long);
    assert!(mr.starts_with("Review MR-77: word"), "{mr}");
    assert!(mr.chars().count() <= REVIEW_STORY_TITLE_MAX, "{mr}");
    assert!(review_title_matches(&mr, ReviewForge::GitLab, 77), "{mr}");
}

/// The auto-queue path with a 206-character PR title files a story with the
/// cut title, and the retry finds that same story instead of filing another.
#[test]
fn auto_queue_files_the_cut_title_and_the_retry_reuses_that_story() {
    let pr_title = "y".repeat(206);
    let fx = Fixture::new(Opts::add(&format!("Added: {LOCAL} - r\n")));
    crate::test_exec::write_executable(
        &fx._dir.path().join("gh"),
        &format!(
            "#!/bin/sh\n\
             case \"$1 $2\" in\n\
             'pr list') printf '42\\t{pr_title}\\thttps://github.com/acme/widget/pull/42\\tfeat\\n' ;;\n\
             'pr view') printf '{{\"state\":\"OPEN\",\"title\":\"{pr_title}\",\"baseRefName\":\"main\",\"headRefName\":\"feat\"}}\\n' ;;\n\
             *) exit 1 ;;\n\
             esac\n"
        ),
    );
    let expected = review_story_title("PR-42", &pr_title);
    let (outcome, calls) = fx.run();
    assert_filed_linked_queued(&outcome, &calls, LOCAL, &expected);

    let mut story = aida_core::Requirement::new(expected, String::new());
    story.spec_id = Some(LOCAL.into());
    story.status = aida_core::RequirementStatus::Approved;
    let mut store = aida_core::RequirementsStore::default();
    store.requirements.push(story);
    crate::test_env::home_fixture_backend(&fx.repo.join(".aida-store"))
        .unwrap()
        .save(&store)
        .unwrap();
    let (outcome, calls) = fx.run();
    assert!(
        matches!(outcome.status, AutoQueueStatus::AlreadyExists),
        "{}\n{calls:?}",
        outcome.summary
    );
    assert_eq!(outcome.review_spec.as_deref(), Some(LOCAL), "{calls:?}");
    assert_eq!(calls.adds().len(), 1, "one add, from run 1: {calls:?}");
}
