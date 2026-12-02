// Retry contract: what the shared send path resends, how long it waits and what a caller sees when it gives up.
use std::time::Duration;

use serde_json::{Value, json};

use super::harness::{Answer, Mcp, Recorded};
use crate::transport::RetryPolicy;
use crate::transport::testing::RecordingPacer;

const USERS: &str = "/rest/api/3/user/search";
const ISSUE: &str = "/rest/api/3/issue/PROJ-1";
const ISSUE_COMMENTS: &str = "/rest/api/3/issue/PROJ-1/comment";
const ISSUE_ATTACHMENTS: &str = "/rest/api/3/issue/PROJ-1/attachments";
const ATTACHMENT: &str = "/rest/api/3/attachment/10001";
const SEARCH_JQL: &str = "/rest/api/3/search/jql";
const CQL_SEARCH: &str = "/wiki/rest/api/search";
const REPO: &str = "/2.0/repositories/ws/r";
const PR_COMMENTS: &str = "/2.0/repositories/ws/r/pullrequests/7/comments";
const REPO_FILE: &str = "/2.0/repositories/ws/r/src/main/README.md";

const SECOND: Duration = Duration::from_secs(1);

fn ms(millis: u64) -> Duration {
    Duration::from_millis(millis)
}

fn limited() -> Answer {
    Answer::json(429, json!({"errorMessages": ["Rate limit exceeded"]}))
}

fn users() -> Answer {
    Answer::json(
        200,
        json!([{"accountId": "abc", "displayName": "Test User"}]),
    )
}

async fn search_users(mcp: &Mcp) -> Value {
    mcp.call("jira_search_users", json!({"query": "Test User"}))
        .await
}

async fn search_users_err(mcp: &Mcp) -> Value {
    mcp.call_err("jira_search_users", json!({"query": "Test User"}))
        .await
}

async fn add_comment(mcp: &Mcp) -> Value {
    mcp.call_raw(
        "jira_add_comment",
        json!({"issue_key": "PROJ-1", "comment": "Deployed to staging"}),
    )
    .await
}

fn signature(req: &Recorded) -> (String, String, Option<String>, Option<String>, Vec<u8>) {
    let auth = req
        .headers
        .get("authorization")
        .map(|v| v.to_str().expect("ascii header").to_string());
    (
        req.method.clone(),
        req.path.clone(),
        req.query.clone(),
        auth,
        req.body.clone(),
    )
}

/// Asserts `count` requests reached the fake and every one repeats the first exactly.
fn assert_identical_requests(mcp: &Mcp, count: usize) {
    let requests = mcp.fake.requests();
    assert_eq!(requests.len(), count, "requests seen by the fake");
    for request in &requests[1..] {
        assert_eq!(signature(request), signature(&requests[0]));
    }
}

fn assert_rate_limited(err: &Value, message: &str, retry_after_seconds: u64, source: &str) {
    assert_eq!(err["code"], -32603, "unexpected error object: {err}");
    assert_eq!(err["message"], message);
    assert_eq!(
        err["data"],
        json!({
            "reason": "rate_limited",
            "retry_after_seconds": retry_after_seconds,
            "retry_after_source": source
        })
    );
}

// ---- 429 then success, one case per product and per wait source ----

#[tokio::test]
async fn jira_429_with_retry_after_seconds_is_retried_after_that_wait() {
    let mcp = Mcp::start().await;
    mcp.fake.on_sequence(
        "GET",
        USERS,
        vec![limited().header("Retry-After", "2"), users()],
    );

    let out = search_users(&mcp).await;
    assert_eq!(out["total"], 1);
    assert_eq!(out["users"][0]["accountId"], "abc");
    assert_eq!(mcp.sleeps(), vec![2 * SECOND]);
    assert_identical_requests(&mcp, 2);
    assert_eq!(
        mcp.fake.requests()[1].query_pairs(),
        vec![
            ("query".to_string(), "Test User".to_string()),
            ("maxResults".to_string(), "10".to_string()),
        ]
    );
}

#[tokio::test]
async fn confluence_429_with_retry_after_http_date_waits_until_that_date() {
    let mcp = Mcp::start().await;
    mcp.fake.on_sequence(
        "GET",
        CQL_SEARCH,
        vec![
            Answer::json(429, json!({"message": "Too many requests"}))
                .header("Date", "Wed, 02 Dec 2026 15:00:00 GMT")
                .header("Retry-After", "Wed, 02 Dec 2026 15:00:07 GMT"),
            Answer::json(200, json!({"results": [], "size": 0})),
        ],
    );

    let out = mcp
        .call("confluence_search", json!({"cql": "type = page"}))
        .await;
    assert_eq!(out["results"], json!([]));
    assert_eq!(mcp.sleeps(), vec![7 * SECOND]);
    assert_identical_requests(&mcp, 2);
}

#[tokio::test]
async fn bitbucket_429_without_a_wait_header_backs_off_and_doubles() {
    let mcp = Mcp::start().await;
    let limit = Answer::text(429, "Rate limit for this resource has been exceeded");
    mcp.fake.on_sequence(
        "GET",
        REPO,
        vec![
            limit.clone(),
            limit.clone(),
            limit,
            Answer::json(200, json!({"slug": "r"})),
        ],
    );

    let out = mcp
        .call("bitbucket_get_repository", json!({"repo_slug": "r"}))
        .await;
    assert_eq!(out["slug"], "r");
    assert_eq!(mcp.sleeps(), vec![ms(700), ms(1400), ms(2800)]);
    assert_identical_requests(&mcp, 4);
}

#[tokio::test]
async fn backoff_is_spread_by_the_jitter_draw() {
    let mcp = Mcp::start_with_retry(RetryPolicy::default(), RecordingPacer::new(0.5)).await;
    mcp.fake.on_sequence(
        "GET",
        REPO,
        vec![
            Answer::text(429, "slow down"),
            Answer::text(429, "slow down"),
            Answer::json(200, json!({"slug": "r"})),
        ],
    );

    mcp.call("bitbucket_get_repository", json!({"repo_slug": "r"}))
        .await;
    assert_eq!(mcp.sleeps(), vec![SECOND, 2 * SECOND]);
}

#[tokio::test]
async fn a_server_wait_is_only_ever_lengthened_by_jitter() {
    let mcp = Mcp::start_with_retry(RetryPolicy::default(), RecordingPacer::new(0.5)).await;
    mcp.fake.on_sequence(
        "GET",
        USERS,
        vec![limited().header("Retry-After", "1"), users()],
    );

    search_users(&mcp).await;
    assert_eq!(mcp.sleeps(), vec![ms(1150)]);
}

#[tokio::test]
async fn jira_429_with_only_rate_limit_reset_waits_until_the_reset() {
    let mcp = Mcp::start().await;
    mcp.fake.on_sequence(
        "GET",
        USERS,
        vec![
            limited()
                .header("Date", "Wed, 08 Oct 2025 14:59:48 GMT")
                .header("X-RateLimit-Reset", "2025-10-08T15:00:00Z"),
            users(),
        ],
    );

    search_users(&mcp).await;
    assert_eq!(mcp.sleeps(), vec![12 * SECOND]);
    assert_identical_requests(&mcp, 2);
}

#[tokio::test]
async fn bitbucket_text_endpoint_is_retried_too() {
    let mcp = Mcp::start().await;
    mcp.fake.on_sequence(
        "GET",
        REPO_FILE,
        vec![
            Answer::text(429, "slow down").header("Retry-After", "1"),
            Answer::text(200, "# Title\n"),
        ],
    );

    let out = mcp
        .call_text(
            "bitbucket_get_file",
            json!({"repo_slug": "r", "commit": "main", "path": "README.md"}),
        )
        .await;
    assert_eq!(out, "# Title\n");
    assert_eq!(mcp.sleeps(), vec![SECOND]);
    assert_identical_requests(&mcp, 2);
}

// ---- giving up ----

#[tokio::test]
async fn a_429_on_every_attempt_fails_with_the_status_and_the_wait() {
    let mcp = Mcp::start().await;
    mcp.fake
        .on_sequence("GET", USERS, vec![limited().header("Retry-After", "3")]);

    let err = search_users_err(&mcp).await;
    assert_rate_limited(
        &err,
        r#"Jira returned 429 Too Many Requests: {"errorMessages":["Rate limit exceeded"]} (rate limited after 4 attempts; retry after 3 seconds)"#,
        3,
        "server",
    );
    assert_eq!(mcp.sleeps(), vec![3 * SECOND; 3]);
    assert_identical_requests(&mcp, 4);
}

#[tokio::test]
async fn a_429_on_every_attempt_without_a_wait_header_suggests_the_next_backoff() {
    let mcp = Mcp::start().await;
    mcp.fake.on_raw("GET", REPO, 429, "slow down");

    let err = mcp
        .call_err("bitbucket_get_repository", json!({"repo_slug": "r"}))
        .await;
    assert_rate_limited(
        &err,
        "Bitbucket returned 429 Too Many Requests: slow down (rate limited after 4 attempts; no retry time given, wait at least 8 seconds)",
        8,
        "backoff",
    );
    assert_eq!(mcp.sleeps(), vec![ms(700), ms(1400), ms(2800)]);
    assert_eq!(mcp.fake.requests().len(), 4);
}

#[tokio::test]
async fn a_wait_above_the_cap_fails_at_once_without_sleeping() {
    let mcp = Mcp::start().await;
    mcp.fake.on_sequence(
        "GET",
        USERS,
        vec![limited().header("Retry-After", "1847"), users()],
    );

    let err = search_users_err(&mcp).await;
    assert_rate_limited(
        &err,
        r#"Jira returned 429 Too Many Requests: {"errorMessages":["Rate limit exceeded"]} (rate limited after 1 attempt; retry after 1847 seconds)"#,
        1847,
        "server",
    );
    assert!(mcp.sleeps().is_empty());
    assert_eq!(mcp.fake.requests().len(), 1);
}

#[tokio::test]
async fn a_wait_at_the_cap_is_still_honoured() {
    let mcp = Mcp::start().await;
    mcp.fake.on_sequence(
        "GET",
        USERS,
        vec![limited().header("Retry-After", "20"), users()],
    );

    search_users(&mcp).await;
    assert_eq!(mcp.sleeps(), vec![20 * SECOND]);
}

#[tokio::test]
async fn retries_stop_when_the_waits_would_pass_the_budget() {
    let mcp = Mcp::start().await;
    mcp.fake
        .on_sequence("GET", USERS, vec![limited().header("Retry-After", "15")]);

    let err = search_users_err(&mcp).await;
    assert_rate_limited(
        &err,
        r#"Jira returned 429 Too Many Requests: {"errorMessages":["Rate limit exceeded"]} (rate limited after 3 attempts; retry after 15 seconds)"#,
        15,
        "server",
    );
    assert_eq!(mcp.sleeps(), vec![15 * SECOND, 15 * SECOND]);
    assert_eq!(mcp.fake.requests().len(), 3);
}

#[tokio::test]
async fn time_spent_on_slow_requests_counts_against_the_budget() {
    let mut pacer = RecordingPacer::new(0.0);
    pacer.exchange_cost = 25 * SECOND;
    let mcp = Mcp::start_with_retry(RetryPolicy::default(), pacer).await;
    mcp.fake
        .on_sequence("GET", USERS, vec![limited().header("Retry-After", "10")]);

    let err = search_users_err(&mcp).await;
    assert_eq!(err["data"]["retry_after_seconds"], 10);
    assert_eq!(mcp.sleeps(), vec![10 * SECOND]);
    assert_eq!(mcp.fake.requests().len(), 2);
}

#[tokio::test]
async fn one_attempt_turns_retries_off() {
    let policy = RetryPolicy {
        max_attempts: 1,
        ..RetryPolicy::default()
    };
    let mcp = Mcp::start_with_retry(policy, RecordingPacer::new(0.0)).await;
    mcp.fake.on_sequence(
        "GET",
        USERS,
        vec![limited().header("Retry-After", "1"), users()],
    );

    let err = search_users_err(&mcp).await;
    assert_rate_limited(
        &err,
        r#"Jira returned 429 Too Many Requests: {"errorMessages":["Rate limit exceeded"]} (rate limited after 1 attempt; retry after 1 second)"#,
        1,
        "server",
    );
    assert!(mcp.sleeps().is_empty());
    assert_eq!(mcp.fake.requests().len(), 1);
}

#[tokio::test]
async fn the_error_prefix_of_jira_search_is_kept_in_front_of_a_429() {
    let mcp = Mcp::start().await;
    mcp.fake.on_sequence(
        "POST",
        SEARCH_JQL,
        vec![limited().header("Retry-After", "2")],
    );

    let err = mcp
        .call_err("jira_search", json!({"jql": "project = PROJ"}))
        .await;
    assert_rate_limited(
        &err,
        r#"Jira search/jql failed: Jira returned 429 Too Many Requests: {"errorMessages":["Rate limit exceeded"]} (rate limited after 4 attempts; retry after 2 seconds)"#,
        2,
        "server",
    );
    assert_identical_requests(&mcp, 4);
}

// ---- 502, 503 and 504: repeatable methods only ----

#[tokio::test]
async fn gateway_errors_on_get_are_retried() {
    for status in [502, 503, 504] {
        let mcp = Mcp::start().await;
        mcp.fake.on_sequence(
            "GET",
            USERS,
            vec![Answer::text(status, "try later"), users()],
        );

        let out = search_users(&mcp).await;
        assert_eq!(out["total"], 1, "status {status}");
        assert_eq!(mcp.sleeps(), vec![ms(700)], "status {status}");
        assert_identical_requests(&mcp, 2);
    }
}

#[tokio::test]
async fn a_503_with_retry_after_waits_that_long() {
    let mcp = Mcp::start().await;
    mcp.fake.on_sequence(
        "GET",
        USERS,
        vec![
            Answer::text(503, "maintenance").header("Retry-After", "4"),
            users(),
        ],
    );

    search_users(&mcp).await;
    assert_eq!(mcp.sleeps(), vec![4 * SECOND]);
}

#[tokio::test]
async fn a_503_with_only_a_rate_limit_reset_header_backs_off_normally() {
    let mcp = Mcp::start().await;
    mcp.fake.on_sequence(
        "GET",
        USERS,
        vec![
            Answer::text(503, "try later").header("X-RateLimit-Reset", "2099-01-01T00:00:00Z"),
            users(),
        ],
    );

    let out = search_users(&mcp).await;
    assert_eq!(out["total"], 1);
    assert_eq!(mcp.sleeps(), vec![ms(700)]);
    assert_identical_requests(&mcp, 2);
}

#[tokio::test]
async fn a_503_asking_for_more_than_the_cap_is_not_retried() {
    let mcp = Mcp::start().await;
    mcp.fake.on_sequence(
        "GET",
        USERS,
        vec![Answer::text(503, "try later").header("Retry-After", "600")],
    );

    let err = search_users_err(&mcp).await;
    assert_eq!(err["code"], -32603);
    assert_eq!(
        err["message"],
        "Jira returned 503 Service Unavailable: try later"
    );
    assert!(err.get("data").is_none_or(Value::is_null), "{err}");
    assert!(mcp.sleeps().is_empty());
    assert_eq!(mcp.fake.requests().len(), 1);
}

#[tokio::test]
async fn a_503_on_every_get_keeps_the_plain_error_text() {
    let mcp = Mcp::start().await;
    mcp.fake.on_raw("GET", USERS, 503, "try later");

    let err = search_users_err(&mcp).await;
    assert_eq!(err["code"], -32603);
    assert_eq!(
        err["message"],
        "Jira returned 503 Service Unavailable: try later"
    );
    assert!(err.get("data").is_none());
    assert_eq!(mcp.sleeps(), vec![ms(700), ms(1400), ms(2800)]);
    assert_eq!(mcp.fake.requests().len(), 4);
}

#[tokio::test]
async fn gateway_errors_on_post_are_never_retried() {
    for status in [502, 503, 504] {
        let mcp = Mcp::start().await;
        mcp.fake.on_sequence(
            "POST",
            ISSUE_COMMENTS,
            vec![
                Answer::text(status, "try later").header("Retry-After", "1"),
                Answer::json(201, json!({"id": "10200"})),
            ],
        );

        let resp = add_comment(&mcp).await;
        let message = resp["error"]["message"].as_str().expect("error message");
        assert!(
            message.starts_with(&format!("Jira returned {status} ")),
            "{message}"
        );
        assert!(message.ends_with(": try later"), "{message}");
        assert!(mcp.sleeps().is_empty(), "status {status}");
        assert_eq!(mcp.fake.requests().len(), 1, "status {status}");
    }
}

#[tokio::test]
async fn other_statuses_are_sent_once() {
    for status in [400, 401, 403, 404, 409, 500, 501] {
        let mcp = Mcp::start().await;
        mcp.fake
            .on_sequence("GET", USERS, vec![Answer::text(status, "no"), users()]);

        let err = search_users_err(&mcp).await;
        let message = err["message"].as_str().expect("error message");
        assert!(message.starts_with(&format!("Jira returned {status} ")));
        assert!(mcp.sleeps().is_empty(), "status {status}");
        assert_eq!(mcp.fake.requests().len(), 1, "status {status}");
    }
}

// ---- writes ----

#[tokio::test]
async fn a_post_429_that_names_its_wait_is_resent_with_the_same_body() {
    let mcp = Mcp::start().await;
    mcp.fake.on_sequence(
        "POST",
        ISSUE_COMMENTS,
        vec![
            limited().header("Retry-After", "1"),
            Answer::json(201, json!({"id": "10200"})),
        ],
    );

    let resp = add_comment(&mcp).await;
    assert!(resp.get("error").is_none(), "tool failed: {resp:#}");
    assert_eq!(mcp.sleeps(), vec![SECOND]);
    assert_identical_requests(&mcp, 2);
    assert_eq!(
        mcp.fake.requests()[1].json(),
        json!({"body": {"type": "doc", "version": 1, "content": [
            {"type": "paragraph", "content": [{"type": "text", "text": "Deployed to staging"}]}
        ]}})
    );
}

#[tokio::test]
async fn a_post_429_without_a_wait_header_is_not_resent() {
    let mcp = Mcp::start().await;
    mcp.fake.on_sequence(
        "POST",
        PR_COMMENTS,
        vec![
            Answer::text(429, "slow down"),
            Answer::json(201, json!({"id": 60})),
        ],
    );

    let err = mcp
        .call_err(
            "bitbucket_create_pull_request_comment",
            json!({"repo_slug": "r", "pull_request_id": 7, "content": "Nice work"}),
        )
        .await;
    assert_rate_limited(
        &err,
        "Bitbucket returned 429 Too Many Requests: slow down (rate limited after 1 attempt; no retry time given, wait at least 1 second)",
        1,
        "backoff",
    );
    assert!(mcp.sleeps().is_empty());
    assert_eq!(mcp.fake.requests().len(), 1);
}

#[tokio::test]
async fn a_put_is_resent_with_the_same_body_after_a_503() {
    let mcp = Mcp::start().await;
    mcp.fake.on_sequence(
        "PUT",
        ISSUE,
        vec![Answer::text(503, "try later"), Answer::text(204, "")],
    );

    let out = mcp
        .call(
            "jira_update_summary",
            json!({"issue_key": "PROJ-1", "summary": "New title"}),
        )
        .await;
    assert_eq!(out, json!({"ok": true}));
    assert_eq!(mcp.sleeps(), vec![ms(700)]);
    assert_identical_requests(&mcp, 2);
    assert_eq!(
        mcp.fake.requests()[1].json(),
        json!({"fields": {"summary": "New title"}})
    );
}

#[tokio::test]
async fn a_put_that_dies_after_a_retried_503_says_the_first_attempt_may_have_applied() {
    let mcp = Mcp::start().await;
    mcp.fake.on_sequence(
        "PUT",
        ISSUE,
        vec![Answer::text(503, "try later").header("Connection", "close")],
    );
    mcp.fake.reset_connections_after(1, 3);

    let err = mcp
        .call_err(
            "jira_update_summary",
            json!({"issue_key": "PROJ-1", "summary": "New title"}),
        )
        .await;
    let message = err["message"].as_str().expect("error message");
    assert!(message.starts_with("Jira request failed: "), "{message}");
    assert!(
        message.ends_with(
            " (an earlier attempt failed with 503 Service Unavailable and may have been applied)"
        ),
        "{message}"
    );
    assert_eq!(mcp.sleeps(), vec![ms(700), ms(1400), ms(2800)]);
    assert_eq!(mcp.fake.connections(), 4);
    assert_eq!(mcp.fake.requests().len(), 1);
}

#[tokio::test]
async fn an_error_after_a_retried_delete_says_the_first_attempt_may_have_applied() {
    let mcp = Mcp::start().await;
    mcp.fake.on_sequence(
        "DELETE",
        ATTACHMENT,
        vec![
            Answer::text(504, "upstream timed out"),
            Answer::json(404, json!({"errorMessages": ["Attachment does not exist"]})),
        ],
    );

    let err = mcp
        .call_err("jira_delete_attachment", json!({"attachment_id": "10001"}))
        .await;
    assert_eq!(
        err["message"],
        r#"Jira returned 404 Not Found: {"errorMessages":["Attachment does not exist"]} (an earlier attempt failed with 504 Gateway Timeout and may have been applied)"#
    );
    assert_eq!(mcp.fake.requests().len(), 2);
}

#[tokio::test]
async fn an_error_after_a_retried_get_carries_no_such_note() {
    let mcp = Mcp::start().await;
    mcp.fake.on_sequence(
        "GET",
        USERS,
        vec![
            Answer::text(504, "upstream timed out"),
            Answer::text(404, "gone"),
        ],
    );

    let err = search_users_err(&mcp).await;
    assert_eq!(err["message"], "Jira returned 404 Not Found: gone");
}

// ---- connection failures ----

#[tokio::test]
async fn a_connection_reset_on_get_is_retried() {
    let mcp = Mcp::start().await;
    mcp.fake.on_sequence("GET", USERS, vec![users()]);
    mcp.fake.reset_next_connections(1);

    let out = search_users(&mcp).await;
    assert_eq!(out["total"], 1);
    assert_eq!(mcp.sleeps(), vec![ms(700)]);
    assert_eq!(mcp.fake.connections(), 2);
    assert_eq!(mcp.fake.requests().len(), 1);
}

#[tokio::test]
async fn a_connection_reset_on_every_attempt_reports_the_transport_error() {
    let mcp = Mcp::start().await;
    mcp.fake.reset_next_connections(10);

    let err = search_users_err(&mcp).await;
    let message = err["message"].as_str().expect("error message");
    assert!(message.starts_with("Jira request failed: "), "{message}");
    assert_eq!(mcp.sleeps(), vec![ms(700), ms(1400), ms(2800)]);
    assert_eq!(mcp.fake.connections(), 4);
    assert!(mcp.fake.requests().is_empty());
}

#[tokio::test]
async fn a_connection_reset_on_post_is_not_retried() {
    let mcp = Mcp::start().await;
    mcp.fake
        .on("POST", ISSUE_COMMENTS, 201, json!({"id": "10200"}));
    mcp.fake.reset_next_connections(1);

    let resp = add_comment(&mcp).await;
    let message = resp["error"]["message"].as_str().expect("error message");
    assert!(message.starts_with("Jira request failed: "), "{message}");
    assert!(mcp.sleeps().is_empty());
    assert_eq!(mcp.fake.connections(), 1);
    assert!(mcp.fake.requests().is_empty());
}

#[tokio::test]
async fn a_request_timeout_is_not_retried() {
    let mcp = Mcp::start_with_timeout(ms(50)).await;
    mcp.fake.on_sequence("GET", USERS, vec![Answer::hang()]);

    let err = search_users_err(&mcp).await;
    let message = err["message"].as_str().expect("error message");
    assert!(message.starts_with("Jira request failed: "), "{message}");
    assert!(mcp.sleeps().is_empty());
    assert!(mcp.fake.requests().len() <= 1);
}

// ---- response bodies that break off ----

#[tokio::test]
async fn a_broken_response_body_on_get_is_retried() {
    let mcp = Mcp::start().await;
    mcp.fake
        .on_sequence("GET", USERS, vec![Answer::cut_short(), users()]);

    let out = search_users(&mcp).await;
    assert_eq!(out["total"], 1);
    assert_eq!(mcp.sleeps(), vec![ms(700)]);
    assert_eq!(mcp.fake.requests().len(), 2);
}

#[tokio::test]
async fn a_broken_response_body_on_every_attempt_reports_the_read_failure() {
    let mcp = Mcp::start().await;
    mcp.fake
        .on_sequence("GET", USERS, vec![Answer::cut_short()]);

    let err = search_users_err(&mcp).await;
    let message = err["message"].as_str().expect("error message");
    assert!(
        message.starts_with("Failed to read Jira response: "),
        "{message}"
    );
    assert_eq!(mcp.sleeps(), vec![ms(700), ms(1400), ms(2800)]);
    assert_eq!(mcp.fake.requests().len(), 4);
}

#[tokio::test]
async fn a_broken_response_body_on_post_is_not_retried() {
    let mcp = Mcp::start().await;
    mcp.fake
        .on_sequence("POST", ISSUE_COMMENTS, vec![Answer::cut_short()]);

    let resp = add_comment(&mcp).await;
    let message = resp["error"]["message"].as_str().expect("error message");
    assert!(
        message.starts_with("Failed to read Jira response: "),
        "{message}"
    );
    assert!(mcp.sleeps().is_empty());
    assert_eq!(mcp.fake.requests().len(), 1);
}

// ---- multipart upload: the body cannot be cloned, so it is rebuilt ----

async fn upload(mcp: &Mcp, payload: &[u8]) -> (u16, String) {
    let ticket = mcp
        .call(
            "jira_get_attachment_upload_url",
            json!({"issue_key": "PROJ-1", "filename": "report.bin"}),
        )
        .await;
    let url = ticket["upload_url"].as_str().expect("upload_url");
    let resp = reqwest::Client::new()
        .put(url)
        .body(payload.to_vec())
        .send()
        .await
        .expect("PUT upload");
    let status = resp.status().as_u16();
    (status, resp.text().await.expect("read upload response"))
}

fn contains(haystack: &[u8], needle: &[u8]) -> bool {
    haystack.windows(needle.len()).any(|w| w == needle)
}

/// The multipart body with its random boundary replaced, so two sends can be compared.
fn without_boundary(req: &Recorded) -> Vec<u8> {
    let content_type = req.headers["content-type"].to_str().expect("content type");
    let boundary = content_type
        .split_once("boundary=")
        .expect("multipart boundary")
        .1;
    String::from_utf8_lossy(&req.body)
        .replace(boundary, "BOUNDARY")
        .into_bytes()
}

#[tokio::test]
async fn a_multipart_upload_is_rebuilt_and_resent_after_a_429() {
    let mcp = Mcp::start().await;
    mcp.fake.on_sequence(
        "POST",
        ISSUE_ATTACHMENTS,
        vec![
            limited().header("Retry-After", "1"),
            Answer::json(
                200,
                json!([{"id": "10", "filename": "report.bin", "size": 4096}]),
            ),
        ],
    );
    let payload: Vec<u8> = (0..4096u32).map(|i| (i % 251) as u8).collect();

    let (status, body) = upload(&mcp, &payload).await;
    assert_eq!(status, 200, "{body}");
    let out: Value = serde_json::from_str(&body).expect("upload response JSON");
    assert_eq!(out["attachments"][0]["id"], "10");
    assert_eq!(mcp.sleeps(), vec![SECOND]);

    let requests = mcp.fake.requests();
    assert_eq!(requests.len(), 2);
    for request in &requests {
        assert_eq!(request.method, "POST");
        assert_eq!(request.path, ISSUE_ATTACHMENTS);
        assert_eq!(request.headers["x-atlassian-token"], "no-check");
        assert!(contains(&request.body, br#"filename="report.bin""#));
        assert!(contains(&request.body, &payload));
        assert_eq!(
            request.headers["content-length"]
                .to_str()
                .expect("content length"),
            request.body.len().to_string()
        );
    }
    assert_eq!(
        without_boundary(&requests[0]),
        without_boundary(&requests[1])
    );
    assert_eq!(
        requests[0].headers["authorization"],
        requests[1].headers["authorization"]
    );
}

#[tokio::test]
async fn a_multipart_upload_is_not_resent_after_a_503() {
    let mcp = Mcp::start().await;
    mcp.fake.on_sequence(
        "POST",
        ISSUE_ATTACHMENTS,
        vec![
            Answer::text(503, "try later"),
            Answer::json(200, json!([{"id": "10"}])),
        ],
    );

    let (status, body) = upload(&mcp, b"hello").await;
    assert_eq!(status, 502);
    assert_eq!(body, "Jira returned 503 Service Unavailable: try later");
    assert!(mcp.sleeps().is_empty());
    assert_eq!(mcp.fake.requests().len(), 1);
}

#[tokio::test]
async fn a_multipart_upload_that_stays_rate_limited_reports_the_wait() {
    let mcp = Mcp::start().await;
    mcp.fake.on_sequence(
        "POST",
        ISSUE_ATTACHMENTS,
        vec![Answer::text(429, "slow down").header("Retry-After", "2")],
    );

    let (status, body) = upload(&mcp, b"hello").await;
    assert_eq!(status, 502);
    assert_eq!(
        body,
        "Jira returned 429 Too Many Requests: slow down (rate limited after 4 attempts; retry after 2 seconds)"
    );
    assert_eq!(mcp.sleeps(), vec![2 * SECOND; 3]);
    assert_eq!(mcp.fake.requests().len(), 4);
}

#[tokio::test]
async fn a_login_failure_on_the_attachment_upload_is_reported() {
    let mcp = Mcp::start().await;
    mcp.fake.on_sequence(
        "POST",
        ISSUE_ATTACHMENTS,
        vec![Answer::json(200, json!([])).header("X-Seraph-LoginReason", "AUTHENTICATED_FAILED")],
    );

    let (status, body) = upload(&mcp, b"hello").await;
    assert_eq!(status, 502, "{body}");
    assert!(
        body.contains("X-Seraph-LoginReason AUTHENTICATED_FAILED (check email and API token)"),
        "{body}"
    );
    assert!(mcp.sleeps().is_empty());
    assert_eq!(mcp.fake.requests().len(), 1);
}

// ---- the fake itself ----

#[tokio::test]
async fn fake_sequence_serves_in_order_and_repeats_the_last_answer() {
    let mcp = Mcp::start().await;
    mcp.fake.on_sequence(
        "GET",
        "/x",
        vec![
            Answer::text(201, "one").header("X-Step", "1"),
            Answer::json(202, json!({"step": 2})),
        ],
    );
    let client = reqwest::Client::new();
    let url = format!("{}/x", mcp.fake.base_url);

    let first = client.get(&url).send().await.expect("first GET");
    assert_eq!(first.status().as_u16(), 201);
    assert_eq!(first.headers()["x-step"], "1");
    assert_eq!(first.text().await.expect("body"), "one");
    for _ in 0..2 {
        let later = client.get(&url).send().await.expect("later GET");
        assert_eq!(later.status().as_u16(), 202);
        assert!(later.headers().get("x-step").is_none());
        assert_eq!(later.text().await.expect("body"), r#"{"step":2}"#);
    }
}

#[tokio::test]
async fn fake_resets_only_the_connections_it_was_asked_to() {
    let mcp = Mcp::start().await;
    mcp.fake.on_raw("GET", "/x", 200, "ok");
    mcp.fake.reset_next_connections(1);
    let url = format!("{}/x", mcp.fake.base_url);

    let refused = reqwest::Client::new().get(&url).send().await;
    assert!(refused.is_err());
    let served = reqwest::Client::new()
        .get(&url)
        .send()
        .await
        .expect("second GET");
    assert_eq!(served.text().await.expect("body"), "ok");
    assert_eq!(mcp.fake.connections(), 2);
    assert_eq!(mcp.fake.requests().len(), 1);
}

#[tokio::test]
async fn fake_cut_short_sends_the_headers_then_breaks_the_body() {
    let mcp = Mcp::start().await;
    mcp.fake.on_sequence("GET", "/x", vec![Answer::cut_short()]);

    let resp = reqwest::Client::new()
        .get(format!("{}/x", mcp.fake.base_url))
        .send()
        .await
        .expect("GET");
    assert_eq!(resp.status().as_u16(), 200);
    assert!(resp.bytes().await.is_err());
}
