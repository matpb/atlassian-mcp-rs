use std::collections::VecDeque;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::body::{Body, to_bytes};
use axum::extract::{Request, State};
use axum::response::Response;
use base64::Engine;
use serde_json::{Value, json};
use tokio::net::TcpListener;

use super::harness::{Answer, Mcp, Recorded};

const ISSUE: &str = "/rest/api/3/issue/PROJ-1";
const ISSUE_COMMENTS: &str = "/rest/api/3/issue/PROJ-1/comment";
const SEARCH_JQL: &str = "/rest/api/3/search/jql";
const PROJ_ISSUE: &str = "/rest/api/3/issue/PROJ-123";
const PROJ_VERSIONS: &str = "/rest/api/3/project/PROJ/versions";
const PROJ_COMMENT: &str = "/rest/api/3/issue/PROJ-123/comment/10042";
const LINK_TYPES: &str = "/rest/api/3/issueLinkType";
const ISSUE_LINK: &str = "/rest/api/3/issueLink";

fn q(pairs: &[(&str, &str)]) -> Vec<(String, String)> {
    pairs
        .iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect()
}

fn requests_to(mcp: &Mcp, path: &str) -> Vec<Recorded> {
    mcp.fake
        .requests()
        .into_iter()
        .filter(|r| r.path == path)
        .collect()
}

fn contains(haystack: &[u8], needle: &[u8]) -> bool {
    haystack.windows(needle.len()).any(|w| w == needle)
}

fn author_raw() -> Value {
    json!({
        "self": "https://example.invalid/rest/api/3/user?accountId=acc-1",
        "accountId": "acc-1",
        "displayName": "Test User",
        "emailAddress": "test.user@example.invalid",
        "active": true,
        "avatarUrls": {"48x48": "https://example.invalid/avatar.png"}
    })
}

/// ADF with a mention; Jira sends the mention text with its leading `@`.
fn description_doc() -> Value {
    json!({"type": "doc", "version": 1, "content": [
        {"type": "paragraph", "content": [{"type": "text", "text": "Login fails."}]},
        {"type": "paragraph", "content": [
            {"type": "text", "text": "Retry with "},
            {"type": "mention", "attrs": {"id": "acc-1", "text": "@Test User", "accessLevel": ""}},
            {"type": "text", "text": " later."}
        ]}
    ]})
}

fn comment_doc() -> Value {
    json!({"type": "doc", "version": 1, "content": [
        {"type": "paragraph", "content": [{"type": "text", "text": "Looks good"}]}
    ]})
}

/// Raw Jira search issue, with the noise fields Jira really sends.
fn raw_issue(key: &str, summary: &str) -> Value {
    json!({
        "expand": "operations,versionedRepresentations",
        "id": "10000",
        "key": key,
        "self": "https://example.invalid/rest/api/3/issue/10000",
        "fields": {
            "summary": summary,
            "created": "2026-10-01T09:00:00.000+0000",
            "updated": "2026-11-01T10:00:00.000+0000",
            "priority": {"name": "Medium", "id": "3"},
            "labels": ["backend"],
            "project": {"key": "PROJ"},
            "status": {
                "self": "https://example.invalid/rest/api/3/status/10000",
                "name": "To Do",
                "id": "10000",
                "statusCategory": {"id": 2, "key": "new", "name": "To Do", "colorName": "blue-gray"}
            },
            "issuetype": {"name": "Task", "id": "10001", "subtask": false, "iconUrl": "https://example.invalid/t.png"},
            "assignee": author_raw()
        }
    })
}

/// The slim form `raw_issue` must become.
fn slim_issue(key: &str, summary: &str) -> Value {
    json!({
        "key": key,
        "summary": summary,
        "status": {"name": "To Do", "id": "10000", "statusCategory": {"key": "new", "name": "To Do"}},
        "issuetype": {"name": "Task"},
        "assignee": {"displayName": "Test User", "emailAddress": "test.user@example.invalid"},
        "updated": "2026-11-01T10:00:00.000+0000"
    })
}

// ---- scripted Jira: replies in order, plus response headers the fake cannot set ----

#[derive(Clone)]
struct Reply {
    status: u16,
    headers: Vec<(&'static str, &'static str)>,
    body: String,
}

fn reply(status: u16, body: Value) -> Reply {
    Reply {
        status,
        headers: Vec::new(),
        body: body.to_string(),
    }
}

#[derive(Default)]
struct Script {
    replies: VecDeque<Reply>,
    seen: Vec<Recorded>,
}

type SharedScript = Arc<Mutex<Script>>;

async fn scripted_handle(State(script): State<SharedScript>, req: Request<Body>) -> Response {
    let (parts, body) = req.into_parts();
    let bytes = to_bytes(body, 1024 * 1024)
        .await
        .expect("read scripted body");
    let next = {
        let mut script = script.lock().expect("script lock");
        script.seen.push(Recorded {
            method: parts.method.as_str().to_string(),
            path: parts.uri.path().to_string(),
            query: parts.uri.query().map(str::to_string),
            headers: parts.headers,
            body: bytes.to_vec(),
        });
        script.replies.pop_front()
    };
    let r = next.unwrap_or(Reply {
        status: 599,
        headers: Vec::new(),
        body: "script exhausted".to_string(),
    });
    let mut builder = http::Response::builder()
        .status(r.status)
        .header(http::header::CONTENT_TYPE, "application/json");
    for (name, value) in r.headers {
        builder = builder.header(name, value);
    }
    builder.body(Body::from(r.body)).expect("scripted response")
}

/// Serves `replies` in order on 127.0.0.1 and returns the base URL and the recorded requests.
async fn scripted_jira(replies: Vec<Reply>) -> (String, SharedScript) {
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind scripted Jira");
    let addr = listener.local_addr().expect("scripted Jira address");
    let script: SharedScript = Arc::new(Mutex::new(Script {
        replies: VecDeque::from(replies),
        seen: Vec::new(),
    }));
    let app = axum::Router::new()
        .fallback(scripted_handle)
        .with_state(script.clone());
    tokio::spawn(async move {
        axum::serve(listener, app)
            .await
            .expect("serve scripted Jira");
    });
    (format!("http://{addr}"), script)
}

fn seen_requests(script: &SharedScript) -> Vec<Recorded> {
    script.lock().expect("script lock").seen.clone()
}

/// Calls a tool through the real app with `X-Atlassian-Site-Url` pointing at `site`.
async fn call_on_site(mcp: &Mcp, site: &str, tool: &str, args: Value) -> Value {
    let body = json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "tools/call",
        "params": {"name": tool, "arguments": args}
    });
    let text = reqwest::Client::new()
        .post(format!("{}/mcp", mcp.base_url))
        .header("Content-Type", "application/json")
        .header("Accept", "application/json, text/event-stream")
        .header("X-Atlassian-Site-Url", site)
        .header("X-Atlassian-Email", "tester@example.com")
        .header("X-Atlassian-Api-Token", "test-token")
        .json(&body)
        .send()
        .await
        .expect("send MCP request")
        .text()
        .await
        .expect("read MCP response");
    serde_json::from_str(&text).expect("MCP response is JSON")
}

/// Parses the JSON text of a successful tool result; panics on an error.
fn result_json(resp: &Value) -> Value {
    assert!(resp.get("error").is_none(), "tool failed: {resp:#}");
    let text = resp["result"]["content"][0]["text"]
        .as_str()
        .unwrap_or_else(|| panic!("no text content: {resp:#}"));
    serde_json::from_str(text).expect("tool output is JSON")
}

// ---- jira_get_issue ----

#[tokio::test]
async fn get_issue_slims_realistic_issue_and_drops_noise() {
    let mcp = Mcp::start().await;
    mcp.fake.on(
        "GET",
        ISSUE,
        200,
        json!({
            "id": "10000",
            "key": "PROJ-1",
            "self": "https://example.invalid/rest/api/3/issue/10000",
            "fields": {
                "summary": "Fix login",
                "description": description_doc(),
                "status": {
                    "self": "https://example.invalid/rest/api/3/status/3",
                    "name": "In Progress",
                    "id": "3",
                    "statusCategory": {"id": 4, "key": "indeterminate", "name": "In Progress", "colorName": "yellow"}
                },
                "attachment": [{
                    "id": "10001",
                    "filename": "screen.png",
                    "mimeType": "image/png",
                    "size": 2048,
                    "content": "https://example.invalid/attachment/10001",
                    "thumbnail": "https://example.invalid/thumb/10001",
                    "created": "2026-11-02T08:00:00.000+0000",
                    "author": author_raw()
                }],
                "priority": {"name": "High"},
                "labels": ["auth"],
                "reporter": author_raw(),
                "updated": "2026-11-03T09:00:00.000+0000"
            }
        }),
    );
    mcp.fake.on(
        "GET",
        ISSUE_COMMENTS,
        200,
        json!({
            "startAt": 0,
            "maxResults": 100,
            "total": 1,
            "comments": [{
                "id": "10100",
                "self": "https://example.invalid/rest/api/3/comment/10100",
                "author": author_raw(),
                "body": comment_doc(),
                "updateAuthor": author_raw(),
                "created": "2026-11-02T10:00:00.000+0000",
                "updated": "2026-11-02T10:05:00.000+0000",
                "visibility": {"type": "role", "value": "Developers"}
            }]
        }),
    );

    let out = mcp
        .call("jira_get_issue", json!({"issue_key": "PROJ-1"}))
        .await;
    assert_eq!(
        out,
        json!({
            "key": "PROJ-1",
            "summary": "Fix login",
            "description": "Login fails.\nRetry with @Test User later.",
            "status": {"name": "In Progress", "id": "3", "statusCategory": {"key": "indeterminate", "name": "In Progress"}},
            "attachments": [{
                "id": "10001",
                "filename": "screen.png",
                "mimeType": "image/png",
                "size": 2048,
                "content": "https://example.invalid/attachment/10001",
                "created": "2026-11-02T08:00:00.000+0000",
                "author": {"displayName": "Test User", "emailAddress": "test.user@example.invalid"}
            }],
            "comments": {
                "total": 1,
                "comments": [{
                    "id": "10100",
                    "author": {"displayName": "Test User", "emailAddress": "test.user@example.invalid"},
                    "created": "2026-11-02T10:00:00.000+0000",
                    "updated": "2026-11-02T10:05:00.000+0000",
                    "body": "Looks good",
                    "visibility": {"type": "role", "value": "Developers"}
                }]
            }
        })
    );
    let issue = requests_to(&mcp, ISSUE);
    assert_eq!(issue.len(), 1);
    assert_eq!(
        issue[0].query_pairs(),
        q(&[("fields", "summary,description,attachment,status")])
    );
}

#[tokio::test]
async fn get_issue_include_adf_adds_raw_documents() {
    let mcp = Mcp::start().await;
    mcp.fake.on(
        "GET",
        ISSUE,
        200,
        json!({"key": "PROJ-1", "fields": {"summary": "s", "description": description_doc(), "status": null}}),
    );
    mcp.fake.on(
        "GET",
        ISSUE_COMMENTS,
        200,
        json!({"total": 1, "comments": [{"id": "10100", "body": comment_doc()}]}),
    );

    let out = mcp
        .call(
            "jira_get_issue",
            json!({"issue_key": "PROJ-1", "include_adf": true}),
        )
        .await;
    assert_eq!(out["description_adf"], description_doc());
    assert_eq!(out["comments"]["comments"][0]["body"], "Looks good");
    assert_eq!(out["comments"]["comments"][0]["body_adf"], comment_doc());
    assert!(out["status"].is_null());
    let comments = requests_to(&mcp, ISSUE_COMMENTS);
    assert_eq!(
        comments[0].query_pairs(),
        q(&[("startAt", "0"), ("maxResults", "100")])
    );
}

#[tokio::test]
async fn get_issue_default_output_has_no_adf_keys() {
    let mcp = Mcp::start().await;
    mcp.fake.on(
        "GET",
        ISSUE,
        200,
        json!({"key": "PROJ-1", "fields": {"summary": "s", "description": description_doc()}}),
    );
    mcp.fake.on(
        "GET",
        ISSUE_COMMENTS,
        200,
        json!({"total": 0, "comments": []}),
    );

    let out = mcp
        .call("jira_get_issue", json!({"issue_key": "PROJ-1"}))
        .await;
    assert!(out.get("description_adf").is_none());
    assert_eq!(out["comments"], json!({"total": 0, "comments": []}));
}

#[tokio::test]
async fn get_issue_stops_paging_once_comment_total_is_reached() {
    let mcp = Mcp::start().await;
    mcp.fake.on(
        "GET",
        ISSUE,
        200,
        json!({"key": "PROJ-1", "fields": {"summary": "s"}}),
    );
    mcp.fake.on(
        "GET",
        ISSUE_COMMENTS,
        200,
        json!({"total": 2, "comments": [
            {"id": "1", "body": comment_doc()},
            {"id": "2", "body": comment_doc()}
        ]}),
    );

    let out = mcp
        .call("jira_get_issue", json!({"issue_key": "PROJ-1"}))
        .await;
    assert_eq!(out["comments"]["total"], 2);
    assert_eq!(requests_to(&mcp, ISSUE_COMMENTS).len(), 1);
}

#[tokio::test]
async fn get_issue_returns_comment_visibility_when_restricted() {
    let mcp = Mcp::start().await;
    mcp.fake.on(
        "GET",
        ISSUE,
        200,
        json!({"key": "PROJ-1", "fields": {"summary": "s"}}),
    );
    mcp.fake.on(
        "GET",
        ISSUE_COMMENTS,
        200,
        json!({"total": 2, "comments": [
            {"id": "1", "body": comment_doc(), "visibility": {"type": "role", "value": "Member", "identifier": "10009"}},
            {"id": "2", "body": comment_doc()}
        ]}),
    );

    let out = mcp
        .call("jira_get_issue", json!({"issue_key": "PROJ-1"}))
        .await;
    let comments = out["comments"]["comments"].as_array().unwrap();
    assert_eq!(
        comments[0]["visibility"],
        json!({"type": "role", "value": "Member"})
    );
    assert!(comments[1].get("visibility").is_none());
}

#[tokio::test]
async fn get_issue_blank_key_is_rejected_before_any_request() {
    let mcp = Mcp::start().await;
    let err = mcp
        .call_err("jira_get_issue", json!({"issue_key": "   "}))
        .await;
    assert_eq!(err["code"], -32602);
    assert_eq!(err["message"], "issue_key must not be empty");
    assert!(mcp.fake.requests().is_empty());
}

#[tokio::test]
async fn get_issue_without_fields_object_is_an_error() {
    let mcp = Mcp::start().await;
    mcp.fake.on(
        "GET",
        ISSUE,
        200,
        json!({"key": "PROJ-1", "errorMessages": []}),
    );
    let err = mcp
        .call_err("jira_get_issue", json!({"issue_key": "PROJ-1"}))
        .await;
    assert_eq!(err["code"], -32603);
    assert_eq!(err["message"], "Jira issue response missing fields");
    assert!(requests_to(&mcp, ISSUE_COMMENTS).is_empty());
}

// ---- jira_add_comment ----

#[tokio::test]
async fn add_comment_plain_text_becomes_adf_paragraphs() {
    let mcp = Mcp::start().await;
    let created =
        json!({"id": "10200", "body": comment_doc(), "self": "https://example.invalid/c/10200"});
    mcp.fake.on("POST", ISSUE_COMMENTS, 201, created.clone());

    let out = mcp
        .call(
            "jira_add_comment",
            json!({"issue_key": "PROJ-1", "comment": "First line\n\nLast line"}),
        )
        .await;
    assert_eq!(out, created);

    let req = mcp.fake.only_request();
    assert_eq!(req.method, "POST");
    assert_eq!(req.path, ISSUE_COMMENTS);
    assert!(req.query.is_none());
    assert_eq!(
        req.json(),
        json!({"body": {"type": "doc", "version": 1, "content": [
            {"type": "paragraph", "content": [{"type": "text", "text": "First line"}]},
            {"type": "paragraph", "content": []},
            {"type": "paragraph", "content": [{"type": "text", "text": "Last line"}]}
        ]}})
    );
}

#[tokio::test]
async fn add_comment_adf_format_posts_document_unchanged() {
    let mcp = Mcp::start().await;
    mcp.fake
        .on("POST", ISSUE_COMMENTS, 201, json!({"id": "10200"}));
    let adf = comment_doc().to_string();

    mcp.call(
        "jira_add_comment",
        json!({"issue_key": "PROJ-1", "comment": adf, "content_format": "ADF"}),
    )
    .await;
    assert_eq!(
        mcp.fake.only_request().json(),
        json!({"body": comment_doc()})
    );
}

#[tokio::test]
async fn add_comment_bad_format_or_blank_text_fails_before_request() {
    let mcp = Mcp::start().await;
    let bad_format = mcp
        .call_err(
            "jira_add_comment",
            json!({"issue_key": "PROJ-1", "comment": "hi", "content_format": "xml"}),
        )
        .await;
    assert_eq!(bad_format["code"], -32602);
    assert_eq!(
        bad_format["message"],
        "content_format must be \"plain\" or \"adf\", got \"xml\""
    );

    let blank = mcp
        .call_err(
            "jira_add_comment",
            json!({"issue_key": "PROJ-1", "comment": "   "}),
        )
        .await;
    assert_eq!(blank["code"], -32602);
    assert_eq!(
        blank["message"],
        "body text must not be empty when content_format is \"plain\""
    );
    assert!(mcp.fake.requests().is_empty());
}

#[tokio::test]
async fn add_comment_large_plain_text_keeps_every_line() {
    let mcp = Mcp::start().await;
    mcp.fake
        .on("POST", ISSUE_COMMENTS, 201, json!({"id": "10200"}));
    let lines: Vec<String> = (1..=2000).map(|n| format!("line {n}")).collect();

    mcp.call(
        "jira_add_comment",
        json!({"issue_key": "PROJ-1", "comment": lines.join("\n")}),
    )
    .await;
    let body = mcp.fake.only_request().json();
    let paragraphs = body["body"]["content"].as_array().expect("paragraphs");
    assert_eq!(paragraphs.len(), 2000);
    assert_eq!(paragraphs[0]["content"][0]["text"], "line 1");
    assert_eq!(paragraphs[1999]["content"][0]["text"], "line 2000");
}

// ---- jira_update_description ----

#[tokio::test]
async fn update_description_puts_adf_and_returns_ok_on_204() {
    let mcp = Mcp::start().await;
    mcp.fake.on_raw("PUT", ISSUE, 204, "");

    let out = mcp
        .call(
            "jira_update_description",
            json!({"issue_key": "PROJ-1", "description": "Line one\n\nLine two"}),
        )
        .await;
    assert_eq!(out, json!({"ok": true}));

    let req = mcp.fake.only_request();
    assert_eq!(req.method, "PUT");
    assert_eq!(req.path, ISSUE);
    assert_eq!(
        req.json(),
        json!({"fields": {"description": {"type": "doc", "version": 1, "content": [
            {"type": "paragraph", "content": [{"type": "text", "text": "Line one"}]},
            {"type": "paragraph", "content": []},
            {"type": "paragraph", "content": [{"type": "text", "text": "Line two"}]}
        ]}}})
    );
}

#[tokio::test]
async fn update_description_rejects_non_doc_adf_before_request() {
    let mcp = Mcp::start().await;
    let err = mcp
        .call_err(
            "jira_update_description",
            json!({
                "issue_key": "PROJ-1",
                "description": r#"{"type":"paragraph","version":1}"#,
                "content_format": "adf"
            }),
        )
        .await;
    assert_eq!(err["code"], -32602);
    assert_eq!(
        err["message"],
        "ADF document \"type\" must be \"doc\" (Jira Cloud REST v3), got \"paragraph\""
    );
    assert!(mcp.fake.requests().is_empty());
}

// ---- jira_update_summary ----

#[tokio::test]
async fn update_summary_trims_and_puts_fields_summary() {
    let mcp = Mcp::start().await;
    mcp.fake.on_raw("PUT", ISSUE, 204, "");

    let out = mcp
        .call(
            "jira_update_summary",
            json!({"issue_key": "PROJ-1", "summary": "  New title  "}),
        )
        .await;
    assert_eq!(out, json!({"ok": true}));
    assert_eq!(
        mcp.fake.only_request().json(),
        json!({"fields": {"summary": "New title"}})
    );
}

#[tokio::test]
async fn update_summary_returns_jira_body_when_one_is_sent() {
    let mcp = Mcp::start().await;
    mcp.fake.on("PUT", ISSUE, 200, json!({"id": "10000"}));

    let out = mcp
        .call(
            "jira_update_summary",
            json!({"issue_key": "PROJ-1", "summary": "New title"}),
        )
        .await;
    assert_eq!(out, json!({"id": "10000"}));
}

#[tokio::test]
async fn update_summary_blank_is_error_before_request() {
    let mcp = Mcp::start().await;
    let err = mcp
        .call_err(
            "jira_update_summary",
            json!({"issue_key": "PROJ-1", "summary": "  "}),
        )
        .await;
    assert_eq!(err["code"], -32602);
    assert_eq!(err["message"], "summary must not be empty");
    assert!(mcp.fake.requests().is_empty());
}

// ---- jira_create_issue ----

#[tokio::test]
async fn create_issue_posts_fields_and_returns_jira_response() {
    let mcp = Mcp::start().await;
    let created = json!({"id": "10001", "key": "PROJ-2", "self": "https://example.invalid/rest/api/3/issue/10001"});
    mcp.fake
        .on("POST", "/rest/api/3/issue", 201, created.clone());

    let out = mcp
        .call(
            "jira_create_issue",
            json!({
                "project_key": "PROJ",
                "issue_type": "Task",
                "summary": "  Fix login  ",
                "description": "Steps",
            }),
        )
        .await;
    assert_eq!(out, created);
    assert_eq!(
        mcp.fake.only_request().json(),
        json!({"fields": {
            "project": {"key": "PROJ"},
            "issuetype": {"name": "Task"},
            "summary": "Fix login",
            "description": {"type": "doc", "version": 1, "content": [
                {"type": "paragraph", "content": [{"type": "text", "text": "Steps"}]}
            ]}
        }})
    );
}

#[tokio::test]
async fn create_issue_blank_description_is_omitted() {
    let mcp = Mcp::start().await;
    mcp.fake
        .on("POST", "/rest/api/3/issue", 201, json!({"key": "PROJ-2"}));

    mcp.call(
        "jira_create_issue",
        json!({"project_key": "PROJ", "issue_type": "Task", "summary": "Fix", "description": "   "}),
    )
    .await;
    let fields = mcp.fake.only_request().json()["fields"].clone();
    assert!(fields.get("description").is_none());
    assert_eq!(fields["summary"], "Fix");
}

#[tokio::test]
async fn create_issue_blank_required_fields_fail_before_request() {
    let mcp = Mcp::start().await;
    let cases = [
        (
            json!({"project_key": " ", "issue_type": "Task", "summary": "s"}),
            "project_key must not be empty",
        ),
        (
            json!({"project_key": "PROJ", "issue_type": " ", "summary": "s"}),
            "issue_type must not be empty",
        ),
        (
            json!({"project_key": "PROJ", "issue_type": "Task", "summary": " "}),
            "summary must not be empty",
        ),
    ];
    for (args, message) in cases {
        let err = mcp.call_err("jira_create_issue", args).await;
        assert_eq!(err["code"], -32602);
        assert_eq!(err["message"], message);
    }
    assert!(mcp.fake.requests().is_empty());
}

#[tokio::test]
async fn create_issue_with_extras_posts_them_in_fields() {
    let mcp = Mcp::start().await;
    mcp.fake
        .on("POST", "/rest/api/3/issue", 201, json!({"key": "PROJ-123"}));

    mcp.call(
        "jira_create_issue",
        json!({
            "project_key": "PROJ",
            "issue_type": "Story",
            "summary": "Add export",
            "labels": ["qa"],
            "fix_versions": ["2.4.0"],
            "parent": "PROJ-1",
            "priority": "High",
        }),
    )
    .await;
    assert_eq!(
        mcp.fake.only_request().json(),
        json!({"fields": {
            "project": {"key": "PROJ"},
            "issuetype": {"name": "Story"},
            "summary": "Add export",
            "labels": ["qa"],
            "fixVersions": [{"name": "2.4.0"}],
            "parent": {"key": "PROJ-1"},
            "priority": {"name": "High"}
        }})
    );
}

#[tokio::test]
async fn create_issue_sends_version_ids_when_asked() {
    let mcp = Mcp::start().await;
    mcp.fake
        .on("POST", "/rest/api/3/issue", 201, json!({"key": "PROJ-123"}));

    mcp.call(
        "jira_create_issue",
        json!({
            "project_key": "PROJ",
            "issue_type": "Task",
            "summary": "Fix",
            "fix_versions": ["10001"],
            "fix_versions_as_ids": true,
        }),
    )
    .await;
    assert_eq!(
        mcp.fake.only_request().json()["fields"]["fixVersions"],
        json!([{"id": "10001"}])
    );
}

#[tokio::test]
async fn create_issue_invalid_extras_fail_before_request() {
    let mcp = Mcp::start().await;
    let cases = [
        (
            json!({"project_key": "PROJ", "issue_type": "Task", "summary": "s", "labels": ["a b"]}),
            r#"labels[0] must not contain whitespace (Jira labels are single words), got "a b""#,
        ),
        (
            json!({"project_key": "PROJ", "issue_type": "Task", "summary": "s", "fix_versions": ["x"], "fix_versions_as_ids": true}),
            r#"fix_versions[0] must be a numeric version id because fix_versions_as_ids is true, got "x""#,
        ),
    ];
    for (args, message) in cases {
        let err = mcp.call_err("jira_create_issue", args).await;
        assert_eq!(err["code"], -32602);
        assert_eq!(err["message"], message);
    }
    assert!(mcp.fake.requests().is_empty());
}

// ---- jira_update_fields ----

#[tokio::test]
async fn update_fields_puts_update_ops_and_fields_in_one_request() {
    let mcp = Mcp::start().await;
    mcp.fake.on_raw("PUT", PROJ_ISSUE, 204, "");

    let out = mcp
        .call(
            "jira_update_fields",
            json!({
                "issue_key": "PROJ-123",
                "add_labels": ["qa", " backend "],
                "remove_labels": ["old"],
                "add_fix_versions": ["2.4.0"],
                "remove_fix_versions": ["2.3.0"],
                "fix_versions_as_ids": false,
                "parent": " PROJ-1 ",
                "priority": "High",
            }),
        )
        .await;
    assert_eq!(
        out,
        json!({"ok": true, "issue_key": "PROJ-123", "applied": {
            "labels_added": ["qa", "backend"],
            "labels_removed": ["old"],
            "fix_versions_added": ["2.4.0"],
            "fix_versions_removed": ["2.3.0"],
            "parent": "PROJ-1",
            "priority": "High"
        }})
    );
    let req = mcp.fake.only_request();
    assert_eq!(req.method, "PUT");
    assert_eq!(req.path, PROJ_ISSUE);
    assert_eq!(req.query, None);
    assert_eq!(
        req.json(),
        json!({
            "update": {
                "labels": [{"add": "qa"}, {"add": "backend"}, {"remove": "old"}],
                "fixVersions": [{"add": {"name": "2.4.0"}}, {"remove": {"name": "2.3.0"}}]
            },
            "fields": {"parent": {"key": "PROJ-1"}, "priority": {"name": "High"}}
        })
    );
}

#[tokio::test]
async fn update_fields_never_replaces_label_or_version_lists() {
    let mcp = Mcp::start().await;
    mcp.fake.on_raw("PUT", PROJ_ISSUE, 204, "");

    mcp.call(
        "jira_update_fields",
        json!({"issue_key": "PROJ-123", "add_labels": ["qa"], "add_fix_versions": ["2.4.0"]}),
    )
    .await;
    let body = mcp.fake.only_request().json();
    assert_eq!(
        body,
        json!({"update": {
            "labels": [{"add": "qa"}],
            "fixVersions": [{"add": {"name": "2.4.0"}}]
        }})
    );
    assert!(body.get("fields").is_none());
}

#[tokio::test]
async fn update_fields_sends_version_ids_when_asked() {
    let mcp = Mcp::start().await;
    mcp.fake.on_raw("PUT", PROJ_ISSUE, 204, "");

    let out = mcp
        .call(
            "jira_update_fields",
            json!({"issue_key": "PROJ-123", "add_fix_versions": ["10001"], "fix_versions_as_ids": true}),
        )
        .await;
    assert_eq!(
        mcp.fake.only_request().json(),
        json!({"update": {"fixVersions": [{"add": {"id": "10001"}}]}})
    );
    assert_eq!(
        out,
        json!({"ok": true, "issue_key": "PROJ-123", "applied": {"fix_versions_added": ["10001"]}})
    );
}

#[tokio::test]
async fn update_fields_null_and_blank_optionals_count_as_not_given() {
    let mcp = Mcp::start().await;
    mcp.fake.on_raw("PUT", PROJ_ISSUE, 204, "");

    mcp.call(
        "jira_update_fields",
        json!({"issue_key": "PROJ-123", "add_labels": null, "remove_labels": [], "parent": "  ", "priority": "High"}),
    )
    .await;
    assert_eq!(
        mcp.fake.only_request().json(),
        json!({"fields": {"priority": {"name": "High"}}})
    );
}

#[tokio::test]
async fn update_fields_invalid_input_fails_before_request() {
    let mcp = Mcp::start().await;
    let cases = [
        (
            json!({"issue_key": "PROJ-123"}),
            "nothing to change: give at least one of add_labels, remove_labels, add_fix_versions, remove_fix_versions, parent, priority",
        ),
        (
            json!({"issue_key": "PROJ-123", "add_labels": ["a b"]}),
            r#"add_labels[0] must not contain whitespace (Jira labels are single words), got "a b""#,
        ),
        (
            json!({"issue_key": "PROJ-123", "add_labels": [" "]}),
            "add_labels[0] must not be blank",
        ),
        (
            json!({"issue_key": "PROJ-123", "add_labels": ["x"], "remove_labels": ["x"]}),
            r#"label "x" is in both add_labels and remove_labels"#,
        ),
        (
            json!({"issue_key": "PROJ-123", "add_fix_versions": ["2.4.0"], "remove_fix_versions": ["2.4.0"]}),
            r#"fix version "2.4.0" is in both add_fix_versions and remove_fix_versions"#,
        ),
        (
            json!({"issue_key": "PROJ-123", "add_fix_versions": ["2.4.0"], "fix_versions_as_ids": true}),
            r#"add_fix_versions[0] must be a numeric version id because fix_versions_as_ids is true, got "2.4.0""#,
        ),
        (
            json!({"issue_key": " ", "add_labels": ["x"]}),
            "issue_key must not be empty",
        ),
    ];
    for (args, message) in cases {
        let err = mcp.call_err("jira_update_fields", args).await;
        assert_eq!(err["code"], -32602);
        assert_eq!(err["message"], message);
    }
    assert!(mcp.fake.requests().is_empty());
}

#[tokio::test]
async fn update_fields_surfaces_jira_400() {
    let mcp = Mcp::start().await;
    mcp.fake.on(
        "PUT",
        PROJ_ISSUE,
        400,
        json!({"errorMessages": [], "errors": {"fixVersions": "Version name '9.9.9' is not valid"}}),
    );

    let err = mcp
        .call_err(
            "jira_update_fields",
            json!({"issue_key": "PROJ-123", "add_fix_versions": ["9.9.9"]}),
        )
        .await;
    assert_eq!(err["code"], -32603);
    assert_eq!(
        err["message"],
        r#"Jira returned 400 Bad Request: {"errorMessages":[],"errors":{"fixVersions":"Version name '9.9.9' is not valid"}}"#
    );
}

// ---- jira_list_project_versions ----

#[tokio::test]
async fn list_project_versions_slims_and_counts() {
    let mcp = Mcp::start().await;
    mcp.fake.on(
        "GET",
        PROJ_VERSIONS,
        200,
        json!([
            {
                "self": "https://example.invalid/rest/api/3/version/10001",
                "id": "10001",
                "name": "2.4.0",
                "description": "Spring release",
                "archived": false,
                "released": false,
                "startDate": "2026-01-05",
                "releaseDate": "2026-02-01",
                "overdue": false,
                "userReleaseDate": "01/Feb/26",
                "projectId": 10000
            },
            {"id": "10002", "name": "2.5.0", "archived": false, "released": true}
        ]),
    );

    let out = mcp
        .call("jira_list_project_versions", json!({"project_key": "PROJ"}))
        .await;
    assert_eq!(
        out,
        json!({"project_key": "PROJ", "total": 2, "versions": [
            {
                "id": "10001",
                "name": "2.4.0",
                "description": "Spring release",
                "released": false,
                "archived": false,
                "startDate": "2026-01-05",
                "releaseDate": "2026-02-01",
                "overdue": false
            },
            {
                "id": "10002",
                "name": "2.5.0",
                "description": null,
                "released": true,
                "archived": false,
                "startDate": null,
                "releaseDate": null,
                "overdue": null
            }
        ]})
    );
    let req = mcp.fake.only_request();
    assert_eq!(req.method, "GET");
    assert_eq!(req.path, PROJ_VERSIONS);
    assert_eq!(req.query, None);
}

#[tokio::test]
async fn list_project_versions_unreleased_only_drops_released_and_archived() {
    let mcp = Mcp::start().await;
    mcp.fake.on(
        "GET",
        PROJ_VERSIONS,
        200,
        json!([
            {"id": "1", "name": "1.0", "released": true, "archived": false},
            {"id": "2", "name": "0.9", "released": false, "archived": true},
            {"id": "3", "name": "2.0", "released": false, "archived": false}
        ]),
    );

    let out = mcp
        .call(
            "jira_list_project_versions",
            json!({"project_key": "PROJ", "unreleased_only": true}),
        )
        .await;
    assert_eq!(out["total"], 1);
    assert_eq!(out["versions"][0]["id"], "3");
    assert_eq!(out["versions"].as_array().map(Vec::len), Some(1));
}

#[tokio::test]
async fn list_project_versions_blank_key_and_non_list_reply() {
    let mcp = Mcp::start().await;
    let err = mcp
        .call_err("jira_list_project_versions", json!({"project_key": " "}))
        .await;
    assert_eq!(err["code"], -32602);
    assert_eq!(err["message"], "project_key must not be empty");
    assert!(mcp.fake.requests().is_empty());

    mcp.fake
        .on("GET", PROJ_VERSIONS, 200, json!({"oops": true}));
    let err = mcp
        .call_err("jira_list_project_versions", json!({"project_key": "PROJ"}))
        .await;
    assert_eq!(err["code"], -32603);
    assert_eq!(
        err["message"],
        "Jira project versions response was not a list"
    );
}

// ---- jira_update_comment / jira_delete_comment ----

fn comment_reply() -> Value {
    json!({
        "id": "10042",
        "author": {"displayName": "Test User", "emailAddress": "tester@example.com", "accountId": "abc"},
        "created": "2026-01-02T10:00:00.000+0000",
        "updated": "2026-01-03T10:00:00.000+0000",
        "body": {"type": "doc", "version": 1, "content": [{"type": "paragraph", "content": [{"type": "text", "text": "Fixed text"}]}]},
        "self": "https://example.invalid/x"
    })
}

#[tokio::test]
async fn update_comment_puts_adf_body_and_returns_slim_comment() {
    let mcp = Mcp::start().await;
    mcp.fake.on("PUT", PROJ_COMMENT, 200, comment_reply());

    let out = mcp
        .call(
            "jira_update_comment",
            json!({"issue_key": "PROJ-123", "comment_id": "10042", "comment": "Fixed text"}),
        )
        .await;
    assert_eq!(
        out,
        json!({
            "id": "10042",
            "author": {"displayName": "Test User", "emailAddress": "tester@example.com"},
            "created": "2026-01-02T10:00:00.000+0000",
            "updated": "2026-01-03T10:00:00.000+0000",
            "body": "Fixed text"
        })
    );
    let req = mcp.fake.only_request();
    assert_eq!(req.method, "PUT");
    assert_eq!(req.path, PROJ_COMMENT);
    assert_eq!(req.query, None);
    assert_eq!(
        req.json(),
        json!({"body": {"type": "doc", "version": 1, "content": [{"type": "paragraph", "content": [{"type": "text", "text": "Fixed text"}]}]}})
    );
}

#[tokio::test]
async fn update_comment_returns_visibility_of_a_restricted_comment() {
    let mcp = Mcp::start().await;
    let mut reply = comment_reply();
    reply["visibility"] = json!({"type": "role", "value": "Member", "identifier": "10009"});
    mcp.fake.on("PUT", PROJ_COMMENT, 200, reply);

    let out = mcp
        .call(
            "jira_update_comment",
            json!({"issue_key": "PROJ-123", "comment_id": "10042", "comment": "Fixed text"}),
        )
        .await;
    assert_eq!(out["id"], "10042");
    assert_eq!(out["body"], "Fixed text");
    assert_eq!(
        out["visibility"],
        json!({"type": "role", "value": "Member"})
    );
    assert_eq!(
        mcp.fake.only_request().json(),
        json!({"body": {"type": "doc", "version": 1, "content": [{"type": "paragraph", "content": [{"type": "text", "text": "Fixed text"}]}]}})
    );
}

#[tokio::test]
async fn update_comment_notify_false_sends_notify_users_false() {
    let mcp = Mcp::start().await;
    mcp.fake.on("PUT", PROJ_COMMENT, 200, comment_reply());
    mcp.call(
        "jira_update_comment",
        json!({"issue_key": "PROJ-123", "comment_id": "10042", "comment": "Fixed text", "notify": false}),
    )
    .await;
    let req = mcp.fake.only_request();
    assert_eq!(req.path, PROJ_COMMENT);
    assert_eq!(req.query_pairs(), q(&[("notifyUsers", "false")]));

    let mcp = Mcp::start().await;
    mcp.fake.on("PUT", PROJ_COMMENT, 200, comment_reply());
    mcp.call(
        "jira_update_comment",
        json!({"issue_key": "PROJ-123", "comment_id": "10042", "comment": "Fixed text", "notify": true}),
    )
    .await;
    assert_eq!(mcp.fake.only_request().query, None);
}

#[tokio::test]
async fn update_comment_empty_reply_is_ok() {
    let mcp = Mcp::start().await;
    mcp.fake.on_raw("PUT", PROJ_COMMENT, 204, "");
    let out = mcp
        .call(
            "jira_update_comment",
            json!({"issue_key": "PROJ-123", "comment_id": "10042", "comment": "Fixed text"}),
        )
        .await;
    assert_eq!(out, json!({"ok": true}));
}

#[tokio::test]
async fn update_comment_accepts_adf_and_rejects_bad_input_before_request() {
    let mcp = Mcp::start().await;
    mcp.fake.on("PUT", PROJ_COMMENT, 200, comment_reply());
    let adf = r#"{"type":"doc","version":1,"content":[{"type":"heading","attrs":{"level":2},"content":[{"type":"text","text":"Plan"}]}]}"#;
    mcp.call(
        "jira_update_comment",
        json!({"issue_key": "PROJ-123", "comment_id": "10042", "comment": adf, "content_format": "adf"}),
    )
    .await;
    assert_eq!(
        mcp.fake.only_request().json(),
        json!({"body": {"type": "doc", "version": 1, "content": [{"type": "heading", "attrs": {"level": 2}, "content": [{"type": "text", "text": "Plan"}]}]}})
    );

    let cases = [
        (
            json!({"issue_key": "PROJ-123", "comment_id": "10042", "comment": "  "}),
            r#"body text must not be empty when content_format is "plain""#,
        ),
        (
            json!({"issue_key": "PROJ-123", "comment_id": "10042", "comment": "x", "content_format": "markdown"}),
            r#"content_format must be "plain" or "adf", got "markdown""#,
        ),
        (
            json!({"issue_key": " ", "comment_id": "10042", "comment": "Fixed text"}),
            "issue_key must not be empty",
        ),
        (
            json!({"issue_key": "PROJ-123", "comment_id": " ", "comment": "Fixed text"}),
            "comment_id must not be empty",
        ),
    ];
    for (args, message) in cases {
        let err = mcp.call_err("jira_update_comment", args).await;
        assert_eq!(err["code"], -32602);
        assert_eq!(err["message"], message);
    }
    assert_eq!(mcp.fake.requests().len(), 1);
}

#[tokio::test]
async fn delete_comment_deletes_without_any_query() {
    let mcp = Mcp::start().await;
    mcp.fake.on_raw("DELETE", PROJ_COMMENT, 204, "");
    let out = mcp
        .call(
            "jira_delete_comment",
            json!({"issue_key": "PROJ-123", "comment_id": "10042"}),
        )
        .await;
    assert_eq!(out, json!({"ok": true}));
    let req = mcp.fake.only_request();
    assert_eq!(req.method, "DELETE");
    assert_eq!(req.path, PROJ_COMMENT);
    assert_eq!(req.query, None);

    let before = mcp.fake.requests().len();
    let err = mcp
        .call_err(
            "jira_delete_comment",
            json!({"issue_key": "PROJ-123", "comment_id": "10042", "notify": false}),
        )
        .await;
    // rmcp 3.11 turns argument deserialization errors into a tool result with isError, not a JSON-RPC error.
    assert_eq!(err["isError"], true);
    let text = err["content"][0]["text"].as_str().unwrap_or_default();
    assert!(
        text.starts_with("failed to deserialize parameters:") && text.contains("notify"),
        "text was {text:?}"
    );
    assert_eq!(mcp.fake.requests().len(), before);
}

#[tokio::test]
async fn delete_comment_blank_ids_and_upstream_404() {
    let mcp = Mcp::start().await;
    let blank_key = mcp
        .call_err(
            "jira_delete_comment",
            json!({"issue_key": " ", "comment_id": "10042"}),
        )
        .await;
    assert_eq!(blank_key["code"], -32602);
    assert_eq!(blank_key["message"], "issue_key must not be empty");
    let blank_id = mcp
        .call_err(
            "jira_delete_comment",
            json!({"issue_key": "PROJ-123", "comment_id": " "}),
        )
        .await;
    assert_eq!(blank_id["code"], -32602);
    assert_eq!(blank_id["message"], "comment_id must not be empty");
    assert!(mcp.fake.requests().is_empty());

    mcp.fake.on(
        "DELETE",
        PROJ_COMMENT,
        404,
        json!({"errorMessages": ["Can not find a comment for the id: 10042."]}),
    );
    let missing = mcp
        .call_err(
            "jira_delete_comment",
            json!({"issue_key": "PROJ-123", "comment_id": "10042"}),
        )
        .await;
    assert_eq!(missing["code"], -32603);
    assert_eq!(
        missing["message"],
        r#"Jira returned 404 Not Found: {"errorMessages":["Can not find a comment for the id: 10042."]}"#
    );
}

// ---- jira_list_link_types / jira_link_issues / jira_list_issue_links / jira_delete_issue_link ----

/// The example link types: Blocks, Duplicate and Relates.
fn link_types() -> Value {
    json!({"issueLinkTypes": [
        {"id": "10000", "name": "Blocks", "inward": "is blocked by", "outward": "blocks", "self": "https://example.invalid/rest/api/3/issueLinkType/10000"},
        {"id": "10002", "name": "Duplicate", "inward": "is duplicated by", "outward": "duplicates", "self": "https://example.invalid/rest/api/3/issueLinkType/10002"},
        {"id": "10003", "name": "Relates", "inward": "relates to", "outward": "relates to", "self": "https://example.invalid/rest/api/3/issueLinkType/10003"}
    ]})
}

/// The example link types plus Depends, which shares the phrase "is blocked by" with Blocks.
fn link_types_with_depends() -> Value {
    let mut types = link_types();
    types["issueLinkTypes"]
        .as_array_mut()
        .expect("link types list")
        .push(json!({"id": "10050", "name": "Depends", "inward": "is blocked by", "outward": "depends on"}));
    types
}

/// The POST body that links PROJ-1 and PROJ-2 with the Blocks type, for the given type name.
fn link_body(type_name: &str, inward: &str, outward: &str) -> Value {
    json!({"type": {"name": type_name}, "inwardIssue": {"key": inward}, "outwardIssue": {"key": outward}})
}

#[tokio::test]
async fn list_link_types_slims_each_type() {
    let mcp = Mcp::start().await;
    mcp.fake.on("GET", LINK_TYPES, 200, link_types());
    let out = mcp.call("jira_list_link_types", json!({})).await;
    assert_eq!(
        out,
        json!({"link_types": [
            {"id": "10000", "name": "Blocks", "outward": "blocks", "inward": "is blocked by"},
            {"id": "10002", "name": "Duplicate", "outward": "duplicates", "inward": "is duplicated by"},
            {"id": "10003", "name": "Relates", "outward": "relates to", "inward": "relates to"}
        ]})
    );
    let req = mcp.fake.only_request();
    assert_eq!(req.method, "GET");
    assert_eq!(req.path, LINK_TYPES);

    let mcp = Mcp::start().await;
    mcp.fake.on("GET", LINK_TYPES, 200, json!({"oops": true}));
    let err = mcp.call_err("jira_list_link_types", json!({})).await;
    assert_eq!(err["code"], -32603);
    assert_eq!(
        err["message"],
        "Jira link types response had no issueLinkTypes list"
    );
}

#[tokio::test]
async fn link_issues_blocks_sends_first_issue_as_inward_issue() {
    let mcp = Mcp::start().await;
    mcp.fake.on("GET", LINK_TYPES, 200, link_types());
    mcp.fake.on_raw("POST", ISSUE_LINK, 201, "");
    let out = mcp
        .call(
            "jira_link_issues",
            json!({"issue_key": "PROJ-1", "relation": "blocks", "other_issue_key": "PROJ-2"}),
        )
        .await;
    assert_eq!(
        out,
        json!({"ok": true, "link_type": "Blocks", "statement": "PROJ-1 blocks PROJ-2"})
    );
    let reqs = mcp.fake.requests();
    assert_eq!(reqs.len(), 2);
    assert_eq!(reqs[0].method, "GET");
    assert_eq!(reqs[0].path, LINK_TYPES);
    assert_eq!(reqs[1].method, "POST");
    assert_eq!(reqs[1].path, ISSUE_LINK);
    assert_eq!(
        reqs[1].json(),
        json!({"type":{"name":"Blocks"},"inwardIssue":{"key":"PROJ-1"},"outwardIssue":{"key":"PROJ-2"}})
    );
}

#[tokio::test]
async fn link_issues_is_blocked_by_swaps_the_sides() {
    let mcp = Mcp::start().await;
    mcp.fake.on("GET", LINK_TYPES, 200, link_types());
    mcp.fake.on_raw("POST", ISSUE_LINK, 201, "");
    let out = mcp
        .call(
            "jira_link_issues",
            json!({"issue_key": "PROJ-1", "relation": "is blocked by", "other_issue_key": "PROJ-2"}),
        )
        .await;
    assert_eq!(
        out,
        json!({"ok": true, "link_type": "Blocks", "statement": "PROJ-1 is blocked by PROJ-2"})
    );
    let posts = requests_to(&mcp, ISSUE_LINK);
    assert_eq!(posts.len(), 1);
    assert_eq!(
        posts[0].json(),
        json!({"type":{"name":"Blocks"},"inwardIssue":{"key":"PROJ-2"},"outwardIssue":{"key":"PROJ-1"}})
    );
}

#[tokio::test]
async fn link_issues_duplicates_and_is_duplicated_by_map_both_ways() {
    let mcp = Mcp::start().await;
    mcp.fake.on("GET", LINK_TYPES, 200, link_types());
    mcp.fake.on_raw("POST", ISSUE_LINK, 201, "");
    let out = mcp
        .call(
            "jira_link_issues",
            json!({"issue_key": "PROJ-1", "relation": "duplicates", "other_issue_key": "PROJ-2"}),
        )
        .await;
    assert_eq!(
        out,
        json!({"ok": true, "link_type": "Duplicate", "statement": "PROJ-1 duplicates PROJ-2"})
    );
    let out = mcp
        .call(
            "jira_link_issues",
            json!({"issue_key": "PROJ-1", "relation": "is duplicated by", "other_issue_key": "PROJ-2"}),
        )
        .await;
    assert_eq!(
        out,
        json!({"ok": true, "link_type": "Duplicate", "statement": "PROJ-1 is duplicated by PROJ-2"})
    );
    let posts = requests_to(&mcp, ISSUE_LINK);
    assert_eq!(posts.len(), 2);
    assert_eq!(
        posts[0].json(),
        json!({"type":{"name":"Duplicate"},"inwardIssue":{"key":"PROJ-1"},"outwardIssue":{"key":"PROJ-2"}})
    );
    assert_eq!(
        posts[1].json(),
        json!({"type":{"name":"Duplicate"},"inwardIssue":{"key":"PROJ-2"},"outwardIssue":{"key":"PROJ-1"}})
    );
}

#[tokio::test]
async fn link_issues_relates_to_and_messy_case_resolve() {
    let mcp = Mcp::start().await;
    mcp.fake.on("GET", LINK_TYPES, 200, link_types());
    mcp.fake.on_raw("POST", ISSUE_LINK, 201, "");
    let out = mcp
        .call(
            "jira_link_issues",
            json!({"issue_key": "PROJ-1", "relation": "relates to", "other_issue_key": "PROJ-2"}),
        )
        .await;
    assert_eq!(
        out,
        json!({"ok": true, "link_type": "Relates", "statement": "PROJ-1 relates to PROJ-2"})
    );
    let out = mcp
        .call(
            "jira_link_issues",
            json!({"issue_key": "PROJ-1", "relation": "  Is   Blocked BY ", "other_issue_key": "PROJ-2"}),
        )
        .await;
    assert_eq!(
        out,
        json!({"ok": true, "link_type": "Blocks", "statement": "PROJ-1 is blocked by PROJ-2"})
    );
    let posts = requests_to(&mcp, ISSUE_LINK);
    assert_eq!(posts.len(), 2);
    assert_eq!(
        posts[0].json(),
        json!({"type":{"name":"Relates"},"inwardIssue":{"key":"PROJ-1"},"outwardIssue":{"key":"PROJ-2"}})
    );
    assert_eq!(
        posts[1].json(),
        json!({"type":{"name":"Blocks"},"inwardIssue":{"key":"PROJ-2"},"outwardIssue":{"key":"PROJ-1"}})
    );
}

#[tokio::test]
async fn link_issues_unknown_relation_lists_phrases_and_posts_nothing() {
    let mcp = Mcp::start().await;
    mcp.fake.on("GET", LINK_TYPES, 200, link_types());
    mcp.fake.on_raw("POST", ISSUE_LINK, 201, "");
    let err = mcp
        .call_err(
            "jira_link_issues",
            json!({"issue_key": "PROJ-1", "relation": "blokcs", "other_issue_key": "PROJ-2"}),
        )
        .await;
    assert_eq!(err["code"], -32602);
    assert_eq!(
        err["message"],
        r#"relation "blokcs" is not a relation on this Jira site; use one of: "blocks" / "is blocked by" (Blocks), "duplicates" / "is duplicated by" (Duplicate), "relates to" (Relates)"#
    );
    let reqs = mcp.fake.requests();
    assert_eq!(reqs.len(), 1);
    assert_eq!(reqs[0].method, "GET");
    assert_eq!(reqs[0].path, LINK_TYPES);

    let err = mcp
        .call_err(
            "jira_link_issues",
            json!({"issue_key": "PROJ-1", "relation": "Duplicate", "other_issue_key": "PROJ-2"}),
        )
        .await;
    assert_eq!(err["code"], -32602);
    assert_eq!(
        err["message"],
        r#"relation "Duplicate" is not a relation on this Jira site; use one of: "blocks" / "is blocked by" (Blocks), "duplicates" / "is duplicated by" (Duplicate), "relates to" (Relates)"#
    );
    assert!(requests_to(&mcp, ISSUE_LINK).is_empty());
}

#[tokio::test]
async fn link_issues_ambiguous_relation_needs_link_type() {
    let mcp = Mcp::start().await;
    mcp.fake
        .on("GET", LINK_TYPES, 200, link_types_with_depends());
    mcp.fake.on_raw("POST", ISSUE_LINK, 201, "");
    let err = mcp
        .call_err(
            "jira_link_issues",
            json!({"issue_key": "PROJ-1", "relation": "is blocked by", "other_issue_key": "PROJ-2"}),
        )
        .await;
    assert_eq!(err["code"], -32602);
    assert_eq!(
        err["message"],
        r#"relation "is blocked by" is ambiguous on this Jira site: it belongs to link types Blocks, Depends; pass link_type to choose one"#
    );
    assert!(requests_to(&mcp, ISSUE_LINK).is_empty());

    let out = mcp
        .call(
            "jira_link_issues",
            json!({"issue_key": "PROJ-1", "relation": "is blocked by", "other_issue_key": "PROJ-2", "link_type": "Depends"}),
        )
        .await;
    assert_eq!(
        out,
        json!({"ok": true, "link_type": "Depends", "statement": "PROJ-1 is blocked by PROJ-2"})
    );
    let posts = requests_to(&mcp, ISSUE_LINK);
    assert_eq!(posts.len(), 1);
    assert_eq!(posts[0].json(), link_body("Depends", "PROJ-2", "PROJ-1"));

    let err = mcp
        .call_err(
            "jira_link_issues",
            json!({"issue_key": "PROJ-1", "relation": "is blocked by", "other_issue_key": "PROJ-2", "link_type": "Nope"}),
        )
        .await;
    assert_eq!(err["code"], -32602);
    assert_eq!(
        err["message"],
        r#"link_type "Nope" is not a link type on this Jira site; available: Blocks, Duplicate, Relates, Depends"#
    );
    assert_eq!(requests_to(&mcp, ISSUE_LINK).len(), 1);
}

#[tokio::test]
async fn link_issues_invalid_input_fails_before_any_request() {
    let mcp = Mcp::start().await;
    let cases = [
        (
            json!({"issue_key": " ", "relation": "blocks", "other_issue_key": "PROJ-2"}),
            "issue_key must not be empty",
        ),
        (
            json!({"issue_key": "PROJ-1", "relation": "  ", "other_issue_key": "PROJ-2"}),
            "relation must not be empty",
        ),
        (
            json!({"issue_key": "PROJ-1", "relation": "blocks", "other_issue_key": " "}),
            "other_issue_key must not be empty",
        ),
        (
            json!({"issue_key": "PROJ-1", "relation": "blocks", "other_issue_key": " proj-1 "}),
            "issue_key and other_issue_key are the same issue (PROJ-1); a link needs two issues",
        ),
    ];
    for (args, message) in cases {
        let err = mcp.call_err("jira_link_issues", args).await;
        assert_eq!(err["code"], -32602);
        assert_eq!(err["message"], message);
    }
    assert!(mcp.fake.requests().is_empty());
}

#[tokio::test]
async fn link_issues_surfaces_jira_404_from_the_post() {
    let mcp = Mcp::start().await;
    mcp.fake.on("GET", LINK_TYPES, 200, link_types());
    mcp.fake.on(
        "POST",
        ISSUE_LINK,
        404,
        json!({"errorMessages": ["Issue Does Not Exist"]}),
    );
    let err = mcp
        .call_err(
            "jira_link_issues",
            json!({"issue_key": "PROJ-1", "relation": "blocks", "other_issue_key": "PROJ-2"}),
        )
        .await;
    assert_eq!(err["code"], -32603);
    assert_eq!(
        err["message"],
        r#"Jira returned 404 Not Found: {"errorMessages":["Issue Does Not Exist"]}"#
    );
}

#[tokio::test]
async fn list_issue_links_states_each_link_from_this_issue() {
    let mcp = Mcp::start().await;
    mcp.fake.on(
        "GET",
        ISSUE,
        200,
        json!({"key": "PROJ-1", "fields": {"issuelinks": [
            {"id": "20001", "type": {"id": "10000", "name": "Blocks", "inward": "is blocked by", "outward": "blocks"},
             "outwardIssue": {"id": "1", "key": "PROJ-2", "fields": {"summary": "Ship the importer", "status": {"name": "To Do"}}}},
            {"id": "20002", "type": {"id": "10000", "name": "Blocks", "inward": "is blocked by", "outward": "blocks"},
             "inwardIssue": {"id": "2", "key": "PROJ-3", "fields": {"summary": "Design the schema", "status": {"name": "Done"}}}}
        ]}}),
    );
    let out = mcp
        .call("jira_list_issue_links", json!({"issue_key": "PROJ-1"}))
        .await;
    assert_eq!(
        out,
        json!({"issue_key": "PROJ-1", "total": 2, "links": [
            {"link_id": "20001", "link_type": "Blocks", "relation": "blocks",
             "other_issue": {"key": "PROJ-2", "summary": "Ship the importer", "status": "To Do"},
             "statement": "PROJ-1 blocks PROJ-2"},
            {"link_id": "20002", "link_type": "Blocks", "relation": "is blocked by",
             "other_issue": {"key": "PROJ-3", "summary": "Design the schema", "status": "Done"},
             "statement": "PROJ-1 is blocked by PROJ-3"}
        ]})
    );
    let req = mcp.fake.only_request();
    assert_eq!(req.method, "GET");
    assert_eq!(req.path, ISSUE);
    assert_eq!(req.query_pairs(), q(&[("fields", "issuelinks")]));

    let mcp = Mcp::start().await;
    mcp.fake
        .on("GET", ISSUE, 200, json!({"key": "PROJ-1", "fields": {}}));
    let out = mcp
        .call("jira_list_issue_links", json!({"issue_key": "PROJ-1"}))
        .await;
    assert_eq!(out, json!({"issue_key": "PROJ-1", "total": 0, "links": []}));

    let err = mcp
        .call_err("jira_list_issue_links", json!({"issue_key": " "}))
        .await;
    assert_eq!(err["code"], -32602);
    assert_eq!(err["message"], "issue_key must not be empty");
}

#[tokio::test]
async fn link_issues_with_no_usable_link_types_is_upstream_error() {
    let mcp = Mcp::start().await;
    mcp.fake
        .on("GET", LINK_TYPES, 200, json!({"issueLinkTypes": []}));
    mcp.fake.on_raw("POST", ISSUE_LINK, 201, "");
    let err = mcp
        .call_err(
            "jira_link_issues",
            json!({"issue_key": "PROJ-1", "relation": "blocks", "other_issue_key": "PROJ-2"}),
        )
        .await;
    assert_eq!(err["code"], -32603);
    assert_eq!(err["message"], "Jira returned no usable issue link types");
    let reqs = mcp.fake.requests();
    assert_eq!(reqs.len(), 1);
    assert_eq!(reqs[0].method, "GET");
    assert_eq!(reqs[0].path, LINK_TYPES);
}

#[tokio::test]
async fn list_issue_links_uses_the_key_jira_returns() {
    let mcp = Mcp::start().await;
    mcp.fake.on(
        "GET",
        "/rest/api/3/issue/proj-1",
        200,
        json!({"key": "PROJ-1", "fields": {"issuelinks": [
            {"id": "20001", "type": {"id": "10000", "name": "Blocks", "inward": "is blocked by", "outward": "blocks"},
             "outwardIssue": {"id": "1", "key": "PROJ-2", "fields": {"summary": "Ship the importer", "status": {"name": "To Do"}}}}
        ]}}),
    );
    let out = mcp
        .call("jira_list_issue_links", json!({"issue_key": "proj-1"}))
        .await;
    assert_eq!(
        out,
        json!({"issue_key": "PROJ-1", "total": 1, "links": [
            {"link_id": "20001", "link_type": "Blocks", "relation": "blocks",
             "other_issue": {"key": "PROJ-2", "summary": "Ship the importer", "status": "To Do"},
             "statement": "PROJ-1 blocks PROJ-2"}
        ]})
    );
    assert_eq!(mcp.fake.only_request().path, "/rest/api/3/issue/proj-1");
}

#[tokio::test]
async fn link_issues_trims_padded_keys() {
    let mcp = Mcp::start().await;
    mcp.fake.on("GET", LINK_TYPES, 200, link_types());
    mcp.fake.on_raw("POST", ISSUE_LINK, 201, "");
    let out = mcp
        .call(
            "jira_link_issues",
            json!({"issue_key": "  PROJ-1 ", "relation": "blocks", "other_issue_key": " PROJ-2  "}),
        )
        .await;
    assert_eq!(
        out,
        json!({"ok": true, "link_type": "Blocks", "statement": "PROJ-1 blocks PROJ-2"})
    );
    let posts = requests_to(&mcp, ISSUE_LINK);
    assert_eq!(posts.len(), 1);
    assert_eq!(
        posts[0].json(),
        json!({"type":{"name":"Blocks"},"inwardIssue":{"key":"PROJ-1"},"outwardIssue":{"key":"PROJ-2"}})
    );
}

#[tokio::test]
async fn delete_issue_link_deletes_by_id() {
    let mcp = Mcp::start().await;
    mcp.fake
        .on_raw("DELETE", "/rest/api/3/issueLink/20001", 204, "");
    let out = mcp
        .call("jira_delete_issue_link", json!({"link_id": "20001"}))
        .await;
    assert_eq!(out, json!({"ok": true}));
    let req = mcp.fake.only_request();
    assert_eq!(req.method, "DELETE");
    assert_eq!(req.path, "/rest/api/3/issueLink/20001");
    assert_eq!(req.query, None);

    let mcp = Mcp::start().await;
    let err = mcp
        .call_err("jira_delete_issue_link", json!({"link_id": "  "}))
        .await;
    assert_eq!(err["code"], -32602);
    assert_eq!(err["message"], "link_id must not be empty");
    assert!(mcp.fake.requests().is_empty());

    let mcp = Mcp::start().await;
    let err = mcp
        .call_err("jira_delete_issue_link", json!({"link_id": "20001/../x"}))
        .await;
    assert_eq!(err["code"], -32602);
    assert_eq!(
        err["message"],
        r#"link_id must be a numeric id, got "20001/../x""#
    );
    assert!(mcp.fake.requests().is_empty());
}

// ---- dot segments, unknown arguments and scoped relation errors ----

#[tokio::test]
async fn every_jira_path_argument_rejects_dot_segments_before_any_request() {
    let mcp = Mcp::start().await;
    let mut cases: Vec<(&str, Value, String)> = Vec::new();
    for dot in [".", ".."] {
        let key_message = r#"issue_key must not be "." or "..""#.to_string();
        let id_message = format!("comment_id must be a numeric id, got {dot:?}");
        cases.push((
            "jira_get_issue",
            json!({"issue_key": dot}),
            key_message.clone(),
        ));
        cases.push((
            "jira_add_comment",
            json!({"issue_key": dot, "comment": "x"}),
            key_message.clone(),
        ));
        cases.push((
            "jira_update_description",
            json!({"issue_key": dot, "description": "x"}),
            key_message.clone(),
        ));
        cases.push((
            "jira_update_summary",
            json!({"issue_key": dot, "summary": "x"}),
            key_message.clone(),
        ));
        cases.push((
            "jira_list_attachments",
            json!({"issue_key": dot}),
            key_message.clone(),
        ));
        cases.push((
            "jira_add_attachment",
            json!({"issue_key": dot, "filename": "a.txt", "file_base64": "eA=="}),
            key_message.clone(),
        ));
        cases.push((
            "jira_get_attachment_upload_url",
            json!({"issue_key": dot, "filename": "a.txt"}),
            key_message.clone(),
        ));
        cases.push((
            "jira_delete_attachment",
            json!({"attachment_id": dot}),
            format!("attachment_id must be a numeric id, got {dot:?}"),
        ));
        cases.push((
            "jira_get_transitions",
            json!({"issue_key": dot}),
            key_message.clone(),
        ));
        cases.push((
            "jira_get_issue_history",
            json!({"issue_key": dot, "max_results": 10, "start_at": 0}),
            key_message.clone(),
        ));
        cases.push((
            "jira_set_assignee",
            json!({"issue_key": dot, "account_id": "5b10a2844c20165700ede21g"}),
            key_message.clone(),
        ));
        cases.push((
            "jira_transition_issue",
            json!({"issue_key": dot, "transition_id": "11"}),
            key_message.clone(),
        ));
        cases.push((
            "jira_update_fields",
            json!({"issue_key": dot, "add_labels": ["x"]}),
            key_message.clone(),
        ));
        cases.push((
            "jira_list_project_versions",
            json!({"project_key": dot}),
            r#"project_key must not be "." or "..""#.to_string(),
        ));
        cases.push((
            "jira_list_issue_links",
            json!({"issue_key": dot}),
            key_message.clone(),
        ));
        cases.push((
            "jira_update_comment",
            json!({"issue_key": dot, "comment_id": "10042", "comment": "x"}),
            key_message.clone(),
        ));
        cases.push((
            "jira_update_comment",
            json!({"issue_key": "PROJ-123", "comment_id": dot, "comment": "x"}),
            id_message.clone(),
        ));
        cases.push((
            "jira_delete_comment",
            json!({"issue_key": dot, "comment_id": "10042"}),
            key_message,
        ));
        cases.push((
            "jira_delete_comment",
            json!({"issue_key": "PROJ-123", "comment_id": dot}),
            id_message,
        ));
        cases.push((
            "jira_delete_issue_link",
            json!({"link_id": dot}),
            format!("link_id must be a numeric id, got {dot:?}"),
        ));
    }
    for (tool, args, message) in cases {
        let err = mcp.call_err(tool, args).await;
        assert_eq!(err["code"], -32602, "{tool}");
        assert_eq!(err["message"], message.as_str(), "{tool}");
    }
    assert!(mcp.fake.requests().is_empty());
}

#[tokio::test]
async fn write_tools_refuse_unknown_and_malformed_arguments() {
    let mcp = Mcp::start().await;
    let cases = [
        (
            "jira_update_fields",
            json!({"issue_key": "PROJ-123", "add_labels": ["x"], "labels": ["y"]}),
            "unknown field `labels`",
        ),
        (
            "jira_update_comment",
            json!({"issue_key": "PROJ-123", "comment_id": "10042", "comment": "x", "visibility": "public"}),
            "unknown field `visibility`",
        ),
        (
            "jira_link_issues",
            json!({"issue_key": "PROJ-1", "relation": "blocks", "other_issue_key": "PROJ-2", "direction": "outward"}),
            "unknown field `direction`",
        ),
        (
            "jira_delete_issue_link",
            json!({"link_id": "20001", "force": true}),
            "unknown field `force`",
        ),
        (
            "jira_update_fields",
            json!({"issue_key": "PROJ-123", "add_labels": "x"}),
            "invalid type",
        ),
        (
            "jira_delete_comment",
            json!({"issue_key": "PROJ-123"}),
            "missing field `comment_id`",
        ),
    ];
    for (tool, args, detail) in cases {
        let reply = mcp.call_err(tool, args).await;
        assert_eq!(reply["isError"], true, "{tool}");
        let text = reply["content"][0]["text"].as_str().unwrap_or_default();
        assert!(
            text.starts_with("failed to deserialize parameters:") && text.contains(detail),
            "{tool}: {text:?}"
        );
    }
    assert!(mcp.fake.requests().is_empty());
}

#[tokio::test]
async fn link_issues_wrong_phrase_for_link_type_lists_that_types_phrases() {
    let mcp = Mcp::start().await;
    mcp.fake.on("GET", LINK_TYPES, 200, link_types());
    mcp.fake.on_raw("POST", ISSUE_LINK, 201, "");
    let err = mcp
        .call_err(
            "jira_link_issues",
            json!({"issue_key": "PROJ-1", "relation": "duplicates", "other_issue_key": "PROJ-2", "link_type": "blocks"}),
        )
        .await;
    assert_eq!(err["code"], -32602);
    assert_eq!(
        err["message"],
        r#"relation "duplicates" is not a relation of link type Blocks on this Jira site; use one of: "blocks" / "is blocked by" (Blocks)"#
    );
    let reqs = mcp.fake.requests();
    assert_eq!(reqs.len(), 1);
    assert_eq!(reqs[0].method, "GET");
}

// ---- jira_get_transitions ----

#[tokio::test]
async fn get_transitions_slims_targets_and_encodes_slash_in_key() {
    let mcp = Mcp::start().await;
    mcp.fake.on(
        "GET",
        "/rest/api/3/issue/PROJ%2F1/transitions",
        200,
        json!({"transitions": [
            {
                "id": "21",
                "name": "Start progress",
                "to": {
                    "self": "https://example.invalid/rest/api/3/status/3",
                    "id": "3",
                    "name": "In Progress",
                    "statusCategory": {"key": "indeterminate", "name": "In Progress", "colorName": "yellow"}
                },
                "hasScreen": false,
                "isAvailable": true,
                "fields": {}
            },
            {"id": "31", "name": "Done", "hasScreen": true}
        ]}),
    );

    let out = mcp
        .call("jira_get_transitions", json!({"issue_key": "PROJ/1"}))
        .await;
    assert_eq!(
        out,
        json!({"key": "PROJ/1", "transitions": [
            {
                "id": "21",
                "name": "Start progress",
                "to": {"name": "In Progress", "id": "3", "statusCategory": {"key": "indeterminate", "name": "In Progress"}}
            },
            {"id": "31", "name": "Done", "to": null}
        ]})
    );
    assert_eq!(mcp.fake.only_request().method, "GET");
}

// ---- jira_get_issue_history ----

fn history_entry(id: &str, items: Value) -> Value {
    json!({
        "id": id,
        "author": author_raw(),
        "created": "2026-11-05T12:00:00.000+0000",
        "items": items
    })
}

#[tokio::test]
async fn issue_history_field_filter_is_case_insensitive() {
    let mcp = Mcp::start().await;
    mcp.fake.on(
        "GET",
        "/rest/api/3/issue/PROJ-1/changelog",
        200,
        json!({"startAt": 0, "maxResults": 100, "total": 2, "isLast": true, "values": [
            history_entry("2001", json!([
                {"field": "status", "fieldtype": "jira", "from": "10000", "fromString": "To Do", "to": "3", "toString": "In Progress"}
            ])),
            history_entry("2002", json!([
                {"field": "assignee", "fieldtype": "jira", "from": null, "fromString": null, "to": "acc-1", "toString": "Test User"}
            ]))
        ]}),
    );

    let out = mcp
        .call(
            "jira_get_issue_history",
            json!({"issue_key": "PROJ-1", "field": " Status "}),
        )
        .await;
    assert_eq!(
        out,
        json!({
            "key": "PROJ-1",
            "field": "status",
            "total_changes": 2,
            "returned": 1,
            "next_start_at": null,
            "history": [{
                "id": "2001",
                "author": {"displayName": "Test User", "emailAddress": "test.user@example.invalid"},
                "created": "2026-11-05T12:00:00.000+0000",
                "items": [{"field": "status", "from": "To Do", "to": "In Progress"}]
            }]
        })
    );
    let req = mcp.fake.only_request();
    assert_eq!(
        req.query_pairs(),
        q(&[("startAt", "0"), ("maxResults", "100")])
    );
}

#[tokio::test]
async fn issue_history_max_results_sets_resume_cursor() {
    let mcp = Mcp::start().await;
    mcp.fake.on(
        "GET",
        "/rest/api/3/issue/PROJ-1/changelog",
        200,
        json!({"total": 2, "isLast": false, "values": [
            history_entry("2001", json!([{"field": "status", "fromString": "To Do", "toString": "Done"}])),
            history_entry("2002", json!([{"field": "status", "fromString": "Done", "toString": "To Do"}]))
        ]}),
    );

    let out = mcp
        .call(
            "jira_get_issue_history",
            json!({"issue_key": "PROJ-1", "max_results": 1, "start_at": 5}),
        )
        .await;
    assert_eq!(out["returned"], 1);
    assert_eq!(out["history"][0]["id"], "2001");
    assert!(out["field"].is_null());
    // One raw entry was consumed, so the next page starts at 5 + 1.
    assert_eq!(out["next_start_at"], 6);
    assert_eq!(
        mcp.fake.only_request().query_pairs(),
        q(&[("startAt", "5"), ("maxResults", "100")])
    );
}

#[tokio::test]
async fn issue_history_resumes_from_consumed_entries_across_pages() {
    let (site, script) = scripted_jira(vec![
        reply(200, json!({"total": 3, "isLast": false, "values": [
            history_entry("2001", json!([{"field": "assignee", "fromString": null, "toString": "Test User"}])),
            history_entry("2002", json!([{"field": "status", "fromString": "To Do", "toString": "In Progress"}]))
        ]})),
        reply(200, json!({"total": 3, "isLast": true, "values": [
            history_entry("2003", json!([{"field": "status", "fromString": "In Progress", "toString": "Done"}]))
        ]})),
    ])
    .await;
    let mcp = Mcp::start().await;

    let resp = call_on_site(
        &mcp,
        &site,
        "jira_get_issue_history",
        json!({"issue_key": "PROJ-1", "field": "status", "max_results": 5}),
    )
    .await;
    let out = result_json(&resp);
    assert_eq!(out["total_changes"], 3);
    assert_eq!(out["returned"], 2);
    assert_eq!(out["history"][0]["id"], "2002");
    assert_eq!(out["history"][1]["id"], "2003");
    assert!(out["next_start_at"].is_null());

    let seen = seen_requests(&script);
    assert_eq!(seen.len(), 2);
    assert_eq!(
        seen[0].query_pairs(),
        q(&[("startAt", "0"), ("maxResults", "100")])
    );
    // Page two resumes after both raw entries of page one, the filtered-out one included.
    assert_eq!(
        seen[1].query_pairs(),
        q(&[("startAt", "2"), ("maxResults", "100")])
    );
}

// ---- jira_transition_issue ----

#[tokio::test]
async fn transition_issue_posts_trimmed_id_and_returns_ok() {
    let mcp = Mcp::start().await;
    mcp.fake
        .on_raw("POST", "/rest/api/3/issue/PROJ-1/transitions", 204, "");

    let out = mcp
        .call(
            "jira_transition_issue",
            json!({"issue_key": "PROJ-1", "transition_id": " 31 "}),
        )
        .await;
    assert_eq!(out, json!({"ok": true}));
    let req = mcp.fake.only_request();
    assert_eq!(req.method, "POST");
    assert_eq!(req.json(), json!({"transition": {"id": "31"}}));
}

#[tokio::test]
async fn transition_issue_blank_id_fails_before_request() {
    let mcp = Mcp::start().await;
    let err = mcp
        .call_err(
            "jira_transition_issue",
            json!({"issue_key": "PROJ-1", "transition_id": "  "}),
        )
        .await;
    assert_eq!(err["code"], -32602);
    assert_eq!(err["message"], "transition_id must not be empty");
    assert!(mcp.fake.requests().is_empty());
}

// ---- jira_set_assignee ----

#[tokio::test]
async fn set_assignee_sends_account_id_or_null_to_unassign() {
    let mcp = Mcp::start().await;
    mcp.fake
        .on_raw("PUT", "/rest/api/3/issue/PROJ-1/assignee", 204, "");

    let out = mcp
        .call(
            "jira_set_assignee",
            json!({"issue_key": "PROJ-1", "account_id": "acc-1"}),
        )
        .await;
    assert_eq!(out, json!({"ok": true}));

    mcp.call(
        "jira_set_assignee",
        json!({"issue_key": "PROJ-1", "account_id": "-1"}),
    )
    .await;
    mcp.call("jira_set_assignee", json!({"issue_key": "PROJ-1"}))
        .await;
    mcp.call(
        "jira_set_assignee",
        json!({"issue_key": "PROJ-1", "account_id": "  "}),
    )
    .await;

    let bodies: Vec<Value> = mcp.fake.requests().iter().map(Recorded::json).collect();
    assert_eq!(
        bodies,
        vec![
            json!({"accountId": "acc-1"}),
            json!({"accountId": "-1"}),
            json!({"accountId": null}),
            json!({"accountId": null}),
        ]
    );
}

// ---- jira_list_boards ----

#[tokio::test]
async fn list_boards_passes_filters_and_slims_values() {
    let mcp = Mcp::start().await;
    mcp.fake.on(
        "GET",
        "/rest/agile/1.0/board",
        200,
        json!({"maxResults": 5, "startAt": 10, "total": 12, "isLast": false, "values": [
            {
                "id": 7,
                "name": "PROJ board",
                "type": "scrum",
                "self": "https://example.invalid/rest/agile/1.0/board/7",
                "location": {"projectKey": "PROJ", "displayName": "PROJ"}
            }
        ]}),
    );

    let out = mcp
        .call(
            "jira_list_boards",
            json!({"project_key": "PROJ", "max_results": 5, "start_at": 10}),
        )
        .await;
    assert_eq!(
        out,
        json!({"boards": [{"id": 7, "name": "PROJ board", "type": "scrum"}], "isLast": false, "total": 12})
    );
    assert_eq!(
        mcp.fake.only_request().query_pairs(),
        q(&[
            ("maxResults", "5"),
            ("startAt", "10"),
            ("projectKeyOrId", "PROJ")
        ])
    );
}

#[tokio::test]
async fn list_boards_max_bounds_pass_and_out_of_range_is_rejected() {
    let mcp = Mcp::start().await;
    mcp.fake
        .on("GET", "/rest/agile/1.0/board", 200, json!({"values": []}));

    let defaults = mcp
        .call("jira_list_boards", json!({"project_key": "   "}))
        .await;
    assert_eq!(
        defaults,
        json!({"boards": [], "isLast": null, "total": null})
    );
    mcp.call("jira_list_boards", json!({"max_results": 50}))
        .await;
    mcp.call("jira_list_boards", json!({"max_results": 1}))
        .await;

    for bad in [0, 51] {
        let err = mcp
            .call_err("jira_list_boards", json!({"max_results": bad}))
            .await;
        assert_eq!(err["code"], -32602);
        assert_eq!(
            err["message"],
            format!("max_results must be between 1 and 50, got {bad}")
        );
    }

    let seen = mcp.fake.requests();
    assert_eq!(seen.len(), 3);
    assert_eq!(
        seen[0].query_pairs(),
        q(&[("maxResults", "50"), ("startAt", "0")])
    );
    assert_eq!(
        seen[1].query_pairs(),
        q(&[("maxResults", "50"), ("startAt", "0")])
    );
    assert_eq!(
        seen[2].query_pairs(),
        q(&[("maxResults", "1"), ("startAt", "0")])
    );
}

// ---- jira_board_issues ----

#[tokio::test]
async fn board_issues_board_scope_subtracts_backlog_and_applies_done_filter() {
    let mcp = Mcp::start().await;
    mcp.fake.on(
        "GET",
        "/rest/software/1.0/board/7/issue",
        200,
        json!({"isLast": true, "issues": [raw_issue("PROJ-1", "On board"), raw_issue("PROJ-2", "Also in backlog")]}),
    );
    mcp.fake.on(
        "GET",
        "/rest/software/1.0/board/7/backlog",
        200,
        json!({"isLast": true, "issues": [raw_issue("PROJ-2", "Also in backlog")]}),
    );

    let out = mcp.call("jira_board_issues", json!({"board_id": 7})).await;
    assert_eq!(
        out,
        json!({
            "scope": "board",
            "board_id": 7,
            "total": 1,
            "issues": [slim_issue("PROJ-1", "On board")],
            "truncated": false
        })
    );
    let board = requests_to(&mcp, "/rest/software/1.0/board/7/issue");
    let backlog = requests_to(&mcp, "/rest/software/1.0/board/7/backlog");
    assert_eq!(board.len(), 1);
    assert_eq!(backlog.len(), 1);
    assert_eq!(
        board[0].query_pairs(),
        q(&[
            ("maxResults", "100"),
            ("fields", "key,summary,status,issuetype,assignee,updated"),
            ("jql", "statusCategory != Done"),
        ])
    );
    assert_eq!(backlog[0].query_pairs(), board[0].query_pairs());
    for request in mcp.fake.requests() {
        assert!(!request.path.contains("/rest/agile/1.0/board/7/issue"));
        assert!(!request.path.contains("/rest/agile/1.0/board/7/backlog"));
    }
}

#[tokio::test]
async fn board_issues_all_scope_with_include_done_keeps_caller_jql() {
    let mcp = Mcp::start().await;
    mcp.fake.on(
        "GET",
        "/rest/software/1.0/board/7/issue",
        200,
        json!({"isLast": true, "issues": [raw_issue("PROJ-1", "Done work")]}),
    );

    let out = mcp
        .call(
            "jira_board_issues",
            json!({"board_id": 7, "scope": "all", "include_done": true, "jql": "project = PROJ ORDER BY updated DESC"}),
        )
        .await;
    assert_eq!(out["scope"], "all");
    assert_eq!(out["issues"], json!([slim_issue("PROJ-1", "Done work")]));
    let req = mcp.fake.only_request();
    assert_eq!(req.path, "/rest/software/1.0/board/7/issue");
    assert_eq!(
        req.query_pairs().last(),
        Some(&(
            "jql".to_string(),
            "project = PROJ ORDER BY updated DESC".to_string()
        ))
    );
}

#[tokio::test]
async fn board_issues_backlog_scope_puts_done_filter_before_order_by() {
    let mcp = Mcp::start().await;
    mcp.fake.on(
        "GET",
        "/rest/software/1.0/board/7/backlog",
        200,
        json!({"isLast": true, "issues": []}),
    );

    let out = mcp
        .call(
            "jira_board_issues",
            json!({"board_id": 7, "scope": "backlog", "jql": "project = PROJ ORDER BY updated DESC"}),
        )
        .await;
    assert_eq!(
        out,
        json!({"scope": "backlog", "board_id": 7, "total": 0, "issues": [], "truncated": false})
    );
    assert_eq!(
        mcp.fake.only_request().query_pairs().last(),
        Some(&(
            "jql".to_string(),
            "(project = PROJ) AND statusCategory != Done ORDER BY updated DESC".to_string()
        ))
    );
}

#[tokio::test]
async fn board_issues_paging_applies_to_final_list_and_rejects_bad_max() {
    let mcp = Mcp::start().await;
    mcp.fake.on(
        "GET",
        "/rest/software/1.0/board/7/issue",
        200,
        json!({"isLast": true, "issues": [
            raw_issue("PROJ-1", "First"),
            raw_issue("PROJ-2", "Second"),
            raw_issue("PROJ-3", "Third")
        ]}),
    );

    let page = mcp
        .call(
            "jira_board_issues",
            json!({"board_id": 7, "scope": "all", "start_at": 1, "max_results": 1}),
        )
        .await;
    assert_eq!(page["total"], 3);
    assert_eq!(page["issues"], json!([slim_issue("PROJ-2", "Second")]));

    for bad in [0, 101] {
        let err = mcp
            .call_err(
                "jira_board_issues",
                json!({"board_id": 7, "scope": "all", "max_results": bad}),
            )
            .await;
        assert_eq!(err["code"], -32602);
        assert_eq!(
            err["message"],
            format!("max_results must be between 1 and 100, got {bad}")
        );
    }
    assert_eq!(mcp.fake.requests().len(), 1);
}

#[tokio::test]
async fn board_issues_invalid_scope_is_rejected_before_request() {
    let mcp = Mcp::start().await;
    let err = mcp
        .call_err(
            "jira_board_issues",
            json!({"board_id": 7, "scope": "sprint"}),
        )
        .await;
    assert_eq!(err["code"], -32602);
    assert_eq!(
        err["message"],
        "Invalid scope 'sprint'. Must be one of: \"board\", \"backlog\", \"all\"."
    );
    assert!(mcp.fake.requests().is_empty());
}

#[tokio::test]
async fn board_issues_follows_next_page_token_until_is_last() {
    let mcp = Mcp::start().await;
    mcp.fake.on_sequence(
        "GET",
        "/rest/software/1.0/board/7/issue",
        vec![
            Answer::json(
                200,
                json!({"isLast": false, "nextPageToken": "a+b/c=", "issues": [raw_issue("PROJ-1", "First")]}),
            ),
            Answer::json(
                200,
                json!({"isLast": true, "issues": [raw_issue("PROJ-2", "Second")]}),
            ),
        ],
    );

    let out = mcp
        .call("jira_board_issues", json!({"board_id": 7, "scope": "all"}))
        .await;
    assert_eq!(
        out["issues"],
        json!([
            slim_issue("PROJ-1", "First"),
            slim_issue("PROJ-2", "Second")
        ])
    );
    assert_eq!(out["truncated"], false);

    let requests = mcp.fake.requests();
    assert_eq!(requests.len(), 2);
    assert!(
        !requests[0]
            .query_pairs()
            .iter()
            .any(|(k, _)| k == "nextPageToken")
    );
    let second = requests[1].query.as_deref().unwrap_or_default();
    assert!(
        second.contains("nextPageToken=a%2Bb%2Fc%3D"),
        "second page query was {second}"
    );
    assert_eq!(
        requests[1].query_pairs().last(),
        Some(&("nextPageToken".to_string(), "a+b/c=".to_string()))
    );
    for request in &requests {
        assert!(!request.query_pairs().iter().any(|(k, _)| k == "startAt"));
    }
}

#[tokio::test]
async fn board_issues_stops_when_token_missing() {
    let mcp = Mcp::start().await;
    mcp.fake.on(
        "GET",
        "/rest/software/1.0/board/7/issue",
        200,
        json!({"isLast": false, "issues": [raw_issue("PROJ-1", "One")]}),
    );

    let out = mcp
        .call("jira_board_issues", json!({"board_id": 7, "scope": "all"}))
        .await;
    assert_eq!(out["issues"], json!([slim_issue("PROJ-1", "One")]));
    assert_eq!(out["truncated"], false);
    assert_eq!(
        requests_to(&mcp, "/rest/software/1.0/board/7/issue").len(),
        1
    );
}

#[tokio::test]
async fn board_issues_reports_truncation_after_fifty_pages() {
    let mcp = Mcp::start().await;
    // Every page is full and has a next token, so the 50-page cap cuts it off.
    mcp.fake.on(
        "GET",
        "/rest/software/1.0/board/7/issue",
        200,
        json!({"isLast": false, "nextPageToken": "more", "issues": [raw_issue("PROJ-9", "Looping")]}),
    );

    let out = mcp
        .call("jira_board_issues", json!({"board_id": 7, "scope": "all"}))
        .await;
    assert_eq!(out["truncated"], true);
    assert_eq!(out["total"], 50);
    assert_eq!(mcp.fake.requests().len(), 50);
}

#[tokio::test]
async fn board_issues_board_scope_truncation_is_an_error() {
    let mcp = Mcp::start().await;
    mcp.fake.on(
        "GET",
        "/rest/software/1.0/board/7/issue",
        200,
        json!({"isLast": false, "nextPageToken": "more", "issues": [raw_issue("PROJ-9", "Looping")]}),
    );
    mcp.fake.on(
        "GET",
        "/rest/software/1.0/board/7/backlog",
        200,
        json!({"isLast": true, "issues": []}),
    );

    let err = mcp
        .call_err("jira_board_issues", json!({"board_id": 7}))
        .await;
    assert_eq!(err["code"], -32603);
    assert_eq!(
        err["message"],
        "board 7 scope=\"board\" set difference is unreliable: board or backlog fetch was truncated by the MAX_PAGES cap"
    );
}

// ---- jira_move_to_board / jira_move_to_backlog ----

#[tokio::test]
async fn move_to_board_posts_keys_and_accepts_fifty() {
    let mcp = Mcp::start().await;
    mcp.fake
        .on_raw("POST", "/rest/agile/1.0/board/7/issue", 204, "");
    let keys: Vec<String> = (1..=50).map(|n| format!("PROJ-{n}")).collect();

    let out = mcp
        .call(
            "jira_move_to_board",
            json!({"board_id": 7, "issue_keys": keys}),
        )
        .await;
    assert_eq!(
        out,
        json!({"moved_to": "board", "board_id": 7, "issue_keys": keys})
    );
    let req = mcp.fake.only_request();
    assert_eq!(req.method, "POST");
    assert_eq!(req.json(), json!({"issues": keys}));
}

#[tokio::test]
async fn move_to_board_rejects_empty_and_too_many_keys_before_request() {
    let mcp = Mcp::start().await;
    let empty = mcp
        .call_err(
            "jira_move_to_board",
            json!({"board_id": 7, "issue_keys": []}),
        )
        .await;
    assert_eq!(empty["code"], -32602);
    assert_eq!(empty["message"], "issue_keys must not be empty");

    let too_many: Vec<String> = (1..=51).map(|n| format!("PROJ-{n}")).collect();
    let over = mcp
        .call_err(
            "jira_move_to_board",
            json!({"board_id": 7, "issue_keys": too_many}),
        )
        .await;
    assert_eq!(over["code"], -32602);
    assert_eq!(
        over["message"],
        "issue_keys has 51 entries; Jira caps this endpoint at 50 per call"
    );
    assert!(mcp.fake.requests().is_empty());
}

#[tokio::test]
async fn move_blank_key_never_reaches_jira() {
    let mcp = Mcp::start().await;
    for tool in ["jira_move_to_board", "jira_move_to_backlog"] {
        let err = mcp
            .call_err(tool, json!({"board_id": 7, "issue_keys": ["PROJ-1", "  "]}))
            .await;
        assert_eq!(err["code"], -32602, "{tool}");
        assert_eq!(err["message"], "issue_keys[1] must not be blank", "{tool}");
    }
    assert!(mcp.fake.requests().is_empty());
}

#[tokio::test]
async fn move_sends_padded_keys_trimmed() {
    let mcp = Mcp::start().await;
    mcp.fake
        .on_raw("POST", "/rest/agile/1.0/board/7/issue", 204, "");
    mcp.fake
        .on_raw("POST", "/rest/agile/1.0/backlog/7/issue", 204, "");

    let out = mcp
        .call(
            "jira_move_to_board",
            json!({"board_id": 7, "issue_keys": ["  PROJ-1 ", "PROJ-2"]}),
        )
        .await;
    assert_eq!(
        out,
        json!({"moved_to": "board", "board_id": 7, "issue_keys": ["PROJ-1", "PROJ-2"]})
    );
    assert_eq!(
        mcp.fake.only_request().json(),
        json!({"issues": ["PROJ-1", "PROJ-2"]})
    );

    let out = mcp
        .call(
            "jira_move_to_backlog",
            json!({"board_id": 7, "issue_keys": [" PROJ-3\t"]}),
        )
        .await;
    assert_eq!(
        out,
        json!({"moved_to": "backlog", "board_id": 7, "issue_keys": ["PROJ-3"]})
    );
    let requests = mcp.fake.requests();
    assert_eq!(requests.len(), 2);
    assert_eq!(requests[1].json(), json!({"issues": ["PROJ-3"]}));
}

#[tokio::test]
async fn move_to_backlog_posts_board_scoped_endpoint() {
    let mcp = Mcp::start().await;
    mcp.fake
        .on_raw("POST", "/rest/agile/1.0/backlog/7/issue", 204, "");

    let out = mcp
        .call(
            "jira_move_to_backlog",
            json!({"board_id": 7, "issue_keys": ["PROJ-1", "PROJ-2"]}),
        )
        .await;
    assert_eq!(
        out,
        json!({"moved_to": "backlog", "board_id": 7, "issue_keys": ["PROJ-1", "PROJ-2"]})
    );
    let req = mcp.fake.only_request();
    assert_eq!(req.path, "/rest/agile/1.0/backlog/7/issue");
    assert_eq!(req.json(), json!({"issues": ["PROJ-1", "PROJ-2"]}));
}

// ---- jira_list_sprints / jira_move_to_sprint ----

const SPRINT_ISSUE: &str = "/rest/agile/1.0/sprint/29/issue";
const RANK: &str = "/rest/agile/1.0/issue/rank";

#[tokio::test]
async fn list_sprints_defaults_to_active_and_future_and_slims_values() {
    let mcp = Mcp::start().await;
    mcp.fake.on(
        "GET",
        "/rest/agile/1.0/board/7/sprint",
        200,
        json!({"maxResults": 50, "startAt": 0, "total": 2, "isLast": true, "values": [
            {
                "id": 101,
                "self": "https://example.invalid/rest/agile/1.0/sprint/101",
                "state": "active",
                "name": "Sprint 1",
                "startDate": "2027-01-04T00:00:00.000Z",
                "endDate": "2027-01-18T00:00:00.000Z",
                "originBoardId": 7,
                "goal": ""
            },
            {
                "id": 102,
                "self": "https://example.invalid/rest/agile/1.0/sprint/102",
                "state": "future",
                "name": "Sprint 2",
                "startDate": "2027-01-18T00:00:00.000Z",
                "endDate": "2027-02-01T00:00:00.000Z",
                "originBoardId": 7
            }
        ]}),
    );

    let out = mcp.call("jira_list_sprints", json!({"board_id": 7})).await;
    assert_eq!(
        out,
        json!({
            "board_id": 7,
            "sprints": [
                {
                    "id": 101,
                    "name": "Sprint 1",
                    "state": "active",
                    "start_date": "2027-01-04T00:00:00.000Z",
                    "end_date": "2027-01-18T00:00:00.000Z",
                    "goal": ""
                },
                {
                    "id": 102,
                    "name": "Sprint 2",
                    "state": "future",
                    "start_date": "2027-01-18T00:00:00.000Z",
                    "end_date": "2027-02-01T00:00:00.000Z",
                    "goal": null
                }
            ],
            "is_last": true,
            "start_at": 0
        })
    );
    let req = mcp.fake.only_request();
    assert_eq!(req.method, "GET");
    assert_eq!(req.path, "/rest/agile/1.0/board/7/sprint");
    assert_eq!(
        req.query_pairs(),
        q(&[
            ("state", "active,future"),
            ("maxResults", "50"),
            ("startAt", "0")
        ])
    );
}

#[tokio::test]
async fn list_sprints_passes_custom_state_and_paging() {
    let mcp = Mcp::start().await;
    mcp.fake.on(
        "GET",
        "/rest/agile/1.0/board/7/sprint",
        200,
        json!({"maxResults": 5, "startAt": 10, "isLast": false, "values": []}),
    );

    let out = mcp
        .call(
            "jira_list_sprints",
            json!({"board_id": 7, "state": " closed , active", "max_results": 5, "start_at": 10}),
        )
        .await;
    assert_eq!(
        out,
        json!({"board_id": 7, "sprints": [], "is_last": false, "start_at": 10})
    );
    assert_eq!(
        mcp.fake.only_request().query_pairs(),
        q(&[
            ("state", "closed,active"),
            ("maxResults", "5"),
            ("startAt", "10")
        ])
    );
}

#[tokio::test]
async fn list_sprints_rejects_bad_state_and_out_of_range_max_before_request() {
    let mcp = Mcp::start().await;
    for bad in ["", "open", "active,,future", "Active"] {
        let err = mcp
            .call_err("jira_list_sprints", json!({"board_id": 7, "state": bad}))
            .await;
        assert_eq!(err["code"], -32602, "{bad:?}");
        assert_eq!(
            err["message"],
            format!(
                "state must be a comma-separated list of active, future, closed; got \"{bad}\""
            ),
            "{bad:?}"
        );
    }
    for bad in [0, 51] {
        let err = mcp
            .call_err(
                "jira_list_sprints",
                json!({"board_id": 7, "max_results": bad}),
            )
            .await;
        assert_eq!(err["code"], -32602);
        assert_eq!(
            err["message"],
            format!("max_results must be between 1 and 50, got {bad}")
        );
    }
    assert!(mcp.fake.requests().is_empty());
}

#[tokio::test]
async fn list_sprints_board_without_sprints_reports_jira_400() {
    let mcp = Mcp::start().await;
    mcp.fake.on_raw(
        "GET",
        "/rest/agile/1.0/board/7/sprint",
        400,
        r#"{"errorMessages":["The board does not support sprints"],"errors":{}}"#,
    );

    let err = mcp
        .call_err("jira_list_sprints", json!({"board_id": 7}))
        .await;
    assert_eq!(err["code"], -32603);
    assert_eq!(
        err["message"],
        r#"Jira returned 400 Bad Request: {"errorMessages":["The board does not support sprints"],"errors":{}}"#
    );
}

#[tokio::test]
async fn list_sprints_bad_max_is_rejected_without_credentials() {
    let mcp = Mcp::start().await;
    for bad in [0, 51] {
        let resp = mcp
            .rpc_without_creds(
                "tools/call",
                json!({"name": "jira_list_sprints", "arguments": {"board_id": 7, "max_results": bad}}),
            )
            .await;
        assert_eq!(resp["error"]["code"], -32602, "{bad}");
        assert_eq!(
            resp["error"]["message"],
            format!("max_results must be between 1 and 50, got {bad}"),
            "{bad}"
        );
    }
    assert!(mcp.fake.requests().is_empty());
}

fn sprint_search_reply(keys: &[&str]) -> Answer {
    let issues: Vec<Value> = keys.iter().map(|key| json!({"key": key})).collect();
    Answer::json(200, json!({"total": issues.len(), "issues": issues}))
}

/// Body of one `search/jql` call with the given JQL and page size.
fn search_body(jql: &str, max_results: u32) -> Value {
    json!({"jql": jql, "maxResults": max_results, "fields": ["key"]})
}

/// Body of the exit barrier for sprint 29: the bottom-ranked issue, one per page.
fn bottom_body() -> Value {
    search_body("sprint = 29 ORDER BY Rank DESC", 1)
}

const SORT_WARNING: &str = "Jira's search index had not shown the new order after 20 checks; ranking used what it could see. If another issue was added to this sprint moments ago, call again with the same keys to re-rank.";

#[tokio::test]
async fn move_to_sprint_adds_then_ranks_after_last_other_issue() {
    let mcp = Mcp::start().await;
    mcp.fake.on_raw("POST", SPRINT_ISSUE, 204, "");
    mcp.fake.on_sequence(
        "POST",
        SEARCH_JQL,
        vec![
            sprint_search_reply(&["PROJ-9"]),
            sprint_search_reply(&["PROJ-2"]),
        ],
    );
    mcp.fake.on_raw("PUT", RANK, 204, "");

    let out = mcp
        .call(
            "jira_move_to_sprint",
            json!({"sprint_id": 29, "issue_keys": ["PROJ-1", "PROJ-2"]}),
        )
        .await;
    assert_eq!(
        out,
        json!({"moved_to": "sprint", "sprint_id": 29, "issue_keys": ["PROJ-1", "PROJ-2"], "ranked_after": "PROJ-9"})
    );

    let requests = mcp.fake.requests();
    assert_eq!(requests.len(), 4);
    assert_eq!(requests[0].method, "POST");
    assert_eq!(requests[0].path, SPRINT_ISSUE);
    assert_eq!(requests[0].json(), json!({"issues": ["PROJ-1", "PROJ-2"]}));
    assert_eq!(requests[1].method, "POST");
    assert_eq!(requests[1].path, SEARCH_JQL);
    assert_eq!(
        requests[1].json(),
        search_body(
            r#"sprint = 29 AND key not in ("PROJ-1", "PROJ-2") ORDER BY Rank DESC"#,
            1
        )
    );
    assert_eq!(requests[2].method, "PUT");
    assert_eq!(requests[2].path, RANK);
    assert_eq!(
        requests[2].json(),
        json!({"issues": ["PROJ-1", "PROJ-2"], "rankAfterIssue": "PROJ-9"})
    );
    assert_eq!(requests[3].method, "POST");
    assert_eq!(requests[3].path, SEARCH_JQL);
    assert_eq!(requests[3].json(), bottom_body());
    assert!(mcp.sleeps().is_empty());
}

#[tokio::test]
async fn move_to_sprint_single_key_into_empty_sprint_skips_rank() {
    let mcp = Mcp::start().await;
    mcp.fake.on_raw("POST", SPRINT_ISSUE, 204, "");
    mcp.fake.on_sequence(
        "POST",
        SEARCH_JQL,
        vec![sprint_search_reply(&[]), sprint_search_reply(&["PROJ-1"])],
    );

    let out = mcp
        .call(
            "jira_move_to_sprint",
            json!({"sprint_id": 29, "issue_keys": ["PROJ-1"]}),
        )
        .await;
    assert_eq!(
        out,
        json!({"moved_to": "sprint", "sprint_id": 29, "issue_keys": ["PROJ-1"], "ranked_after": null})
    );

    let requests = mcp.fake.requests();
    assert_eq!(requests.len(), 3);
    assert_eq!(requests[0].method, "POST");
    assert_eq!(requests[1].method, "POST");
    assert_eq!(requests[1].path, SEARCH_JQL);
    assert_eq!(
        requests[1].json(),
        search_body(
            r#"sprint = 29 AND key not in ("PROJ-1") ORDER BY Rank DESC"#,
            1
        )
    );
    assert_eq!(requests[2].path, SEARCH_JQL);
    assert_eq!(requests[2].json(), bottom_body());
}

#[tokio::test]
async fn move_to_sprint_many_keys_into_empty_sprint_ranks_behind_first() {
    let mcp = Mcp::start().await;
    mcp.fake.on_raw("POST", SPRINT_ISSUE, 204, "");
    mcp.fake.on_sequence(
        "POST",
        SEARCH_JQL,
        vec![sprint_search_reply(&[]), sprint_search_reply(&["PROJ-2"])],
    );
    mcp.fake.on_raw("PUT", RANK, 204, "");

    let out = mcp
        .call(
            "jira_move_to_sprint",
            json!({"sprint_id": 29, "issue_keys": ["PROJ-3", "PROJ-1", "PROJ-2"]}),
        )
        .await;
    assert_eq!(
        out,
        json!({"moved_to": "sprint", "sprint_id": 29, "issue_keys": ["PROJ-3", "PROJ-1", "PROJ-2"], "ranked_after": "PROJ-3"})
    );

    let requests = mcp.fake.requests();
    assert_eq!(requests.len(), 4);
    assert_eq!(requests[2].method, "PUT");
    assert_eq!(requests[2].path, RANK);
    assert_eq!(
        requests[2].json(),
        json!({"issues": ["PROJ-1", "PROJ-2"], "rankAfterIssue": "PROJ-3"})
    );
    assert_eq!(requests[3].json(), bottom_body());
}

#[tokio::test]
async fn move_to_sprint_rejects_empty_blank_and_fifty_one_keys_before_request() {
    let mcp = Mcp::start().await;
    let empty = mcp
        .call_err(
            "jira_move_to_sprint",
            json!({"sprint_id": 29, "issue_keys": []}),
        )
        .await;
    assert_eq!(empty["code"], -32602);
    assert_eq!(empty["message"], "issue_keys must not be empty");

    let blank = mcp
        .call_err(
            "jira_move_to_sprint",
            json!({"sprint_id": 29, "issue_keys": ["PROJ-1", "  "]}),
        )
        .await;
    assert_eq!(blank["code"], -32602);
    assert_eq!(blank["message"], "issue_keys[1] must not be blank");

    let too_many: Vec<String> = (1..=51).map(|n| format!("PROJ-{n}")).collect();
    let over = mcp
        .call_err(
            "jira_move_to_sprint",
            json!({"sprint_id": 29, "issue_keys": too_many}),
        )
        .await;
    assert_eq!(over["code"], -32602);
    assert_eq!(
        over["message"],
        "issue_keys has 51 entries; Jira caps this endpoint at 50 per call"
    );
    assert!(mcp.fake.requests().is_empty());
}

#[tokio::test]
async fn move_to_sprint_drops_repeated_keys() {
    let mcp = Mcp::start().await;
    mcp.fake.on_raw("POST", SPRINT_ISSUE, 204, "");
    mcp.fake.on_sequence(
        "POST",
        SEARCH_JQL,
        vec![
            sprint_search_reply(&["PROJ-9"]),
            sprint_search_reply(&["PROJ-2"]),
        ],
    );
    mcp.fake.on_raw("PUT", RANK, 204, "");

    let out = mcp
        .call(
            "jira_move_to_sprint",
            json!({"sprint_id": 29, "issue_keys": ["PROJ-1", "PROJ-2", "PROJ-1"]}),
        )
        .await;
    assert_eq!(
        out,
        json!({"moved_to": "sprint", "sprint_id": 29, "issue_keys": ["PROJ-1", "PROJ-2"], "ranked_after": "PROJ-9"})
    );

    let requests = mcp.fake.requests();
    assert_eq!(requests.len(), 4);
    assert_eq!(requests[0].json(), json!({"issues": ["PROJ-1", "PROJ-2"]}));
    assert_eq!(
        requests[1].json(),
        search_body(
            r#"sprint = 29 AND key not in ("PROJ-1", "PROJ-2") ORDER BY Rank DESC"#,
            1
        )
    );
    assert_eq!(
        requests[2].json(),
        json!({"issues": ["PROJ-1", "PROJ-2"], "rankAfterIssue": "PROJ-9"})
    );
    assert_eq!(requests[3].json(), bottom_body());
}

#[tokio::test]
async fn move_to_sprint_drops_case_insensitive_repeats() {
    let mcp = Mcp::start().await;
    mcp.fake.on_raw("POST", SPRINT_ISSUE, 204, "");
    mcp.fake.on_sequence(
        "POST",
        SEARCH_JQL,
        vec![
            sprint_search_reply(&["PROJ-9"]),
            sprint_search_reply(&["PROJ-1"]),
        ],
    );
    mcp.fake.on_raw("PUT", RANK, 204, "");

    let out = mcp
        .call(
            "jira_move_to_sprint",
            json!({"sprint_id": 29, "issue_keys": ["PROJ-1", "proj-1"]}),
        )
        .await;
    assert_eq!(
        out,
        json!({"moved_to": "sprint", "sprint_id": 29, "issue_keys": ["PROJ-1"], "ranked_after": "PROJ-9"})
    );

    let requests = mcp.fake.requests();
    assert_eq!(requests.len(), 4);
    assert_eq!(requests[0].json(), json!({"issues": ["PROJ-1"]}));
    assert_eq!(
        requests[1].json(),
        search_body(
            r#"sprint = 29 AND key not in ("PROJ-1") ORDER BY Rank DESC"#,
            1
        )
    );
    assert_eq!(
        requests[2].json(),
        json!({"issues": ["PROJ-1"], "rankAfterIssue": "PROJ-9"})
    );
    assert_eq!(requests[3].json(), bottom_body());
}

#[tokio::test]
async fn move_to_sprint_barrier_matches_case_and_numeric_id() {
    let mcp = Mcp::start().await;
    mcp.fake.on_raw("POST", SPRINT_ISSUE, 204, "");
    mcp.fake.on_sequence(
        "POST",
        SEARCH_JQL,
        vec![
            sprint_search_reply(&[]),
            sprint_search_reply(&["PROJ-5"]),
            sprint_search_reply(&[]),
            Answer::json(200, json!({"issues": [{"id": "10005", "key": "PROJ-5"}]})),
        ],
    );

    let by_key = mcp
        .call(
            "jira_move_to_sprint",
            json!({"sprint_id": 29, "issue_keys": ["proj-5"]}),
        )
        .await;
    assert_eq!(
        by_key,
        json!({"moved_to": "sprint", "sprint_id": 29, "issue_keys": ["proj-5"], "ranked_after": null})
    );
    let by_id = mcp
        .call(
            "jira_move_to_sprint",
            json!({"sprint_id": 29, "issue_keys": ["10005"]}),
        )
        .await;
    assert_eq!(
        by_id,
        json!({"moved_to": "sprint", "sprint_id": 29, "issue_keys": ["10005"], "ranked_after": null})
    );

    let requests = mcp.fake.requests();
    assert_eq!(requests.len(), 6);
    assert_eq!(requests[2].json(), bottom_body());
    assert_eq!(requests[5].json(), bottom_body());
    assert!(mcp.sleeps().is_empty());
}

#[tokio::test]
async fn move_to_sprint_unknown_sprint_stops_after_404() {
    let mcp = Mcp::start().await;
    mcp.fake.on_raw(
        "POST",
        "/rest/agile/1.0/sprint/999/issue",
        404,
        r#"{"errorMessages":["We could not find the sprint"],"errors":{}}"#,
    );

    let err = mcp
        .call_err(
            "jira_move_to_sprint",
            json!({"sprint_id": 999, "issue_keys": ["PROJ-1"]}),
        )
        .await;
    assert_eq!(err["code"], -32603);
    assert_eq!(
        err["message"],
        r#"Jira returned 404 Not Found: {"errorMessages":["We could not find the sprint"],"errors":{}}"#
    );
    let req = mcp.fake.only_request();
    assert_eq!(req.method, "POST");
    assert_eq!(req.path, "/rest/agile/1.0/sprint/999/issue");
}

#[tokio::test]
async fn move_to_sprint_barrier_error_says_issues_were_added() {
    let mcp = Mcp::start().await;
    mcp.fake.on_raw("POST", SPRINT_ISSUE, 204, "");
    mcp.fake.on_sequence(
        "POST",
        SEARCH_JQL,
        vec![sprint_search_reply(&[]), Answer::text(500, "boom")],
    );

    let err = mcp
        .call_err(
            "jira_move_to_sprint",
            json!({"sprint_id": 29, "issue_keys": ["PROJ-1"]}),
        )
        .await;
    assert_eq!(err["code"], -32603);
    assert_eq!(
        err["message"],
        "issues were added to sprint 29 and ranked, but confirming the new order failed: Jira returned 500 Internal Server Error: boom"
    );
    assert_eq!(mcp.fake.requests().len(), 3);
}

#[tokio::test]
async fn move_to_sprint_lookup_failure_says_issues_were_added() {
    let mcp = Mcp::start().await;
    mcp.fake.on_raw("POST", SPRINT_ISSUE, 204, "");
    mcp.fake
        .on_sequence("POST", SEARCH_JQL, vec![Answer::text(500, "boom")]);

    let err = mcp
        .call_err(
            "jira_move_to_sprint",
            json!({"sprint_id": 29, "issue_keys": ["PROJ-1"]}),
        )
        .await;
    assert_eq!(err["code"], -32603);
    assert_eq!(
        err["message"],
        "issues were added to sprint 29 but not ranked to the bottom: Jira returned 500 Internal Server Error: boom"
    );
    assert_eq!(mcp.fake.requests().len(), 2);
}

#[tokio::test]
async fn move_to_sprint_rank_failure_says_issues_were_added() {
    let mcp = Mcp::start().await;
    mcp.fake.on_raw("POST", SPRINT_ISSUE, 204, "");
    mcp.fake
        .on_sequence("POST", SEARCH_JQL, vec![sprint_search_reply(&["PROJ-9"])]);
    mcp.fake.on_raw(
        "PUT",
        RANK,
        400,
        r#"{"errorMessages":[],"errors":{"PROJ-404":"Issue does not exist or you do not have permission to see it."}}"#,
    );

    let err = mcp
        .call_err(
            "jira_move_to_sprint",
            json!({"sprint_id": 29, "issue_keys": ["PROJ-1"]}),
        )
        .await;
    assert_eq!(err["code"], -32603);
    assert_eq!(
        err["message"],
        r#"issues were added to sprint 29 but not ranked to the bottom: Jira returned 400 Bad Request: {"errorMessages":[],"errors":{"PROJ-404":"Issue does not exist or you do not have permission to see it."}}"#
    );
    assert_eq!(mcp.fake.requests().len(), 3);
}

#[tokio::test]
async fn move_to_sprint_rank_partial_207_reports_failed_key() {
    let mcp = Mcp::start().await;
    mcp.fake.on_raw("POST", SPRINT_ISSUE, 204, "");
    mcp.fake
        .on_sequence("POST", SEARCH_JQL, vec![sprint_search_reply(&["PROJ-9"])]);
    mcp.fake.on_raw(
        "PUT",
        RANK,
        207,
        r#"{"entries":[{"issueId":1,"issueKey":"PROJ-1","status":200},{"issueId":2,"issueKey":"PROJ-2","status":400,"errors":["msg"]}]}"#,
    );

    let err = mcp
        .call_err(
            "jira_move_to_sprint",
            json!({"sprint_id": 29, "issue_keys": ["PROJ-1", "PROJ-2"]}),
        )
        .await;
    assert_eq!(err["code"], -32603);
    assert_eq!(
        err["message"],
        "issues were added to sprint 29 but not ranked to the bottom: Jira could not rank PROJ-2: msg"
    );
}

#[tokio::test]
async fn move_to_sprint_rank_207_all_ok_succeeds() {
    let mcp = Mcp::start().await;
    mcp.fake.on_raw("POST", SPRINT_ISSUE, 204, "");
    mcp.fake.on_sequence(
        "POST",
        SEARCH_JQL,
        vec![
            sprint_search_reply(&["PROJ-9"]),
            sprint_search_reply(&["PROJ-2"]),
        ],
    );
    mcp.fake.on_raw(
        "PUT",
        RANK,
        207,
        r#"{"entries":[{"issueId":1,"issueKey":"PROJ-1","status":200},{"issueId":2,"issueKey":"PROJ-2","status":200}]}"#,
    );

    let out = mcp
        .call(
            "jira_move_to_sprint",
            json!({"sprint_id": 29, "issue_keys": ["PROJ-1", "PROJ-2"]}),
        )
        .await;
    assert_eq!(
        out,
        json!({"moved_to": "sprint", "sprint_id": 29, "issue_keys": ["PROJ-1", "PROJ-2"], "ranked_after": "PROJ-9"})
    );
    assert_eq!(mcp.fake.requests().len(), 4);
}

#[tokio::test]
async fn move_to_sprint_waits_until_search_shows_new_bottom() {
    let mcp = Mcp::start().await;
    mcp.fake.on_raw("POST", SPRINT_ISSUE, 204, "");
    mcp.fake.on_sequence(
        "POST",
        SEARCH_JQL,
        vec![
            sprint_search_reply(&["PROJ-9"]),
            sprint_search_reply(&["PROJ-8"]),
            sprint_search_reply(&["PROJ-9"]),
            sprint_search_reply(&["PROJ-1"]),
        ],
    );
    mcp.fake.on_raw("PUT", RANK, 204, "");

    let out = mcp
        .call(
            "jira_move_to_sprint",
            json!({"sprint_id": 29, "issue_keys": ["PROJ-1"]}),
        )
        .await;
    assert_eq!(
        out,
        json!({"moved_to": "sprint", "sprint_id": 29, "issue_keys": ["PROJ-1"], "ranked_after": "PROJ-9"})
    );

    let requests = mcp.fake.requests();
    assert_eq!(requests.len(), 6);
    assert_eq!(requests[2].method, "PUT");
    for barrier in &requests[3..] {
        assert_eq!(barrier.json(), bottom_body());
    }
    // Two 500 ms pauses sit between the three barrier checks.
    assert_eq!(mcp.sleeps(), vec![Duration::from_millis(500); 2]);
}

#[tokio::test]
async fn move_to_sprint_warns_when_search_never_shows_new_bottom() {
    let mcp = Mcp::start().await;
    mcp.fake.on_raw("POST", SPRINT_ISSUE, 204, "");
    let mut answers: Vec<Answer> = vec![sprint_search_reply(&["PROJ-9"])];
    answers.extend((0..20).map(|_| sprint_search_reply(&["PROJ-8"])));
    mcp.fake.on_sequence("POST", SEARCH_JQL, answers);
    mcp.fake.on_raw("PUT", RANK, 204, "");

    let out = mcp
        .call(
            "jira_move_to_sprint",
            json!({"sprint_id": 29, "issue_keys": ["PROJ-1"]}),
        )
        .await;
    assert_eq!(
        out,
        json!({
            "moved_to": "sprint",
            "sprint_id": 29,
            "issue_keys": ["PROJ-1"],
            "ranked_after": "PROJ-9",
            "warning": SORT_WARNING
        })
    );

    let requests = mcp.fake.requests();
    assert_eq!(requests.len(), 23);
    assert_eq!(requests[2].method, "PUT");
    assert_eq!(requests[22].json(), bottom_body());
    // 20 barrier checks, 19 pauses: no pause after the last check, since nothing waits on it.
    assert_eq!(mcp.sleeps(), vec![Duration::from_millis(500); 19]);
}

// ---- jira_search ----

#[tokio::test]
async fn search_pages_with_next_token_until_max_results() {
    let (site, script) = scripted_jira(vec![
        reply(
            200,
            json!({
                "issues": [raw_issue("PROJ-1", "A"), raw_issue("PROJ-2", "B")],
                "isLast": false,
                "nextPageToken": "t1"
            }),
        ),
        reply(
            200,
            json!({
                "issues": [raw_issue("PROJ-3", "C")],
                "isLast": true,
                "total": 3
            }),
        ),
    ])
    .await;
    let mcp = Mcp::start().await;

    let resp = call_on_site(
        &mcp,
        &site,
        "jira_search",
        json!({"jql": "project = PROJ", "max_results": 3}),
    )
    .await;
    assert_eq!(
        result_json(&resp),
        json!({
            "startAt": 0,
            "maxResults": 3,
            "total": 3,
            "issues": [slim_issue("PROJ-1", "A"), slim_issue("PROJ-2", "B"), slim_issue("PROJ-3", "C")],
            "isLast": true,
            "nextPageToken": null
        })
    );
    let seen = seen_requests(&script);
    assert_eq!(seen.len(), 2);
    assert_eq!(seen[0].method, "POST");
    assert_eq!(seen[0].path, SEARCH_JQL);
    assert_eq!(
        seen[0].json(),
        json!({
            "jql": "project = PROJ",
            "maxResults": 3,
            "fields": ["key", "summary", "status", "issuetype", "assignee", "updated"]
        })
    );
    // Two issues were collected, so the next page asks only for the one still needed.
    assert_eq!(seen[1].json()["maxResults"], 1);
    assert_eq!(seen[1].json()["nextPageToken"], "t1");
}

#[tokio::test]
async fn search_page_size_follows_max_results_and_start_at() {
    let mcp = Mcp::start().await;
    let page = |n: usize| -> Value {
        Value::Array(
            (1..=n)
                .map(|i| raw_issue(&format!("PROJ-{i}"), "x"))
                .collect(),
        )
    };
    let sizes = |script: &SharedScript| -> Vec<u64> {
        seen_requests(script)
            .iter()
            .map(|r| r.json()["maxResults"].as_u64().expect("maxResults"))
            .collect()
    };

    // max_results 5, start_at 0: one request for 5.
    let (site, script) =
        scripted_jira(vec![reply(200, json!({"issues": page(5), "isLast": true}))]).await;
    call_on_site(
        &mcp,
        &site,
        "jira_search",
        json!({"jql": "project = PROJ", "max_results": 5}),
    )
    .await;
    assert_eq!(sizes(&script), vec![5]);

    // max_results 5, start_at 3: the three skipped issues count, so 8 are asked for.
    let (site, script) =
        scripted_jira(vec![reply(200, json!({"issues": page(8), "isLast": true}))]).await;
    call_on_site(
        &mcp,
        &site,
        "jira_search",
        json!({"jql": "project = PROJ", "max_results": 5, "start_at": 3}),
    )
    .await;
    assert_eq!(sizes(&script), vec![8]);

    // max_results 150 is outside 1 to 100: rejected before any request.
    let (site, script) = scripted_jira(vec![]).await;
    let resp = call_on_site(
        &mcp,
        &site,
        "jira_search",
        json!({"jql": "project = PROJ", "max_results": 150}),
    )
    .await;
    assert_eq!(resp["error"]["code"], -32602);
    assert_eq!(
        resp["error"]["message"],
        "max_results must be between 1 and 100, got 150"
    );
    assert!(seen_requests(&script).is_empty());

    // max_results 100, start_at 3: first 100 (three skipped), then the 3 still needed.
    let (site, script) = scripted_jira(vec![
        reply(
            200,
            json!({"issues": page(100), "isLast": false, "nextPageToken": "t1"}),
        ),
        reply(200, json!({"issues": page(3), "isLast": true})),
    ])
    .await;
    call_on_site(
        &mcp,
        &site,
        "jira_search",
        json!({"jql": "project = PROJ", "max_results": 100, "start_at": 3}),
    )
    .await;
    assert_eq!(sizes(&script), vec![100, 3]);
}

#[tokio::test]
async fn search_start_at_skips_across_pages() {
    let (site, _script) = scripted_jira(vec![
        reply(
            200,
            json!({
                "issues": [raw_issue("PROJ-1", "A"), raw_issue("PROJ-2", "B")],
                "isLast": false,
                "nextPageToken": "t1"
            }),
        ),
        reply(
            200,
            json!({
                "issues": [raw_issue("PROJ-3", "C")],
                "isLast": true
            }),
        ),
    ])
    .await;
    let mcp = Mcp::start().await;

    let resp = call_on_site(
        &mcp,
        &site,
        "jira_search",
        json!({"jql": "project = PROJ", "start_at": 1, "max_results": 2}),
    )
    .await;
    let out = result_json(&resp);
    assert_eq!(out["startAt"], 1);
    assert_eq!(
        out["issues"],
        json!([slim_issue("PROJ-2", "B"), slim_issue("PROJ-3", "C")])
    );
    assert!(out["total"].is_null());
}

#[tokio::test]
async fn search_cursor_mode_passes_token_and_fields_untouched() {
    let mcp = Mcp::start().await;
    let raw = raw_issue("PROJ-1", "A");
    mcp.fake.on(
        "POST",
        SEARCH_JQL,
        200,
        json!({"issues": [raw.clone()], "isLast": false, "nextPageToken": "t2", "total": 9}),
    );

    let out = mcp
        .call(
            "jira_search",
            json!({"jql": "project = PROJ", "fields": ["summary", "labels"], "next_page_token": "t1"}),
        )
        .await;
    assert_eq!(out["issues"], json!([raw]));
    assert_eq!(out["nextPageToken"], "t2");
    assert_eq!(out["isLast"], false);
    assert_eq!(out["total"], 9);
    assert_eq!(out["startAt"], 0);
    assert_eq!(out["maxResults"], 25);
    assert_eq!(
        mcp.fake.only_request().json(),
        json!({
            "jql": "project = PROJ",
            "maxResults": 25,
            "fields": ["summary", "labels"],
            "nextPageToken": "t1"
        })
    );
}

#[tokio::test]
async fn search_cursor_mode_with_token_only_slims_issues() {
    let mcp = Mcp::start().await;
    mcp.fake.on(
        "POST",
        SEARCH_JQL,
        200,
        json!({"issues": [raw_issue("PROJ-1", "A")], "isLast": true}),
    );

    let out = mcp
        .call(
            "jira_search",
            json!({"jql": "project = PROJ", "next_page_token": "t1"}),
        )
        .await;
    assert_eq!(out["issues"], json!([slim_issue("PROJ-1", "A")]));
    assert!(out["nextPageToken"].is_null());
    let body = mcp.fake.only_request().json();
    assert_eq!(body["nextPageToken"], "t1");
    assert_eq!(body["maxResults"], 25);
}

#[tokio::test]
async fn search_blank_token_is_not_sent() {
    let mcp = Mcp::start().await;
    mcp.fake.on(
        "POST",
        SEARCH_JQL,
        200,
        json!({"issues": [], "isLast": true}),
    );

    mcp.call(
        "jira_search",
        json!({"jql": "project = PROJ", "next_page_token": "  "}),
    )
    .await;
    let body = mcp.fake.only_request().json();
    assert!(body.get("nextPageToken").is_none());
}

#[tokio::test]
async fn search_cursor_mode_login_failure_is_an_error() {
    let mcp = Mcp::start().await;
    let failed = Reply {
        status: 200,
        headers: vec![("X-Seraph-LoginReason", "AUTHENTICATED_FAILED")],
        body: json!({"issues": [], "isLast": true}).to_string(),
    };
    let (site, _script) = scripted_jira(vec![failed]).await;

    let resp = call_on_site(
        &mcp,
        &site,
        "jira_search",
        json!({"jql": "project = PROJ", "fields": ["summary"]}),
    )
    .await;
    assert_eq!(resp["error"]["code"], -32603);
    assert_eq!(
        resp["error"]["message"],
        "Jira search/jql failed: Jira returned 401 Unauthorized: X-Seraph-LoginReason AUTHENTICATED_FAILED (check email and API token)"
    );
}

#[tokio::test]
async fn login_failure_on_plain_search_is_an_error() {
    let mcp = Mcp::start().await;
    let failed = Reply {
        status: 200,
        headers: vec![("X-Seraph-LoginReason", "AUTHENTICATED_FAILED")],
        body: json!({"issues": [], "isLast": true}).to_string(),
    };
    let (site, _script) = scripted_jira(vec![failed]).await;

    let resp = call_on_site(&mcp, &site, "jira_search", json!({"jql": "project = PROJ"})).await;
    assert_eq!(resp["error"]["code"], -32603);
    assert_eq!(
        resp["error"]["message"],
        "Jira search/jql failed: Jira returned 401 Unauthorized: X-Seraph-LoginReason AUTHENTICATED_FAILED (check email and API token)"
    );
}

#[tokio::test]
async fn login_failure_on_get_issue_404_reports_auth_not_missing_issue() {
    let mcp = Mcp::start().await;
    let failed = Reply {
        status: 404,
        headers: vec![("X-Seraph-LoginReason", "AUTHENTICATED_FAILED")],
        body: json!({"errorMessages": ["Issue does not exist or you do not have permission to see it."]})
            .to_string(),
    };
    let (site, _script) = scripted_jira(vec![failed]).await;

    let resp = call_on_site(
        &mcp,
        &site,
        "jira_get_issue",
        json!({"issue_key": "PROJ-1"}),
    )
    .await;
    assert_eq!(resp["error"]["code"], -32603);
    assert_eq!(
        resp["error"]["message"],
        "Jira returned 401 Unauthorized: X-Seraph-LoginReason AUTHENTICATED_FAILED (check email and API token)"
    );
}

#[tokio::test]
async fn login_failure_on_write_204_is_an_error() {
    let mcp = Mcp::start().await;
    let failed = Reply {
        status: 204,
        headers: vec![("X-Seraph-LoginReason", "AUTHENTICATED_FAILED")],
        body: String::new(),
    };
    let (site, script) = scripted_jira(vec![failed]).await;

    let resp = call_on_site(
        &mcp,
        &site,
        "jira_update_summary",
        json!({"issue_key": "PROJ-1", "summary": "New title"}),
    )
    .await;
    assert_eq!(resp["error"]["code"], -32603);
    assert_eq!(
        resp["error"]["message"],
        "Jira returned 401 Unauthorized: X-Seraph-LoginReason AUTHENTICATED_FAILED (check email and API token)"
    );
    assert_eq!(seen_requests(&script).len(), 1);
}

#[tokio::test]
async fn login_reason_ok_is_ignored() {
    let mcp = Mcp::start().await;
    let ok = Reply {
        status: 200,
        headers: vec![("X-Seraph-LoginReason", "OK")],
        body: json!({"issues": [raw_issue("PROJ-1", "A")], "isLast": true}).to_string(),
    };
    let (site, _script) = scripted_jira(vec![ok]).await;

    let resp = call_on_site(&mcp, &site, "jira_search", json!({"jql": "project = PROJ"})).await;
    assert_eq!(
        result_json(&resp)["issues"],
        json!([slim_issue("PROJ-1", "A")])
    );
}

#[tokio::test]
async fn search_validation_fails_before_request() {
    let mcp = Mcp::start().await;
    let blank = mcp.call_err("jira_search", json!({"jql": "  "})).await;
    assert_eq!(blank["code"], -32602);
    assert_eq!(blank["message"], "jql must not be empty");

    let start = mcp
        .call_err(
            "jira_search",
            json!({"jql": "project = PROJ", "start_at": 1, "next_page_token": "t1"}),
        )
        .await;
    assert_eq!(start["code"], -32602);
    assert_eq!(
        start["message"],
        "start_at cannot be combined with fields or next_page_token; page with next_page_token"
    );

    let no_fields = mcp
        .call_err(
            "jira_search",
            json!({"jql": "project = PROJ", "fields": []}),
        )
        .await;
    assert_eq!(no_fields["code"], -32602);
    assert_eq!(no_fields["message"], "fields must list at least one field");
    assert!(mcp.fake.requests().is_empty());
}

#[tokio::test]
async fn search_max_results_bounds_pass_and_out_of_range_is_rejected() {
    let mcp = Mcp::start().await;
    mcp.fake.on(
        "POST",
        SEARCH_JQL,
        200,
        json!({"issues": [], "isLast": true}),
    );

    let low = mcp
        .call("jira_search", json!({"jql": "x", "max_results": 1}))
        .await;
    let high = mcp
        .call("jira_search", json!({"jql": "x", "max_results": 100}))
        .await;
    assert_eq!(low["maxResults"], 1);
    assert_eq!(high["maxResults"], 100);

    for bad in [0, 101] {
        let err = mcp
            .call_err("jira_search", json!({"jql": "x", "max_results": bad}))
            .await;
        assert_eq!(err["code"], -32602);
        assert_eq!(
            err["message"],
            format!("max_results must be between 1 and 100, got {bad}")
        );
    }
    assert_eq!(mcp.fake.requests().len(), 2);
}

// ---- jira_search_users ----

#[tokio::test]
async fn search_users_passes_query_and_slims_results() {
    let mcp = Mcp::start().await;
    mcp.fake.on(
        "GET",
        "/rest/api/3/user/search",
        200,
        json!([
            {"accountId": "acc-1", "displayName": "Test User", "emailAddress": "test.user@example.invalid", "active": true, "timeZone": "UTC"},
            {"accountId": "acc-2", "displayName": "Other User", "accountType": "atlassian"},
            {"displayName": "No Account Id"}
        ]),
    );

    let out = mcp
        .call("jira_search_users", json!({"query": "Test User"}))
        .await;
    assert_eq!(
        out,
        json!({
            "users": [
                {"accountId": "acc-1", "displayName": "Test User", "emailAddress": "test.user@example.invalid", "active": true},
                {"accountId": "acc-2", "displayName": "Other User", "emailAddress": null, "active": null}
            ],
            "total": 2
        })
    );
    assert_eq!(
        mcp.fake.only_request().query_pairs(),
        q(&[("query", "Test User"), ("maxResults", "10")])
    );
}

#[tokio::test]
async fn search_users_max_bounds_and_blank_query_are_rejected() {
    let mcp = Mcp::start().await;
    mcp.fake
        .on("GET", "/rest/api/3/user/search", 200, json!([]));

    mcp.call(
        "jira_search_users",
        json!({"query": "x", "max_results": 50}),
    )
    .await;
    mcp.call("jira_search_users", json!({"query": "x", "max_results": 1}))
        .await;
    let seen = mcp.fake.requests();
    assert_eq!(
        seen[0].query_pairs(),
        q(&[("query", "x"), ("maxResults", "50")])
    );
    assert_eq!(
        seen[1].query_pairs(),
        q(&[("query", "x"), ("maxResults", "1")])
    );

    for bad in [0, 51] {
        let err = mcp
            .call_err(
                "jira_search_users",
                json!({"query": "x", "max_results": bad}),
            )
            .await;
        assert_eq!(err["code"], -32602);
        assert_eq!(
            err["message"],
            format!("max_results must be between 1 and 50, got {bad}")
        );
    }

    let err = mcp
        .call_err("jira_search_users", json!({"query": "   "}))
        .await;
    assert_eq!(err["code"], -32602);
    assert_eq!(err["message"], "query must not be empty");
    assert_eq!(mcp.fake.requests().len(), 2);
}

#[tokio::test]
async fn search_users_upstream_error_keeps_status_and_body() {
    let mcp = Mcp::start().await;
    mcp.fake.on(
        "GET",
        "/rest/api/3/user/search",
        401,
        json!({"errorMessages": ["Unauthorized"]}),
    );
    let err = mcp
        .call_err("jira_search_users", json!({"query": "Test"}))
        .await;
    assert_eq!(err["code"], -32603);
    assert_eq!(
        err["message"],
        r#"Jira returned 401 Unauthorized: {"errorMessages":["Unauthorized"]}"#
    );
}

// ---- jira_list_attachments / jira_add_attachment / jira_delete_attachment ----

fn attachment_raw(id: &str, filename: &str) -> Value {
    json!({
        "id": id,
        "filename": filename,
        "mimeType": "image/png",
        "size": 2048,
        "content": format!("https://example.invalid/attachment/{id}"),
        "thumbnail": format!("https://example.invalid/thumb/{id}"),
        "created": "2026-11-02T08:00:00.000+0000",
        "author": author_raw(),
        "self": format!("https://example.invalid/rest/api/3/attachment/{id}")
    })
}

fn attachment_slim(id: &str, filename: &str) -> Value {
    json!({
        "id": id,
        "filename": filename,
        "mimeType": "image/png",
        "size": 2048,
        "content": format!("https://example.invalid/attachment/{id}"),
        "created": "2026-11-02T08:00:00.000+0000",
        "author": {"displayName": "Test User", "emailAddress": "test.user@example.invalid"}
    })
}

#[tokio::test]
async fn list_attachments_slims_and_counts() {
    let mcp = Mcp::start().await;
    mcp.fake.on(
        "GET",
        ISSUE,
        200,
        json!({"key": "PROJ-1", "fields": {"attachment": [attachment_raw("10001", "screen.png")]}}),
    );

    let out = mcp
        .call("jira_list_attachments", json!({"issue_key": "PROJ-1"}))
        .await;
    assert_eq!(
        out,
        json!({"key": "PROJ-1", "attachments": [attachment_slim("10001", "screen.png")], "total": 1})
    );
    assert_eq!(
        mcp.fake.only_request().query_pairs(),
        q(&[("fields", "attachment")])
    );
}

#[tokio::test]
async fn list_attachments_without_field_is_empty() {
    let mcp = Mcp::start().await;
    mcp.fake
        .on("GET", ISSUE, 200, json!({"key": "PROJ-1", "fields": {}}));

    let out = mcp
        .call("jira_list_attachments", json!({"issue_key": "PROJ-1"}))
        .await;
    assert_eq!(out, json!({"key": "PROJ-1", "attachments": [], "total": 0}));
}

#[tokio::test]
async fn add_attachment_posts_multipart_and_slims_response() {
    let mcp = Mcp::start().await;
    mcp.fake.on(
        "POST",
        "/rest/api/3/issue/PROJ-1/attachments",
        200,
        json!([attachment_raw("10001", "report.pdf")]),
    );

    let out = mcp
        .call(
            "jira_add_attachment",
            json!({"issue_key": "PROJ-1", "filename": "report.pdf", "file_base64": "aGVsbG8="}),
        )
        .await;
    assert_eq!(
        out,
        json!({"ok": true, "attachments": [attachment_slim("10001", "report.pdf")]})
    );

    let req = mcp.fake.only_request();
    assert_eq!(req.method, "POST");
    assert_eq!(req.path, "/rest/api/3/issue/PROJ-1/attachments");
    let token = req.headers.get("x-atlassian-token").expect("token header");
    assert_eq!(token.to_str().expect("ascii"), "no-check");
    let basic = base64::engine::general_purpose::STANDARD.encode("tester@example.com:test-token");
    let auth = req.headers.get("authorization").expect("auth header");
    assert_eq!(auth.to_str().expect("ascii"), format!("Basic {basic}"));
    assert!(contains(&req.body, br#"filename="report.pdf""#));
    assert!(contains(&req.body, b"hello"));
}

#[tokio::test]
async fn add_attachment_invalid_base64_is_invalid_params() {
    let mcp = Mcp::start().await;
    let err = mcp
        .call_err(
            "jira_add_attachment",
            json!({"issue_key": "PROJ-1", "filename": "a.png", "file_base64": "not base64!"}),
        )
        .await;
    assert_eq!(err["code"], -32602);
    assert_eq!(
        err["message"],
        "Invalid base64 in file_base64: Invalid symbol 32, offset 3."
    );
    assert!(mcp.fake.requests().is_empty());
}

#[tokio::test]
async fn add_attachment_blank_filename_fails_before_request() {
    let mcp = Mcp::start().await;
    let err = mcp
        .call_err(
            "jira_add_attachment",
            json!({"issue_key": "PROJ-1", "filename": "  ", "file_base64": "aGVsbG8="}),
        )
        .await;
    assert_eq!(err["code"], -32602);
    assert_eq!(err["message"], "filename must not be empty");
    assert!(mcp.fake.requests().is_empty());
}

#[tokio::test]
async fn delete_attachment_returns_ok_on_204() {
    let mcp = Mcp::start().await;
    mcp.fake
        .on_raw("DELETE", "/rest/api/3/attachment/10001", 204, "");

    let out = mcp
        .call("jira_delete_attachment", json!({"attachment_id": "10001"}))
        .await;
    assert_eq!(out, json!({"ok": true}));
    assert_eq!(mcp.fake.only_request().method, "DELETE");
}

#[tokio::test]
async fn delete_attachment_blank_id_and_upstream_404() {
    let mcp = Mcp::start().await;
    let blank = mcp
        .call_err("jira_delete_attachment", json!({"attachment_id": "  "}))
        .await;
    assert_eq!(blank["code"], -32602);
    assert_eq!(blank["message"], "attachment_id must not be empty");
    assert!(mcp.fake.requests().is_empty());

    mcp.fake.on(
        "DELETE",
        "/rest/api/3/attachment/10001",
        404,
        json!({"errorMessages": ["Attachment does not exist"]}),
    );
    let missing = mcp
        .call_err("jira_delete_attachment", json!({"attachment_id": "10001"}))
        .await;
    assert_eq!(
        missing["message"],
        r#"Jira returned 404 Not Found: {"errorMessages":["Attachment does not exist"]}"#
    );
}

// ---- jira_get_attachment_upload_url ----

#[tokio::test]
async fn upload_url_ttl_defaults_and_bounds_are_enforced() {
    let mcp = Mcp::start().await;
    let default = mcp
        .call(
            "jira_get_attachment_upload_url",
            json!({"issue_key": "PROJ-1", "filename": "report.zip"}),
        )
        .await;
    assert_eq!(default["expires_in_seconds"], 600);
    assert_eq!(default["method"], "PUT");
    assert_eq!(default["single_use"], true);
    assert_eq!(default["issue_key"], "PROJ-1");
    assert_eq!(default["filename"], "report.zip");
    let url = default["upload_url"].as_str().expect("upload_url");
    assert!(url.starts_with(&format!("{}/upload/", mcp.base_url)));
    assert_eq!(
        default["curl"],
        format!("curl -sS -X PUT --data-binary @'report.zip' '{url}'")
    );

    for (requested, expected) in [(1, 1), (120, 120), (3600, 3600)] {
        let out = mcp
            .call(
                "jira_get_attachment_upload_url",
                json!({"issue_key": "PROJ-1", "filename": "report.zip", "ttl_seconds": requested}),
            )
            .await;
        assert_eq!(out["expires_in_seconds"], expected, "ttl {requested}");
    }
    for bad in [0, 3601] {
        let err = mcp
            .call_err(
                "jira_get_attachment_upload_url",
                json!({"issue_key": "PROJ-1", "filename": "report.zip", "ttl_seconds": bad}),
            )
            .await;
        assert_eq!(err["code"], -32602);
        assert_eq!(
            err["message"],
            format!("ttl_seconds must be between 1 and 3600, got {bad}")
        );
    }
    assert!(mcp.fake.requests().is_empty());
}

#[tokio::test]
async fn upload_url_trims_key_and_rejects_blank_key() {
    let mcp = Mcp::start().await;
    let out = mcp
        .call(
            "jira_get_attachment_upload_url",
            json!({"issue_key": "  PROJ-1  ", "filename": " report.zip "}),
        )
        .await;
    assert_eq!(out["issue_key"], "PROJ-1");
    assert_eq!(out["filename"], "report.zip");

    let err = mcp
        .call_err(
            "jira_get_attachment_upload_url",
            json!({"issue_key": "   ", "filename": "report.zip"}),
        )
        .await;
    assert_eq!(err["code"], -32602);
    assert_eq!(err["message"], "issue_key and filename must not be empty");
}

// ---- path encoding: each key is one encoded path segment ----

#[tokio::test]
async fn update_fields_encodes_issue_key() {
    let mcp = Mcp::start().await;
    mcp.fake
        .on_raw("PUT", "/rest/api/3/issue/PROJ-1%2F%2E%2E%2Fx", 204, "");
    let out = mcp
        .call(
            "jira_update_fields",
            json!({"issue_key": "PROJ-1/../x", "add_labels": ["qa"]}),
        )
        .await;
    assert_eq!(
        out,
        json!({"ok": true, "issue_key": "PROJ-1/../x", "applied": {"labels_added": ["qa"]}})
    );
    let req = mcp.fake.only_request();
    assert_eq!(req.method, "PUT");
    assert_eq!(req.path, "/rest/api/3/issue/PROJ-1%2F%2E%2E%2Fx");
    assert_eq!(req.query, None);
}

#[tokio::test]
async fn list_project_versions_encodes_project_key() {
    let mcp = Mcp::start().await;
    mcp.fake.on(
        "GET",
        "/rest/api/3/project/PROJ%2F%2E%2E%2Fx/versions",
        200,
        json!([]),
    );
    let out = mcp
        .call(
            "jira_list_project_versions",
            json!({"project_key": "PROJ/../x"}),
        )
        .await;
    assert_eq!(
        out,
        json!({"project_key": "PROJ/../x", "total": 0, "versions": []})
    );
    let req = mcp.fake.only_request();
    assert_eq!(req.method, "GET");
    assert_eq!(req.path, "/rest/api/3/project/PROJ%2F%2E%2E%2Fx/versions");
    assert_eq!(req.query, None);
}

#[tokio::test]
async fn list_issue_links_encodes_issue_key() {
    let mcp = Mcp::start().await;
    mcp.fake.on(
        "GET",
        "/rest/api/3/issue/PROJ-1%2F%2E%2E%2Fx",
        200,
        json!({"fields": {}}),
    );
    let out = mcp
        .call("jira_list_issue_links", json!({"issue_key": "PROJ-1/../x"}))
        .await;
    assert_eq!(
        out,
        json!({"issue_key": "PROJ-1/../x", "total": 0, "links": []})
    );
    let req = mcp.fake.only_request();
    assert_eq!(req.method, "GET");
    assert_eq!(req.path, "/rest/api/3/issue/PROJ-1%2F%2E%2E%2Fx");
    assert_eq!(req.query_pairs(), q(&[("fields", "issuelinks")]));
}

#[tokio::test]
async fn update_comment_encodes_key_and_comment_id() {
    let mcp = Mcp::start().await;
    mcp.fake
        .on_raw("PUT", "/rest/api/3/issue/PROJ-1%2Fx/comment/10042", 204, "");
    let out = mcp
        .call(
            "jira_update_comment",
            json!({"issue_key": "PROJ-1/x", "comment_id": "10042", "comment": "Fixed text"}),
        )
        .await;
    assert_eq!(out, json!({"ok": true}));
    let req = mcp.fake.only_request();
    assert_eq!(req.method, "PUT");
    assert_eq!(req.path, "/rest/api/3/issue/PROJ-1%2Fx/comment/10042");
    assert_eq!(req.query, None);

    let before = mcp.fake.requests().len();
    let err = mcp
        .call_err(
            "jira_update_comment",
            json!({"issue_key": "PROJ-1/x", "comment_id": "10042?notifyUsers=false", "comment": "Fixed text"}),
        )
        .await;
    assert_eq!(err["code"], -32602);
    assert_eq!(
        err["message"],
        r#"comment_id must be a numeric id, got "10042?notifyUsers=false""#
    );
    assert_eq!(mcp.fake.requests().len(), before);
}

#[tokio::test]
async fn delete_comment_encodes_key_and_comment_id() {
    let mcp = Mcp::start().await;
    mcp.fake.on_raw(
        "DELETE",
        "/rest/api/3/issue/PROJ-1%2Fx/comment/10042",
        204,
        "",
    );
    let out = mcp
        .call(
            "jira_delete_comment",
            json!({"issue_key": "PROJ-1/x", "comment_id": "10042"}),
        )
        .await;
    assert_eq!(out, json!({"ok": true}));
    let req = mcp.fake.only_request();
    assert_eq!(req.method, "DELETE");
    assert_eq!(req.path, "/rest/api/3/issue/PROJ-1%2Fx/comment/10042");
    assert_eq!(req.query, None);

    let before = mcp.fake.requests().len();
    let err = mcp
        .call_err(
            "jira_delete_comment",
            json!({"issue_key": "PROJ-1/x", "comment_id": "10042?notifyUsers=false"}),
        )
        .await;
    assert_eq!(err["code"], -32602);
    assert_eq!(
        err["message"],
        r#"comment_id must be a numeric id, got "10042?notifyUsers=false""#
    );
    assert_eq!(mcp.fake.requests().len(), before);
}
