use std::collections::BTreeMap;

use action_github::InMemoryGitHub;
use action_github::policy::{
    closing_state, dismiss_replaced_decisions, fetch_linked_issues, fetch_prior_reviews,
    latest_own_state, own_state, post_review_with_fallback, publish_review, read_prior_state,
    read_stored_verdict, set_commit_status,
};
use action_github::types::{
    ActionEnv, ActionMessage, CommitStatus, GhError, GhErrorKind, LinkedIssue, MessageKind,
    OutputStream, PublishOutcome, PublishRequest, Review, StoredVerdict, render_stderr,
    render_stdout,
};
use serde_json::{Value, json};

const BOT: &str = "github-actions[bot]";
const TOKEN: &str = "tok-value-for-tests-1234567890";
const HEAD: &str = "cccccccccccccccccccccccccccccccccccccccc";
const NEWER_HEAD: &str = "dddddddddddddddddddddddddddddddddddddddd";
const OLD_COMMIT: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";

fn token_env() -> ActionEnv {
    ActionEnv::from_pairs([("GH_TOKEN", TOKEN)])
}

fn memory() -> InMemoryGitHub {
    let mem = InMemoryGitHub::new(token_env());
    mem.set_head(HEAD);
    mem
}

fn gh_fail(detail: &str) -> GhError {
    GhError::nonzero(1, format!(": gh: {detail}"))
}

fn state_line_for(merge_risk: i64, name: &str) -> String {
    let state = json!({
        "version": 1,
        "reviewed_sha": "aaaa",
        "workflow": "feature",
        "matched_workflows": ["feature"],
        "door": "two-way-door",
        "review_mode": "initial",
        "model": "opencode/test",
        "merge_risk": merge_risk,
        "max_severity": "low",
        "verdict": "comment",
        "blast_radius_proven": true,
        "open_findings": [],
    });
    format!("<!-- {name}-state: {state} -->")
}

fn state_line(merge_risk: i64) -> String {
    state_line_for(merge_risk, "bytemark")
}

fn make_review(
    id: i64,
    state: &str,
    body: &str,
    user: Value,
    association: Option<&str>,
    commit_id: &str,
) -> Review {
    let mut value = json!({
        "id": id,
        "state": state,
        "body": body,
        "commit_id": commit_id,
        "user": user,
        "html_url": format!("https://github.com/o/r/pull/9#pullrequestreview-{id}"),
    });
    if let Some(association) = association {
        value["author_association"] = json!(association);
    }
    Review::from_value(&value)
}

fn old_review(id: i64, state: &str) -> Review {
    make_review(
        id,
        state,
        &format!("Old review\n\n{}", state_line(4)),
        json!({"login": BOT, "type": "Bot"}),
        None,
        OLD_COMMIT,
    )
}

fn old_review_commit(id: i64, state: &str, commit_id: &str) -> Review {
    make_review(
        id,
        state,
        &format!("Old review\n\n{}", state_line(4)),
        json!({"login": BOT, "type": "Bot"}),
        None,
        commit_id,
    )
}

fn decision(mem: &InMemoryGitHub) -> String {
    let reviews = mem.reviews();
    let latest = reviews
        .iter()
        .filter(|review| {
            review.user.as_ref().is_some_and(|user| user.login == BOT)
                && review.state.as_deref() != Some("COMMENTED")
                && review.state.is_some()
        })
        .max_by_key(|review| review.id.unwrap_or(0));
    match latest.and_then(|review| review.state.clone()).as_deref() {
        None | Some("DISMISSED") => String::new(),
        Some(state) => state.to_string(),
    }
}

fn publish(
    mem: &InMemoryGitHub,
    scored_event: &str,
    inline_comments: Vec<Value>,
) -> (PublishOutcome, Vec<ActionMessage>) {
    let body = format!("Review text.\n\n{}", state_line(4));
    let request = PublishRequest {
        repo: "o/r".to_string(),
        pr_number: 9,
        head_sha: HEAD.to_string(),
        scored_event: scored_event.to_string(),
        body,
        inline_comments,
        status: Some(
            CommitStatus::new(
                "success",
                "Merge Risk 4/5 (High) (comment, max severity: low)",
                "bytemark/review",
            )
            .with_sha(HEAD)
            .with_repo("o/r"),
        ),
        post_review: true,
    };
    let mut messages = Vec::new();
    let outcome = publish_review(mem, &request, &mut messages);
    (outcome, messages)
}

fn warnings(messages: &[ActionMessage]) -> Vec<String> {
    messages
        .iter()
        .filter(|message| message.kind == MessageKind::Warning)
        .map(|message| message.text.clone())
        .collect()
}

fn notices(messages: &[ActionMessage]) -> Vec<String> {
    messages
        .iter()
        .filter(|message| message.kind == MessageKind::Notice)
        .map(|message| message.text.clone())
        .collect()
}

fn errors(messages: &[ActionMessage]) -> Vec<String> {
    messages
        .iter()
        .filter(|message| message.kind == MessageKind::Error)
        .map(|message| message.text.clone())
        .collect()
}

// --- Own-review identification ---

#[test]
fn first_review_looks_up_no_login() {
    let mem = memory();
    assert_eq!(latest_own_state(&mem, &[]).unwrap(), None);
    assert_eq!(mem.viewer_calls(), 0);
    let comment = make_review(
        1,
        "COMMENTED",
        "Looks good.",
        json!({"login": "a-member", "type": "User"}),
        Some("MEMBER"),
        OLD_COMMIT,
    );
    assert_eq!(latest_own_state(&mem, &[comment]).unwrap(), None);
    assert_eq!(mem.viewer_calls(), 0);
}

#[test]
fn latest_own_state_accepts_legacy_name_and_newest_own_review() {
    let mem = memory();
    let legacy = make_review(
        1,
        "CHANGES_REQUESTED",
        &format!("Old\n\n{}", state_line_for(5, "opencode-action")),
        json!({"login": BOT, "type": "Bot"}),
        None,
        OLD_COMMIT,
    );
    let state = latest_own_state(&mem, &[legacy]).unwrap().unwrap();
    assert_eq!(state["merge_risk"], 5);
    assert_eq!(mem.viewer_calls(), 1);

    let older = make_review(
        2,
        "COMMENTED",
        &format!("Old\n\n{}", state_line(2)),
        json!({"login": BOT, "type": "Bot"}),
        None,
        OLD_COMMIT,
    );
    let newer = make_review(
        3,
        "COMMENTED",
        &format!("New\n\n{}", state_line(4)),
        json!({"login": BOT, "type": "Bot"}),
        None,
        OLD_COMMIT,
    );
    let state = latest_own_state(&mem, &[older, newer]).unwrap().unwrap();
    assert_eq!(state["merge_risk"], 4);
    assert_eq!(mem.viewer_calls(), 2);
}

#[test]
fn state_bearing_review_without_readable_author_is_an_error() {
    let mem = memory();
    let review = make_review(
        1,
        "CHANGES_REQUESTED",
        &format!("Old\n\n{}", state_line(4)),
        Value::Null,
        None,
        OLD_COMMIT,
    );
    let error = latest_own_state(&mem, &[review]).unwrap_err();
    assert_eq!(error.kind, GhErrorKind::InvalidResponse);
    assert_eq!(
        error.detail,
        "a review that ends with a ByteMark review state has no readable author"
    );
    assert_eq!(mem.viewer_calls(), 0);
}

#[test]
fn quoted_state_inside_bytemarks_own_review_gives_no_verdict() {
    let mem = memory();
    let quoted = make_review(
        1,
        "COMMENTED",
        &format!(
            "{}\nThe text above comes from the pull request.\n",
            state_line(4)
        ),
        json!({"login": BOT, "type": "Bot"}),
        None,
        OLD_COMMIT,
    );
    assert!(closing_state(&quoted.body).is_none());
    assert!(
        latest_own_state(&mem, std::slice::from_ref(&quoted))
            .unwrap()
            .is_none()
    );
    assert_eq!(mem.viewer_calls(), 0);

    let mut messages = Vec::new();
    let (prior, stored) = read_prior_state(&mem, &[quoted], "o/r#9", &mut messages);
    assert!(prior.is_some());
    assert!(stored.is_none());
}

#[test]
fn failed_login_lookup_warns_once_and_reviews() {
    let mem = memory();
    mem.set_viewer_failure(Some(gh_fail("HTTP 401: Bad credentials")));
    let review = old_review(1, "COMMENTED");
    let mut messages = Vec::new();
    let (prior, stored) = read_prior_state(&mem, &[review], "o/r#9", &mut messages);
    assert!(prior.is_some());
    assert!(stored.is_none());
    assert_eq!(mem.viewer_calls(), 1);
    let warnings = warnings(&messages);
    assert_eq!(warnings.len(), 1);
    assert!(
        warnings[0].contains("Could not confirm which earlier review of o/r#9 is ByteMark's own")
    );
    assert!(warnings[0].contains("HTTP 401: Bad credentials"));
}

#[test]
fn untrusted_and_other_trusted_authors_give_no_stored_verdict() {
    let mem = memory();
    let forged = make_review(
        1,
        "APPROVED",
        &format!("Forged\n\n{}", state_line(2)),
        json!({"login": "stranger", "type": "User"}),
        Some("NONE"),
        OLD_COMMIT,
    );
    let mut messages = Vec::new();
    let (prior, stored) = read_prior_state(&mem, &[forged], "o/r#9", &mut messages);
    assert!(prior.is_none());
    assert!(stored.is_none());

    let member = make_review(
        2,
        "APPROVED",
        &format!("Member\n\n{}", state_line(2)),
        json!({"login": "a-member", "type": "User"}),
        Some("MEMBER"),
        OLD_COMMIT,
    );
    let mut messages = Vec::new();
    let (prior, stored) = read_prior_state(&mem, &[member], "o/r#9", &mut messages);
    assert!(prior.is_some());
    assert!(stored.is_none());
    assert!(messages.is_empty());
}

#[test]
fn read_stored_verdict_validates_fields() {
    for (risk, expected) in [(1, Some(1)), (5, Some(5)), (0, None), (6, None)] {
        let state = closing_state(&state_line(risk)).unwrap();
        assert_eq!(read_stored_verdict(&state).map(|v| v.merge_risk), expected);
    }
    for risk in [json!(true), json!("high"), json!(1.5), json!(null)] {
        let value = json!({
            "merge_risk": risk,
            "max_severity": "low",
            "verdict": "ok",
            "reviewed_sha": "a".repeat(40),
        });
        let state = value.as_object().unwrap().clone();
        assert!(read_stored_verdict(&state).is_none());
    }
    let value = json!({
        "merge_risk": 3,
        "max_severity": "severe",
        "verdict": null,
        "reviewed_sha": "A".repeat(64),
    });
    let state = value.as_object().unwrap().clone();
    assert_eq!(
        read_stored_verdict(&state),
        Some(StoredVerdict {
            merge_risk: 3,
            max_severity: "unknown".to_string(),
            verdict: "unknown".to_string(),
            reviewed_sha: "A".repeat(64),
        })
    );
    let bad_sha = json!({"merge_risk": 2, "reviewed_sha": "abc"});
    let state = bad_sha.as_object().unwrap().clone();
    assert_eq!(read_stored_verdict(&state).unwrap().reviewed_sha, "");
}

#[test]
fn own_state_requires_login_match_and_complete_keys() {
    let review = old_review(1, "APPROVED");
    assert!(own_state(&review, BOT).is_some());
    assert!(own_state(&review, "other").is_none());
}

// --- Routing reads ---

#[test]
fn fetch_linked_issues_warns_and_continues() {
    let mem = memory();
    let mut messages = Vec::new();
    assert!(fetch_linked_issues(&mem, "o", 9, &mut messages).is_empty());
    assert!(warnings(&messages)[0].contains("Invalid repository name 'o'"));
    assert!(mem.calls().is_empty());

    mem.set_linked_issues_failure(Some(GhError::spawn("No such file")));
    let mut messages = Vec::new();
    assert!(fetch_linked_issues(&mem, "o/r", 9, &mut messages).is_empty());
    assert_eq!(
        warnings(&messages)[0],
        "Could not query closingIssuesReferences for o/r#9 (No such file); continuing with PR labels only."
    );

    mem.set_linked_issues_failure(Some(gh_fail("HTTP 403")));
    let mut messages = Vec::new();
    assert!(fetch_linked_issues(&mem, "o/r", 9, &mut messages).is_empty());
    assert!(warnings(&messages)[0].contains("(exit 1: gh: HTTP 403)"));

    mem.set_linked_issues_failure(Some(GhError::parse("bad json")));
    let mut messages = Vec::new();
    assert!(fetch_linked_issues(&mem, "o/r", 9, &mut messages).is_empty());
    assert_eq!(
        warnings(&messages)[0],
        "Could not parse closingIssuesReferences response for o/r#9 (bad json); continuing with PR labels only."
    );

    mem.set_linked_issues_failure(None);
    let issue = LinkedIssue {
        number: Some(12),
        title: "Fix".into(),
        body: "body".into(),
        labels: vec!["bug".into()],
    };
    mem.set_linked_issues(vec![issue.clone()]);
    assert_eq!(
        fetch_linked_issues(&mem, "o/r", 9, &mut Vec::new()),
        vec![issue]
    );
}

#[test]
fn fetch_prior_reviews_warns_filters_and_can_fail() {
    let mem = memory();
    mem.set_reviews(vec![
        old_review(1, "APPROVED"),
        make_review(
            2,
            "APPROVED",
            &state_line(4),
            json!({"login": "stranger", "type": "User"}),
            Some("NONE"),
            OLD_COMMIT,
        ),
        make_review(3, "COMMENTED", "no author", Value::Null, None, OLD_COMMIT),
    ]);
    let reviews = fetch_prior_reviews(&mem, "o/r", 9, &mut Vec::new());
    assert_eq!(
        reviews
            .iter()
            .filter_map(|review| review.id)
            .collect::<Vec<_>>(),
        vec![1, 3]
    );

    mem.set_prior_reviews_failure(Some(gh_fail("HTTP 502")));
    let mut messages = Vec::new();
    assert!(fetch_prior_reviews(&mem, "o/r", 9, &mut messages).is_empty());
    assert!(warnings(&messages)[0].contains("Could not fetch prior PR reviews for o/r#9"));

    mem.set_prior_reviews_failure(Some(GhError::parse("bad page")));
    let mut messages = Vec::new();
    assert!(fetch_prior_reviews(&mem, "o/r", 9, &mut messages).is_empty());
    assert!(warnings(&messages)[0].contains("Could not parse prior PR reviews JSON for o/r#9"));
}

// --- Replaced decisions and late runs ---

#[test]
fn risk_4_then_1_ends_the_change_request() {
    let mem = memory();
    let (first, first_messages) = publish(&mem, "REQUEST_CHANGES", Vec::new());
    assert!(first.published);
    assert!(first_messages.is_empty());
    assert_eq!(
        mem.review_states(),
        BTreeMap::from([(100, "CHANGES_REQUESTED".to_string())])
    );

    let (second, second_messages) = publish(&mem, "COMMENT", Vec::new());
    assert!(second.published);
    assert!(warnings(&second_messages).is_empty());
    assert_eq!(
        mem.review_states(),
        BTreeMap::from([
            (100, "DISMISSED".to_string()),
            (101, "COMMENTED".to_string())
        ])
    );
    assert_eq!(decision(&mem), "");
    assert!(
        mem.dismissals()[0]
            .message
            .contains("https://github.com/o/r/pull/9#pullrequestreview-101")
    );
}

#[test]
fn approve_clean_risk_1_then_3_ends_the_approval() {
    let mem = memory();
    publish(&mem, "APPROVE", Vec::new());
    assert_eq!(
        mem.review_states(),
        BTreeMap::from([(100, "APPROVED".to_string())])
    );
    publish(&mem, "COMMENT", Vec::new());
    assert_eq!(
        mem.review_states(),
        BTreeMap::from([
            (100, "DISMISSED".to_string()),
            (101, "COMMENTED".to_string())
        ])
    );
    assert_eq!(decision(&mem), "");
}

#[test]
fn approval_and_change_request_replace_each_other() {
    let mem = memory();
    publish(&mem, "REQUEST_CHANGES", Vec::new());
    publish(&mem, "APPROVE", Vec::new());
    assert_eq!(
        mem.review_states(),
        BTreeMap::from([
            (100, "DISMISSED".to_string()),
            (101, "APPROVED".to_string())
        ])
    );
    publish(&mem, "REQUEST_CHANGES", Vec::new());
    assert_eq!(
        mem.review_states(),
        BTreeMap::from([
            (100, "DISMISSED".to_string()),
            (101, "DISMISSED".to_string()),
            (102, "CHANGES_REQUESTED".to_string())
        ])
    );
    assert_eq!(decision(&mem), "CHANGES_REQUESTED");
}

#[test]
fn same_decision_again_is_left_alone() {
    let mem = memory();
    publish(&mem, "REQUEST_CHANGES", Vec::new());
    publish(&mem, "REQUEST_CHANGES", Vec::new());
    assert_eq!(
        mem.review_states(),
        BTreeMap::from([
            (100, "CHANGES_REQUESTED".to_string()),
            (101, "CHANGES_REQUESTED".to_string())
        ])
    );
}

#[test]
fn reviews_that_are_not_bytemarks_are_left_alone() {
    let mem = memory();
    let state = state_line(4);
    let quoted = format!("Quoting ByteMark:\n{state}\nEnd of the quote.");
    let mut reviews = vec![
        make_review(
            1,
            "CHANGES_REQUESTED",
            "Please fix this.",
            json!({"login": "a-person", "type": "User"}),
            None,
            OLD_COMMIT,
        ),
        make_review(
            2,
            "APPROVED",
            "",
            json!({"login": "other-app[bot]", "type": "Bot"}),
            None,
            OLD_COMMIT,
        ),
        make_review(
            3,
            "CHANGES_REQUESTED",
            &format!("Old\n\n{state}"),
            json!({"login": "a-person", "type": "User"}),
            None,
            OLD_COMMIT,
        ),
        make_review(
            4,
            "CHANGES_REQUESTED",
            "Another action that posts with the same token.",
            json!({"login": BOT, "type": "Bot"}),
            None,
            OLD_COMMIT,
        ),
        make_review(
            5,
            "APPROVED",
            &quoted,
            json!({"login": BOT, "type": "Bot"}),
            None,
            OLD_COMMIT,
        ),
        make_review(
            6,
            "APPROVED",
            &format!("Old\n\n{state}"),
            Value::Null,
            None,
            OLD_COMMIT,
        ),
        make_review(
            8,
            "APPROVED",
            "<!-- bytemark-state: {not json} -->",
            json!({"login": BOT, "type": "Bot"}),
            None,
            OLD_COMMIT,
        ),
        make_review(
            9,
            "APPROVED",
            "<!-- bytemark-state: {\"version\":1,\"reviewed_sha\":\"aaaa\"} -->",
            json!({"login": BOT, "type": "Bot"}),
            None,
            OLD_COMMIT,
        ),
        make_review(
            7,
            "CHANGES_REQUESTED",
            &format!("Old\n\n{}", state_line_for(4, "opencode-action")),
            json!({"login": BOT, "type": "Bot"}),
            None,
            OLD_COMMIT,
        ),
    ];
    // Keep the seeded order irrelevant to the policy assertions.
    reviews.rotate_left(1);
    mem.set_reviews(reviews);

    let (outcome, messages) = publish(&mem, "COMMENT", Vec::new());
    assert!(outcome.published);
    assert!(warnings(&messages).is_empty());
    let states = mem.review_states();
    assert_eq!(states.get(&7).map(String::as_str), Some("DISMISSED"));
    assert_eq!(states.get(&100).map(String::as_str), Some("COMMENTED"));
    for id in [1, 2, 3, 4, 5, 6, 8, 9] {
        assert_ne!(states.get(&id).map(String::as_str), Some("DISMISSED"));
    }
}

#[test]
fn only_reviews_older_than_the_posted_one_are_dismissed() {
    let mem = memory();
    mem.set_reviews(vec![
        old_review(50, "CHANGES_REQUESTED"),
        old_review(150, "CHANGES_REQUESTED"),
    ]);
    publish(&mem, "COMMENT", Vec::new());
    assert_eq!(
        mem.review_states(),
        BTreeMap::from([
            (50, "DISMISSED".to_string()),
            (150, "CHANGES_REQUESTED".to_string()),
            (100, "COMMENTED".to_string())
        ])
    );
}

fn late(mem: &InMemoryGitHub, scored_event: &str) -> (PublishOutcome, Vec<ActionMessage>) {
    mem.set_head(NEWER_HEAD);
    publish(mem, scored_event, Vec::new())
}

#[test]
fn late_approval_keeps_the_block_on_the_newer_push() {
    let mem = memory();
    mem.set_reviews(vec![old_review_commit(60, "CHANGES_REQUESTED", NEWER_HEAD)]);
    let (outcome, messages) = late(&mem, "APPROVE");
    assert_eq!(outcome.review_event, "COMMENT");
    assert_eq!(decision(&mem), "CHANGES_REQUESTED");
    assert!(
        notices(&messages)
            .iter()
            .any(|text| text.contains("newer push"))
    );
    assert!(warnings(&messages).is_empty());
}

#[test]
fn late_approval_keeps_an_older_block_when_newer_push_has_no_review() {
    let mem = memory();
    mem.set_reviews(vec![old_review(50, "CHANGES_REQUESTED")]);
    let (outcome, _) = late(&mem, "APPROVE");
    assert_eq!(outcome.review_event, "COMMENT");
    assert_eq!(decision(&mem), "CHANGES_REQUESTED");
}

#[test]
fn late_approval_is_comment_even_when_newer_push_approved() {
    let mem = memory();
    mem.set_reviews(vec![old_review_commit(60, "APPROVED", NEWER_HEAD)]);
    let (outcome, _) = late(&mem, "APPROVE");
    assert_eq!(outcome.review_event, "COMMENT");
    assert_eq!(
        mem.review_states().get(&100).map(String::as_str),
        Some("COMMENTED")
    );
    assert_eq!(decision(&mem), "APPROVED");
}

#[test]
fn late_change_request_does_not_block_a_push_that_bytemark_cleared() {
    for (state, expected_decision) in [
        ("APPROVED", "APPROVED"),
        ("COMMENTED", ""),
        ("DISMISSED", ""),
    ] {
        let mem = memory();
        mem.set_reviews(vec![old_review_commit(60, state, NEWER_HEAD)]);
        let (outcome, messages) = late(&mem, "REQUEST_CHANGES");
        assert_eq!(outcome.review_event, "COMMENT", "state {state}");
        assert_eq!(decision(&mem), expected_decision, "state {state}");
        assert!(
            notices(&messages)
                .iter()
                .any(|text| text.contains("does not request changes")),
            "state {state}"
        );
        assert!(warnings(&messages).is_empty(), "state {state}");
    }
}

#[test]
fn late_change_request_uses_the_real_state_not_the_settings() {
    let mem = memory();
    mem.set_reviews(vec![make_review(
        60,
        "COMMENTED",
        &format!("Newer review\n\n{}", state_line(4)),
        json!({"login": BOT, "type": "Bot"}),
        None,
        NEWER_HEAD,
    )]);
    let (outcome, _) = late(&mem, "REQUEST_CHANGES");
    assert_eq!(outcome.review_event, "COMMENT");
    assert_eq!(decision(&mem), "");
}

#[test]
fn late_change_request_blocks_when_bytemark_did_not_clear_the_newer_push() {
    let cases: Vec<(&str, Vec<Review>)> = vec![
        ("no review", vec![]),
        ("older push only", vec![old_review(50, "APPROVED")]),
        (
            "same decision",
            vec![old_review_commit(60, "CHANGES_REQUESTED", NEWER_HEAD)],
        ),
        (
            "other authors",
            vec![
                make_review(
                    60,
                    "APPROVED",
                    "",
                    json!({"login": "a-person", "type": "User"}),
                    None,
                    NEWER_HEAD,
                ),
                make_review(
                    61,
                    "COMMENTED",
                    "Another action.",
                    json!({"login": BOT, "type": "Bot"}),
                    None,
                    NEWER_HEAD,
                ),
            ],
        ),
    ];
    for (name, reviews) in cases {
        let mem = memory();
        mem.set_reviews(reviews);
        let (outcome, messages) = late(&mem, "REQUEST_CHANGES");
        assert_eq!(outcome.review_event, "REQUEST_CHANGES", "{name}");
        assert_eq!(decision(&mem), "CHANGES_REQUESTED", "{name}");
        assert!(
            notices(&messages)
                .iter()
                .any(|text| text.contains("No ByteMark review clears that push")),
            "{name}"
        );
    }
}

#[test]
fn late_change_request_follows_the_last_review_of_the_newer_push() {
    let mem = memory();
    mem.set_reviews(vec![
        old_review_commit(60, "DISMISSED", NEWER_HEAD),
        old_review_commit(61, "CHANGES_REQUESTED", NEWER_HEAD),
    ]);
    let (outcome, _) = late(&mem, "REQUEST_CHANGES");
    assert_eq!(outcome.review_event, "REQUEST_CHANGES");
    assert_eq!(decision(&mem), "CHANGES_REQUESTED");

    let mem = memory();
    mem.set_reviews(vec![
        old_review_commit(60, "CHANGES_REQUESTED", NEWER_HEAD),
        old_review_commit(61, "COMMENTED", NEWER_HEAD),
    ]);
    let (outcome, _) = late(&mem, "REQUEST_CHANGES");
    assert_eq!(outcome.review_event, "COMMENT");
    assert_eq!(
        mem.review_states().get(&100).map(String::as_str),
        Some("COMMENTED")
    );
    assert_eq!(
        mem.review_states().get(&60).map(String::as_str),
        Some("CHANGES_REQUESTED")
    );
}

#[test]
fn late_comment_changes_nothing() {
    let mem = memory();
    mem.set_reviews(vec![old_review_commit(60, "CHANGES_REQUESTED", NEWER_HEAD)]);
    let (outcome, _) = late(&mem, "COMMENT");
    assert_eq!(outcome.review_event, "COMMENT");
    assert_eq!(decision(&mem), "CHANGES_REQUESTED");
}

#[test]
fn failed_read_before_an_approval_posts_a_comment() {
    let mem = memory();
    mem.set_reviews(vec![old_review(50, "CHANGES_REQUESTED")]);
    mem.set_head_failure(gh_fail("Server Error (HTTP 502)"), false);
    let (outcome, messages) = publish(&mem, "APPROVE", Vec::new());
    assert!(outcome.published);
    assert_eq!(outcome.review_event, "COMMENT");
    assert_eq!(
        mem.review_states(),
        BTreeMap::from([
            (50, "CHANGES_REQUESTED".to_string()),
            (100, "COMMENTED".to_string())
        ])
    );
    assert!(
        warnings(&messages)
            .iter()
            .any(|text| text.contains("Could not read the head"))
    );
}

#[test]
fn failed_read_before_a_change_request_still_blocks() {
    for change in ["deny_head", "deny_list", "deny_viewer"] {
        let mem = memory();
        mem.set_reviews(vec![old_review_commit(60, "APPROVED", NEWER_HEAD)]);
        mem.set_head(NEWER_HEAD);
        match change {
            "deny_head" => mem.set_head_failure(gh_fail("Server Error (HTTP 502)"), false),
            "deny_list" => mem.set_list_failure(Some(gh_fail("Server Error (HTTP 502)"))),
            "deny_viewer" => mem.set_viewer_failure(Some(gh_fail("Bad credentials (HTTP 401)"))),
            _ => unreachable!(),
        }
        let (outcome, messages) = publish(&mem, "REQUEST_CHANGES", Vec::new());
        assert_eq!(outcome.review_event, "REQUEST_CHANGES", "{change}");
        assert_eq!(decision(&mem), "CHANGES_REQUESTED", "{change}");
        assert!(!warnings(&messages).is_empty(), "{change}");
    }
}

#[test]
fn push_right_after_the_post_leaves_earlier_decisions_alone() {
    let mem = memory();
    mem.set_reviews(vec![old_review(50, "APPROVED")]);
    mem.set_head_after_post(Some(NEWER_HEAD));
    let (outcome, messages) = publish(&mem, "REQUEST_CHANGES", Vec::new());
    assert!(outcome.published);
    assert_eq!(
        mem.review_states(),
        BTreeMap::from([
            (50, "APPROVED".to_string()),
            (100, "CHANGES_REQUESTED".to_string())
        ])
    );
    assert_eq!(decision(&mem), "CHANGES_REQUESTED");
    assert!(
        notices(&messages)
            .iter()
            .any(|text| text.contains("left earlier ByteMark decisions in place"))
    );
}

#[test]
fn comment_needs_no_read_before_the_post() {
    let mem = memory();
    let (outcome, messages) = publish(&mem, "COMMENT", Vec::new());
    assert!(outcome.published);
    assert!(warnings(&messages).is_empty());
    assert_eq!(
        mem.calls(),
        vec![
            "POST repos/o/r/pulls/9/reviews",
            "POST repos/o/r/statuses/cccccccccccccccccccccccccccccccccccccccc",
            "GET repos/o/r/pulls/9/reviews?per_page=100",
        ]
    );
}

#[test]
fn late_run_does_not_look_for_decisions_to_dismiss() {
    let mem = memory();
    mem.set_reviews(vec![old_review(50, "CHANGES_REQUESTED")]);
    mem.set_head(NEWER_HEAD);
    let (outcome, _) = publish(&mem, "APPROVE", Vec::new());
    assert!(outcome.head_moved);
    assert_eq!(outcome.review_event, "COMMENT");
    assert_eq!(
        mem.calls(),
        vec![
            "GET repos/o/r/pulls/9",
            "POST repos/o/r/pulls/9/reviews",
            "POST repos/o/r/statuses/cccccccccccccccccccccccccccccccccccccccc",
        ]
    );
}

#[test]
fn rejected_event_posted_as_a_comment_keeps_the_same_decision() {
    let mem = memory();
    mem.set_reviews(vec![
        old_review(50, "APPROVED"),
        old_review(51, "CHANGES_REQUESTED"),
    ]);
    mem.set_reject_events(&["REQUEST_CHANGES"]);
    let (outcome, messages) = publish(&mem, "REQUEST_CHANGES", Vec::new());
    assert!(outcome.published);
    assert_eq!(outcome.review_event, "COMMENT");
    assert_eq!(
        mem.review_states(),
        BTreeMap::from([
            (50, "DISMISSED".to_string()),
            (51, "CHANGES_REQUESTED".to_string()),
            (100, "COMMENTED".to_string())
        ])
    );
    assert_eq!(decision(&mem), "CHANGES_REQUESTED");
    assert!(
        warnings(&messages)
            .iter()
            .any(|text| text.contains("retrying as COMMENT"))
    );
}

#[test]
fn inline_then_body_only_then_comment_fallback_ladder() {
    let mem = memory();
    mem.set_reject_comments(true);
    mem.set_reject_events(&["REQUEST_CHANGES"]);
    let comments = vec![json!({"path": "src/lib.rs", "line": 3, "body": "fix"})];
    let (outcome, messages) = publish(&mem, "REQUEST_CHANGES", comments);
    assert!(outcome.published);
    assert_eq!(outcome.review_event, "COMMENT");
    assert_eq!(mem.post_attempts(), 3);
    let warnings = warnings(&messages);
    assert!(
        warnings
            .iter()
            .any(|text| text.contains("inline comment(s); retrying body-only"))
    );
    assert!(
        warnings
            .iter()
            .any(|text| text.contains("retrying as COMMENT"))
    );
    assert_eq!(
        mem.review_states(),
        BTreeMap::from([(100, "COMMENTED".to_string())])
    );
}

#[test]
fn failed_dismissal_warns_and_keeps_the_review() {
    let mem = memory();
    mem.set_reviews(vec![old_review(50, "CHANGES_REQUESTED")]);
    mem.set_dismiss_failure(Some("Resource not accessible by integration (HTTP 403)"));
    let (outcome, messages) = publish(&mem, "COMMENT", Vec::new());
    assert!(outcome.published);
    assert_eq!(
        mem.review_states(),
        BTreeMap::from([
            (50, "CHANGES_REQUESTED".to_string()),
            (100, "COMMENTED".to_string())
        ])
    );
    let warning = warnings(&messages).join("\n");
    assert!(warning.contains("HTTP 403"));
    assert!(warning.contains("pullrequestreview-50"));
}

#[test]
fn review_that_another_run_dismissed_first_gives_no_warning() {
    let mem = memory();
    mem.set_reviews(vec![old_review(50, "CHANGES_REQUESTED")]);
    mem.set_dismissed_by_other_run(true);
    let (outcome, messages) = publish(&mem, "COMMENT", Vec::new());
    assert!(outcome.published);
    assert_eq!(
        mem.review_states(),
        BTreeMap::from([
            (50, "DISMISSED".to_string()),
            (100, "COMMENTED".to_string())
        ])
    );
    assert!(warnings(&messages).is_empty());
}

#[test]
fn warnings_hide_the_token() {
    let leak = format!("{} {TOKEN} (HTTP 403)", "x".repeat(140));
    for deny_dismissal in [true, false] {
        let mem = memory();
        mem.set_reviews(vec![old_review(50, "CHANGES_REQUESTED")]);
        if deny_dismissal {
            mem.set_dismiss_failure(Some(&leak));
        } else {
            mem.set_deny_post(true);
            mem.set_post_error(&leak);
        }
        let (_, messages) = publish(&mem, "COMMENT", Vec::new());
        let rendered = messages
            .iter()
            .map(ActionMessage::render)
            .collect::<Vec<_>>()
            .join("\n");
        assert!(
            rendered.contains("::warning::"),
            "deny_dismissal {deny_dismissal}"
        );
        assert!(rendered.contains("xxx"), "deny_dismissal {deny_dismissal}");
        assert!(rendered.contains("***"), "deny_dismissal {deny_dismissal}");
        assert!(
            !rendered.contains(&TOKEN[..6]),
            "deny_dismissal {deny_dismissal}"
        );
    }
}

#[test]
fn failed_list_or_unnamed_author_warns_and_dismisses_nothing() {
    let mem = memory();
    mem.set_reviews(vec![old_review(50, "CHANGES_REQUESTED")]);
    mem.set_list_failure(Some(gh_fail("Server Error (HTTP 502)")));
    let (outcome, messages) = publish(&mem, "COMMENT", Vec::new());
    assert!(outcome.published);
    assert_eq!(
        mem.review_states().get(&50).map(String::as_str),
        Some("CHANGES_REQUESTED")
    );
    assert!(!warnings(&messages).is_empty());

    let mem = memory();
    mem.set_reviews(vec![old_review(50, "CHANGES_REQUESTED")]);
    mem.set_anonymous_response(true);
    let (outcome, messages) = publish(&mem, "COMMENT", Vec::new());
    assert!(outcome.published);
    assert_eq!(
        mem.review_states().get(&50).map(String::as_str),
        Some("CHANGES_REQUESTED")
    );
    assert!(warnings(&messages)[0].contains("did not name the author and id"));
}

#[test]
fn malformed_review_list_warns_and_removes_no_block() {
    for raw in ["", "null", "{}", "[null]"] {
        let mem = memory();
        mem.set_reviews(vec![old_review(50, "CHANGES_REQUESTED")]);
        mem.set_list_response_override(Some(raw));
        let (outcome, messages) = publish(&mem, "COMMENT", Vec::new());
        assert!(outcome.published, "raw {raw:?}");
        assert_eq!(
            mem.review_states().get(&50).map(String::as_str),
            Some("CHANGES_REQUESTED"),
            "raw {raw:?}"
        );
        let warning = warnings(&messages).join("\n");
        assert!(
            warning.contains("GitHub's response is not a list of reviews"),
            "raw {raw:?}: {warning}"
        );
    }
}

#[test]
fn malformed_post_response_warns_and_dismisses_nothing() {
    for raw in [
        "not-json".to_string(),
        "null".to_string(),
        "[]".to_string(),
        json!({"user": {"login": BOT}}).to_string(),
    ] {
        let mem = memory();
        mem.set_reviews(vec![old_review(50, "CHANGES_REQUESTED")]);
        mem.set_post_response_override(Some(&raw));
        let (outcome, messages) = publish(&mem, "COMMENT", Vec::new());
        assert!(outcome.published);
        assert_eq!(
            mem.review_states().get(&50).map(String::as_str),
            Some("CHANGES_REQUESTED")
        );
        let warning = warnings(&messages).join("\n");
        if raw == "not-json" {
            assert!(warning.contains("Could not parse review response JSON"));
        }
        assert!(warning.contains("did not name the author and id"));
    }
}

#[test]
fn head_that_is_readable_again_still_ends_the_old_block() {
    let mem = memory();
    mem.set_reviews(vec![old_review(50, "CHANGES_REQUESTED")]);
    mem.set_head_failure(gh_fail("Server Error (HTTP 502)"), true);
    let (outcome, _) = publish(&mem, "APPROVE", Vec::new());
    assert!(outcome.published);
    assert_eq!(
        mem.review_states(),
        BTreeMap::from([
            (50, "DISMISSED".to_string()),
            (100, "COMMENTED".to_string())
        ])
    );
}

#[test]
fn failed_post_dismisses_nothing() {
    let mem = memory();
    mem.set_reviews(vec![old_review(50, "CHANGES_REQUESTED")]);
    mem.set_deny_post(true);
    let (outcome, messages) = publish(&mem, "REQUEST_CHANGES", Vec::new());
    assert!(!outcome.published);
    assert!(outcome.status_ok.is_none());
    assert_eq!(
        mem.review_states(),
        BTreeMap::from([(50, "CHANGES_REQUESTED".to_string())])
    );
    assert!(!errors(&messages).is_empty());
    assert!(mem.statuses().is_empty());
}

// --- Posting groups and dry-run ---

#[test]
fn post_review_with_fallback_publishes_directly_when_accepted() {
    let mem = memory();
    let mut messages = Vec::new();
    let outcome = post_review_with_fallback(
        &mem,
        "o/r",
        9,
        HEAD,
        "COMMENT",
        &format!("Body\n\n{}", state_line(4)),
        &[],
        &mut messages,
    );
    assert!(outcome.published);
    assert_eq!(outcome.event, "COMMENT");
    assert_eq!(outcome.posted.id, Some(100));
    assert!(messages.is_empty());
}

#[test]
fn publish_dry_run_skips_choice_and_posting() {
    let mem = InMemoryGitHub::new(token_env().with("OA_DRY_RUN", "true"));
    mem.set_head(HEAD);
    let request = PublishRequest {
        repo: "o/r".to_string(),
        pr_number: 9,
        head_sha: HEAD.to_string(),
        scored_event: "COMMENT".to_string(),
        body: "Body".to_string(),
        inline_comments: vec![json!({"body": "a"}), json!({"body": "b"})],
        status: Some(
            CommitStatus::new("success", "ok", "bytemark/review")
                .with_sha(HEAD)
                .with_repo("o/r"),
        ),
        post_review: true,
    };
    let mut messages = Vec::new();
    let outcome = publish_review(&mem, &request, &mut messages);
    assert!(outcome.published);
    assert_eq!(outcome.review_event, "COMMENT");
    assert_eq!(outcome.review_url, "https://github.com/o/r/pull/9#dry-run");
    assert!(outcome.posted.is_none());
    assert_eq!(outcome.status_ok, Some(true));
    assert!(mem.calls().is_empty());
    assert!(mem.review_states().is_empty());
    assert!(mem.statuses().is_empty());
    assert_eq!(
        messages,
        vec![
            ActionMessage::plain("[dry-run] post PR review (COMMENT, 2 inline comments) to o/r#9"),
            ActionMessage::plain(format!(
                "[dry-run] status success (bytemark/review) on o/r@{HEAD}: ok"
            )),
        ]
    );
}

#[test]
fn post_review_false_sets_only_the_commit_status() {
    let mem = memory();
    mem.set_reviews(vec![old_review(50, "CHANGES_REQUESTED")]);
    let request = PublishRequest {
        repo: "o/r".to_string(),
        pr_number: 9,
        head_sha: HEAD.to_string(),
        scored_event: "REQUEST_CHANGES".to_string(),
        body: format!("Body\n\n{}", state_line(4)),
        inline_comments: vec![json!({"body": "a"})],
        status: Some(
            CommitStatus::new("success", "ok", "bytemark/review")
                .with_target_url("https://example.com/stale")
                .with_sha(HEAD)
                .with_repo("o/r"),
        ),
        post_review: false,
    };
    let mut messages = Vec::new();
    let outcome = publish_review(&mem, &request, &mut messages);
    assert!(outcome.published);
    assert_eq!(outcome.review_event, "REQUEST_CHANGES");
    assert_eq!(outcome.review_url, "");
    assert!(outcome.posted.is_none());
    assert!(!outcome.head_moved);
    assert_eq!(outcome.status_ok, Some(true));
    assert!(messages.is_empty());
    assert!(!mem.review_states().contains_key(&100));
    assert_eq!(
        mem.review_states().get(&50).map(String::as_str),
        Some("CHANGES_REQUESTED")
    );
    assert!(mem.dismissals().is_empty());
    let statuses = mem.statuses();
    assert_eq!(statuses.len(), 1);
    assert_eq!(statuses[0].state, "success");
    assert_eq!(statuses[0].target_url, None);
    assert!(
        mem.calls()
            .iter()
            .all(|call| call == "POST repos/o/r/statuses/cccccccccccccccccccccccccccccccccccccccc")
    );
}

#[test]
fn post_review_false_on_dry_run_prints_only_the_status_line() {
    let mem = InMemoryGitHub::new(token_env().with("OA_DRY_RUN", "true"));
    mem.set_head(HEAD);
    let request = PublishRequest {
        repo: "o/r".to_string(),
        pr_number: 9,
        head_sha: HEAD.to_string(),
        scored_event: "COMMENT".to_string(),
        body: "Body".to_string(),
        inline_comments: vec![json!({"body": "a"})],
        status: Some(
            CommitStatus::new("success", "ok", "bytemark/review")
                .with_sha(HEAD)
                .with_repo("o/r"),
        ),
        post_review: false,
    };
    let mut messages = Vec::new();
    let outcome = publish_review(&mem, &request, &mut messages);
    assert!(outcome.published);
    assert_eq!(outcome.review_event, "COMMENT");
    assert_eq!(outcome.review_url, "");
    assert!(outcome.posted.is_none());
    assert!(!outcome.head_moved);
    assert_eq!(outcome.status_ok, Some(true));
    assert!(mem.calls().is_empty());
    assert!(mem.review_states().is_empty());
    assert!(mem.statuses().is_empty());
    assert_eq!(
        messages,
        vec![ActionMessage::plain(format!(
            "[dry-run] status success (bytemark/review) on o/r@{HEAD}: ok"
        ))]
    );
}

#[test]
fn messages_render_to_their_action_streams() {
    let messages = vec![
        ActionMessage::notice("all good"),
        ActionMessage::warning("watch % out"),
        ActionMessage::error("failed\nnow"),
        ActionMessage::plain("[dry-run] status success (ctx) on o/r@111: ok"),
    ];
    assert_eq!(messages[0].stream(), OutputStream::Stdout);
    for message in &messages[1..] {
        assert_eq!(message.stream(), OutputStream::Stderr);
    }
    assert_eq!(render_stdout(&messages), "::notice::all good\n");
    assert_eq!(
        render_stderr(&messages),
        "::warning::watch %25 out\n::error::failed%0Anow\n[dry-run] status success (ctx) on o/r@111: ok\n"
    );
}

// --- Status ---

#[test]
fn status_payload_truncates_description_and_records() {
    let mem = memory();
    let mut messages = Vec::new();
    let status = CommitStatus::new("success", "x".repeat(200), "bytemark/review")
        .with_target_url("https://example.com/r")
        .with_sha("111")
        .with_repo("o/r");
    assert!(set_commit_status(&mem, &status, &mut messages));
    assert!(messages.is_empty());
    let statuses = mem.statuses();
    assert_eq!(statuses.len(), 1);
    assert_eq!(statuses[0].state, "success");
    assert_eq!(statuses[0].description.chars().count(), 140);
    assert_eq!(statuses[0].context, "bytemark/review");
    assert_eq!(
        statuses[0].target_url.as_deref(),
        Some("https://example.com/r")
    );
    assert_eq!(statuses[0].repo, "o/r");
    assert_eq!(statuses[0].sha, "111");
}

#[test]
fn status_dry_run_and_missing_token() {
    let mem = InMemoryGitHub::new(token_env().with("OA_DRY_RUN", "true"));
    let mut messages = Vec::new();
    assert!(set_commit_status(
        &mem,
        &CommitStatus::new("success", "ok", "ctx")
            .with_sha("111")
            .with_repo("o/r"),
        &mut messages,
    ));
    assert_eq!(
        messages,
        vec![ActionMessage::plain(
            "[dry-run] status success (ctx) on o/r@111: ok"
        )]
    );
    assert!(mem.statuses().is_empty());

    let no_token = InMemoryGitHub::new(ActionEnv::default());
    let mut messages = Vec::new();
    assert!(!set_commit_status(
        &no_token,
        &CommitStatus::new("success", "ok", "ctx")
            .with_sha("111")
            .with_repo("o/r"),
        &mut messages,
    ));
    assert!(messages.is_empty());
    assert!(no_token.statuses().is_empty());
}

#[test]
fn status_failure_warns_with_permission_hint() {
    for error in [
        gh_fail("Resource not accessible by integration (HTTP 403)"),
        GhError::spawn("No such file"),
    ] {
        let mem = memory();
        mem.set_status_failure(Some(error));
        let mut messages = Vec::new();
        assert!(!set_commit_status(
            &mem,
            &CommitStatus::new("success", "ok", "bytemark/review")
                .with_sha("111")
                .with_repo("o/r"),
            &mut messages,
        ));
        let warning = warnings(&messages);
        assert_eq!(warning.len(), 1);
        assert!(warning[0].contains("Could not update commit status 'bytemark/review' on o/r@111"));
        assert!(warning[0].contains("Ensure the workflow has 'statuses: write' permission."));
        assert!(mem.statuses().is_empty());
    }
}

#[test]
fn dismiss_replaced_decisions_is_noop_without_review_id() {
    let mem = memory();
    let mut messages = Vec::new();
    dismiss_replaced_decisions(
        &mem,
        "o/r",
        9,
        HEAD,
        &action_github::types::PostedReview {
            html_url: Some("https://example.com".into()),
            author_login: Some(BOT.into()),
            id: None,
            ..Default::default()
        },
        "COMMENT",
        &mut messages,
    );
    assert!(warnings(&messages)[0].contains("did not name the author and id"));
    assert!(mem.calls().is_empty());
}
