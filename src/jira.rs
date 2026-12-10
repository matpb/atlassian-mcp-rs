use std::collections::HashSet;
use std::time::Duration;

use axum::body::Bytes;
use reqwest::multipart;
use serde_json::{Value, json};

use crate::credentials::AtlassianCredentials;
use crate::error::{ClientError, ClientResult, check_range};
use crate::transport::{self, Http};

const COMMENT_PAGE_SIZE: u32 = 100;
/// The search index lags the sprint add by a few seconds, so the rank step waits on it.
const SPRINT_VISIBILITY_ATTEMPTS: u32 = 20;
const SPRINT_VISIBILITY_PAUSE: Duration = Duration::from_millis(500);

/// Optional fields for `create_issue`; a blank parent or priority counts as not given.
#[derive(Debug, Default, Clone)]
pub struct IssueExtras {
    pub labels: Vec<String>,
    pub fix_versions: Vec<String>,
    pub fix_versions_as_ids: bool,
    pub parent: Option<String>,
    pub priority: Option<String>,
}

/// Changes for `update_fields`; empty lists and a blank parent or priority count as not given.
#[derive(Debug, Default, Clone)]
pub struct FieldChanges {
    pub add_labels: Vec<String>,
    pub remove_labels: Vec<String>,
    pub add_fix_versions: Vec<String>,
    pub remove_fix_versions: Vec<String>,
    pub fix_versions_as_ids: bool,
    pub parent: Option<String>,
    pub priority: Option<String>,
}

/// The link type and the two sides of a planned link, in Jira's own inward/outward terms.
#[derive(Debug, Clone, PartialEq, Eq)]
struct LinkPlan {
    type_name: String,
    relation: String,
    inward_issue: String,
    outward_issue: String,
}

#[derive(Clone)]
pub struct JiraClient {
    http: Http,
    api_root: String,
    agile_root: String,
    software_root: String,
    email: String,
    token: String,
}

impl JiraClient {
    pub fn new(http: Http, creds: &AtlassianCredentials) -> Self {
        Self {
            http,
            api_root: creds.jira_rest_v3_root(),
            agile_root: creds.agile_root(),
            software_root: creds.software_root(),
            email: creds.email.clone(),
            token: creds.api_token.clone(),
        }
    }

    pub async fn get_issue_for_ai(
        &self,
        issue_key: &str,
        include_adf: bool,
    ) -> ClientResult<Value> {
        let key = issue_key.trim();
        if key.is_empty() {
            return Err(ClientError::invalid("issue_key must not be empty"));
        }

        let enc = encode_path_segment(key);
        let issue_url = format!(
            "{}/issue/{}?fields=summary,description,attachment,status",
            self.api_root, enc
        );

        let issue: Value = self.get_json(&issue_url).await?;

        let issue_key_out = issue
            .get("key")
            .and_then(|k| k.as_str())
            .unwrap_or(key)
            .to_string();

        let fields = issue
            .get("fields")
            .and_then(|f| f.as_object())
            .ok_or_else(|| ClientError::upstream("Jira issue response missing fields"))?;

        let summary = fields
            .get("summary")
            .and_then(|s| s.as_str())
            .map(str::to_string);

        let description_raw = fields.get("description").filter(|d| !d.is_null());
        let description = description_raw.and_then(adf_to_plain);
        let description_adf = if include_adf {
            description_raw.cloned()
        } else {
            None
        };

        let status = fields.get("status").map(slim_status);

        let attachments = fields
            .get("attachment")
            .and_then(|a| a.as_array())
            .map(|arr| {
                arr.iter()
                    .filter_map(|a| a.as_object().map(slim_attachment))
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();

        let mut slim_comments: Vec<Value> = Vec::new();
        let mut start_at: u32 = 0;
        loop {
            let page_url = format!(
                "{}/issue/{}/comment?startAt={}&maxResults={}",
                self.api_root, enc, start_at, COMMENT_PAGE_SIZE
            );
            let page: Value = self.get_json(&page_url).await?;
            let comments = page
                .get("comments")
                .and_then(|c| c.as_array())
                .cloned()
                .unwrap_or_default();
            let total = page.get("total").and_then(|t| t.as_u64());
            let batch_len = comments.len() as u32;

            for c in comments {
                if let Some(obj) = c.as_object() {
                    slim_comments.push(slim_comment(obj, include_adf));
                }
            }

            if batch_len == 0 {
                break;
            }

            let fetched = u64::from(start_at) + u64::from(batch_len);
            match total {
                Some(t) if fetched >= t => break,
                None if batch_len < COMMENT_PAGE_SIZE => break,
                _ => {}
            }

            start_at += batch_len;
        }

        let mut out = json!({
            "key": issue_key_out,
            "summary": summary,
            "description": description,
            "status": status,
            "attachments": attachments,
            "comments": {
                "total": slim_comments.len(),
                "comments": slim_comments,
            },
        });
        if include_adf && let Some(obj) = out.as_object_mut() {
            obj.insert(
                "description_adf".into(),
                description_adf.unwrap_or(Value::Null),
            );
        }

        Ok(out)
    }

    pub async fn add_comment_with_body(&self, issue_key: &str, body: Value) -> ClientResult<Value> {
        let key = issue_key.trim();
        if key.is_empty() {
            return Err(ClientError::invalid("issue_key must not be empty"));
        }

        let url = format!(
            "{}/issue/{}/comment",
            self.api_root,
            encode_path_segment(key)
        );
        let payload = json!({ "body": body });

        self.post_json(&url, &payload).await
    }

    /// Replace a comment's body (`PUT /rest/api/3/issue/{key}/comment/{id}`); `notify` false sends `notifyUsers=false`.
    pub async fn update_comment(
        &self,
        issue_key: &str,
        comment_id: &str,
        body: Value,
        notify: bool,
    ) -> ClientResult<Value> {
        let key = path_key("issue_key", issue_key)?;
        let id = numeric_id("comment_id", comment_id)?;

        let mut url = format!(
            "{}/issue/{}/comment/{}",
            self.api_root,
            encode_path_segment(key),
            encode_path_segment(id)
        );
        if !notify {
            url.push_str("?notifyUsers=false");
        }
        let reply = self.put_json(&url, &json!({ "body": body })).await?;

        // put_json answers {"ok": true} to an empty body; that is not a comment.
        if reply == json!({ "ok": true }) {
            return Ok(reply);
        }
        if let Some(obj) = reply.as_object() {
            return Ok(slim_comment(obj, false));
        }
        Ok(reply)
    }

    /// Delete a comment (`DELETE /rest/api/3/issue/{key}/comment/{id}`); Jira offers no notify option here.
    pub async fn delete_comment(&self, issue_key: &str, comment_id: &str) -> ClientResult<Value> {
        let key = path_key("issue_key", issue_key)?;
        let id = numeric_id("comment_id", comment_id)?;

        let url = format!(
            "{}/issue/{}/comment/{}",
            self.api_root,
            encode_path_segment(key),
            encode_path_segment(id)
        );
        let req = self
            .http
            .delete(&url)
            .basic_auth(&self.email, Some(&self.token));
        self.send(req).await?;

        Ok(json!({ "ok": true }))
    }

    pub async fn update_description_with_adf(
        &self,
        issue_key: &str,
        description: Value,
    ) -> ClientResult<Value> {
        let key = issue_key.trim();
        if key.is_empty() {
            return Err(ClientError::invalid("issue_key must not be empty"));
        }

        let url = format!("{}/issue/{}", self.api_root, encode_path_segment(key));
        let payload = json!({
            "fields": {
                "description": description
            }
        });

        self.put_json(&url, &payload).await
    }

    /// Replace the issue summary (`PUT /rest/api/3/issue/{key}`).
    pub async fn update_summary(&self, issue_key: &str, summary: &str) -> ClientResult<Value> {
        let key = issue_key.trim();
        if key.is_empty() {
            return Err(ClientError::invalid("issue_key must not be empty"));
        }

        let url = format!("{}/issue/{}", self.api_root, encode_path_segment(key));
        let payload = summary_payload(summary)?;

        self.put_json(&url, &payload).await
    }

    /// Add or remove labels and fix versions, and set parent or priority (`PUT /rest/api/3/issue/{key}`).
    pub async fn update_fields(
        &self,
        issue_key: &str,
        changes: &FieldChanges,
    ) -> ClientResult<Value> {
        let key = path_key("issue_key", issue_key)?;
        let (payload, applied) = update_fields_payload(changes)?;

        let url = format!("{}/issue/{}", self.api_root, encode_path_segment(key));
        self.put_json(&url, &payload).await?;

        Ok(json!({ "ok": true, "issue_key": key, "applied": applied }))
    }

    /// List a project's versions (`GET /rest/api/3/project/{key}/versions`), slimmed for an agent.
    pub async fn list_project_versions(
        &self,
        project_key: &str,
        unreleased_only: bool,
    ) -> ClientResult<Value> {
        let key = path_key("project_key", project_key)?;

        let url = format!(
            "{}/project/{}/versions",
            self.api_root,
            encode_path_segment(key)
        );
        let raw: Value = self.get_json(&url).await?;
        let list = raw.as_array().ok_or_else(|| {
            ClientError::upstream("Jira project versions response was not a list")
        })?;

        let is_open = |v: &&Value| {
            v.get("released").and_then(Value::as_bool) != Some(true)
                && v.get("archived").and_then(Value::as_bool) != Some(true)
        };
        let versions: Vec<Value> = list
            .iter()
            .filter(|v| !unreleased_only || is_open(v))
            .map(slim_version)
            .collect();

        Ok(json!({
            "project_key": key,
            "total": versions.len(),
            "versions": versions,
        }))
    }

    /// List the site's issue link types (`GET /rest/api/3/issueLinkType`), slimmed.
    pub async fn list_link_types(&self) -> ClientResult<Value> {
        let url = format!("{}/issueLinkType", self.api_root);
        let raw: Value = self.get_json(&url).await?;
        let types: Vec<Value> = link_types_from(&raw)?.iter().map(slim_link_type).collect();

        Ok(json!({ "link_types": types }))
    }

    /// Link two issues (`POST /rest/api/3/issueLink`). The relation phrase decides which side is inward.
    pub async fn link_issues(
        &self,
        issue_key: &str,
        relation: &str,
        other_issue_key: &str,
        link_type: Option<&str>,
    ) -> ClientResult<Value> {
        let key = issue_key.trim();
        if key.is_empty() {
            return Err(ClientError::invalid("issue_key must not be empty"));
        }
        let relation = relation.trim();
        if relation.is_empty() {
            return Err(ClientError::invalid("relation must not be empty"));
        }
        let other = other_issue_key.trim();
        if other.is_empty() {
            return Err(ClientError::invalid("other_issue_key must not be empty"));
        }
        if key.eq_ignore_ascii_case(other) {
            return Err(ClientError::invalid(format!(
                "issue_key and other_issue_key are the same issue ({key}); a link needs two issues"
            )));
        }
        let link_type = link_type.map(str::trim).filter(|s| !s.is_empty());

        let types_url = format!("{}/issueLinkType", self.api_root);
        let raw: Value = self.get_json(&types_url).await?;
        let types = link_types_from(&raw)?;
        let plan = plan_link(&types, key, relation, other, link_type)?;

        let url = format!("{}/issueLink", self.api_root);
        self.post_json_no_content(&url, &link_payload(&plan))
            .await?;

        Ok(json!({
            "ok": true,
            "link_type": plan.type_name,
            "statement": format!("{key} {} {other}", plan.relation),
        }))
    }

    /// List an issue's links, each read from this issue's side (`GET /rest/api/3/issue/{key}?fields=issuelinks`).
    pub async fn list_issue_links(&self, issue_key: &str) -> ClientResult<Value> {
        let key = path_key("issue_key", issue_key)?;

        let url = format!(
            "{}/issue/{}?fields=issuelinks",
            self.api_root,
            encode_path_segment(key)
        );
        let raw: Value = self.get_json(&url).await?;
        let key_out = raw.get("key").and_then(Value::as_str).unwrap_or(key);
        let links: Vec<Value> = raw
            .get("fields")
            .and_then(|f| f.get("issuelinks"))
            .and_then(Value::as_array)
            .map(|entries| {
                entries
                    .iter()
                    .filter_map(|entry| slim_issue_link(key_out, entry))
                    .collect()
            })
            .unwrap_or_default();

        Ok(json!({
            "issue_key": key_out,
            "total": links.len(),
            "links": links,
        }))
    }

    /// Delete one issue link (`DELETE /rest/api/3/issueLink/{id}`).
    pub async fn delete_issue_link(&self, link_id: &str) -> ClientResult<Value> {
        let id = numeric_id("link_id", link_id)?;

        let url = format!("{}/issueLink/{}", self.api_root, encode_path_segment(id));
        let req = self
            .http
            .delete(&url)
            .basic_auth(&self.email, Some(&self.token));
        self.send(req).await?;

        Ok(json!({ "ok": true }))
    }

    /// Create a Jira issue (`POST /rest/api/3/issue`). Description is omitted when `None`.
    pub async fn create_issue(
        &self,
        project_key: &str,
        issue_type_name: &str,
        summary: &str,
        description: Option<Value>,
        extras: &IssueExtras,
    ) -> ClientResult<Value> {
        let project_key = project_key.trim();
        if project_key.is_empty() {
            return Err(ClientError::invalid("project_key must not be empty"));
        }
        let issue_type_name = issue_type_name.trim();
        if issue_type_name.is_empty() {
            return Err(ClientError::invalid("issue_type must not be empty"));
        }
        let summary = summary.trim();
        if summary.is_empty() {
            return Err(ClientError::invalid("summary must not be empty"));
        }

        let url = format!("{}/issue", self.api_root);
        let mut fields = serde_json::Map::new();
        fields.insert("project".into(), json!({ "key": project_key }));
        fields.insert("issuetype".into(), json!({ "name": issue_type_name }));
        fields.insert("summary".into(), json!(summary));
        if let Some(desc) = description {
            fields.insert("description".into(), desc);
        }
        add_issue_extras(&mut fields, extras)?;

        let payload = json!({ "fields": Value::Object(fields) });
        self.post_json(&url, &payload).await
    }

    /// Search issues with JQL via `POST /rest/api/3/search/jql` (replaces removed GET `/search`).
    /// Paginates with `nextPageToken` so `start_at` still works; `fields` or `next_page_token` make one cursor-mode call.
    pub async fn search_jql(
        &self,
        jql: &str,
        max_results: u32,
        start_at: u32,
        fields: Option<&[String]>,
        next_page_token: Option<&str>,
    ) -> ClientResult<Value> {
        let jql = jql.trim();
        if jql.is_empty() {
            return Err(ClientError::invalid("jql must not be empty"));
        }
        check_range("max_results", u64::from(max_results), 1, 100)?;
        let max = max_results;
        let url = format!("{}/search/jql", self.api_root);

        if fields.is_some() || next_page_token.is_some() {
            check_cursor_start_at(start_at)?;
            let body = search_jql_cursor_body(jql, max, fields, next_page_token)?;
            let raw = self
                .post_json(&url, &body)
                .await
                .map_err(|e| e.context("Jira search/jql failed: "))?;
            return Ok(shape_cursor_response(&raw, max, fields.is_some()));
        }

        const PAGE_SIZE: u32 = 100;
        const MAX_PAGES: u32 = 50;

        let mut collected: Vec<Value> = Vec::new();
        let mut next_cursor: Option<String> = None;
        let mut global_index: u32 = 0;
        let mut pages = 0u32;
        let mut last_raw: Option<Value> = None;

        while collected.len() < max as usize && pages < MAX_PAGES {
            pages += 1;
            // Skipped issues count toward start_at, so ask for the rest of the window only.
            let page_max = start_at
                .saturating_add(max)
                .saturating_sub(global_index)
                .clamp(1, PAGE_SIZE);
            let mut body = serde_json::Map::new();
            body.insert("jql".into(), json!(jql));
            body.insert("maxResults".into(), json!(page_max));
            body.insert(
                "fields".into(),
                json!(vec![
                    "key",
                    "summary",
                    "status",
                    "issuetype",
                    "assignee",
                    "updated"
                ]),
            );
            if let Some(ref t) = next_cursor {
                body.insert("nextPageToken".into(), json!(t));
            }

            let raw = self
                .post_json(&url, &Value::Object(body))
                .await
                .map_err(|e| e.context("Jira search/jql failed: "))?;

            let issues = raw
                .get("issues")
                .and_then(|i| i.as_array())
                .cloned()
                .unwrap_or_default();

            if issues.is_empty() {
                last_raw = Some(raw);
                break;
            }

            for issue in issues {
                if global_index >= start_at
                    && collected.len() < max as usize
                    && let Some(obj) = issue.as_object()
                {
                    collected.push(slim_search_issue(obj));
                }
                global_index += 1;
            }

            let is_last = raw.get("isLast").and_then(|v| v.as_bool()).unwrap_or(true);
            next_cursor = raw
                .get("nextPageToken")
                .and_then(|t| t.as_str())
                .map(str::to_string);

            last_raw = Some(raw);

            if collected.len() >= max as usize || is_last {
                break;
            }
            if next_cursor.is_none() {
                break;
            }
        }

        let last = last_raw.unwrap_or(json!({}));
        let total = last
            .get("total")
            .cloned()
            .or_else(|| last.get("totalIssueCount").cloned());

        let is_last_out = last.get("isLast").and_then(|v| v.as_bool()).unwrap_or(true);
        let next_out = last
            .get("nextPageToken")
            .and_then(|t| t.as_str())
            .map(str::to_string);

        Ok(json!({
            "startAt": start_at,
            "maxResults": max,
            "total": total,
            "issues": collected,
            "isLast": is_last_out,
            "nextPageToken": next_out,
        }))
    }

    /// List Jira Agile boards, optionally filtered to one project. GET /rest/agile/1.0/board.
    pub async fn list_boards(
        &self,
        project_key: Option<&str>,
        max_results: u32,
        start_at: u32,
    ) -> ClientResult<Value> {
        check_range("max_results", u64::from(max_results), 1, 50)?;
        let max = max_results;
        let mut url = format!(
            "{}/board?maxResults={}&startAt={}",
            self.agile_root, max, start_at
        );
        if let Some(pk) = project_key {
            let pk = pk.trim();
            if !pk.is_empty() {
                url.push_str(&format!("&projectKeyOrId={}", encode_path_segment(pk)));
            }
        }
        self.get_json(&url).await
    }

    /// Pages a board's `issue` or `backlog` list on the software API; the `issue` list also includes backlog issues.
    /// Returns (issues, truncated): truncated means MAX_PAGES ended paging while more pages were left.
    pub async fn paginate_board_endpoint(
        &self,
        board_id: u64,
        endpoint: &str,
        jql: Option<&str>,
    ) -> ClientResult<(Vec<Value>, bool)> {
        const PAGE_SIZE: u32 = 100;
        const MAX_PAGES: u32 = 50;

        let mut collected: Vec<Value> = Vec::new();
        let mut next_token: Option<String> = None;
        let mut more = false;

        for _ in 0..MAX_PAGES {
            let mut url = format!(
                "{}/board/{}/{}?maxResults={}&fields=key,summary,status,issuetype,assignee,updated",
                self.software_root, board_id, endpoint, PAGE_SIZE
            );
            if let Some(j) = jql {
                url.push_str(&format!("&jql={}", encode_path_segment(j)));
            }
            if let Some(token) = &next_token {
                url.push_str(&format!("&nextPageToken={}", encode_path_segment(token)));
            }

            let raw: Value = self.get_json(&url).await?;
            let issues = raw
                .get("issues")
                .and_then(|i| i.as_array())
                .cloned()
                .unwrap_or_default();
            let page_len = issues.len();
            collected.extend(issues);

            let is_last = raw.get("isLast").and_then(Value::as_bool).unwrap_or(false);
            let token = raw
                .get("nextPageToken")
                .and_then(Value::as_str)
                .filter(|t| !t.is_empty())
                .map(str::to_string);
            more = !is_last && page_len > 0 && token.is_some();
            next_token = token;
            if !more {
                break;
            }
        }

        Ok((collected, more))
    }

    /// Move issues from the backlog onto a board. POST /rest/agile/1.0/board/{id}/issue. 204 on success.
    pub async fn move_issues_to_board(
        &self,
        board_id: u64,
        issue_keys: &[String],
    ) -> ClientResult<Value> {
        let url = format!("{}/board/{}/issue", self.agile_root, board_id);
        let payload = json!({ "issues": issue_keys });
        self.post_json_no_content(&url, &payload).await
    }

    /// Move issues from a board into its backlog. Board-scoped POST only; the boardless
    /// `/backlog/issue` endpoint is scrum-only.
    pub async fn move_issues_to_backlog(
        &self,
        board_id: u64,
        issue_keys: &[String],
    ) -> ClientResult<Value> {
        let url = format!("{}/backlog/{}/issue", self.agile_root, board_id);
        let payload = json!({ "issues": issue_keys });
        self.post_json_no_content(&url, &payload).await
    }

    /// List a board's sprints. GET /rest/agile/1.0/board/{id}/sprint. `states` is validated by the caller.
    pub async fn list_sprints(
        &self,
        board_id: u64,
        states: &str,
        max_results: u32,
        start_at: u32,
    ) -> ClientResult<Value> {
        check_range("max_results", u64::from(max_results), 1, 50)?;
        let url = format!(
            "{}/board/{}/sprint?state={}&maxResults={}&startAt={}",
            self.agile_root, board_id, states, max_results, start_at
        );
        self.get_json(&url).await
    }

    /// Add issues to a sprint. POST /rest/agile/1.0/sprint/{id}/issue. 204 on success.
    pub async fn move_issues_to_sprint(
        &self,
        sprint_id: u64,
        issue_keys: &[String],
    ) -> ClientResult<Value> {
        let url = format!("{}/sprint/{}/issue", self.agile_root, sprint_id);
        let payload = json!({ "issues": issue_keys });
        self.post_json_no_content(&url, &payload).await
    }

    /// Key of the last-ranked issue in the sprint that is not one of `exclude`, or None.
    /// Uses POST /rest/api/3/search/jql (the agile sprint-issue GET is being removed).
    pub async fn last_ranked_sprint_issue(
        &self,
        sprint_id: u64,
        exclude: &[String],
    ) -> ClientResult<Option<String>> {
        let url = format!("{}/search/jql", self.api_root);
        let body = json!({
            "jql": last_issue_jql(sprint_id, exclude),
            "maxResults": 1,
            "fields": ["key"]
        });
        let raw: Value = self.post_json(&url, &body).await?;
        let issues = raw
            .get("issues")
            .and_then(Value::as_array)
            .ok_or_else(|| ClientError::upstream("Jira sprint issue response missing issues"))?;
        let Some(first) = issues.first() else {
            return Ok(None);
        };
        let key = first
            .get("key")
            .and_then(Value::as_str)
            .ok_or_else(|| ClientError::upstream("Jira sprint issue response missing key"))?;
        Ok(Some(key.to_string()))
    }

    /// Polls the search index until the sprint's bottom issue is `key` (ASCII case ignored, or the
    /// issue id). Up to 20 polls, 500 ms apart; Ok(false) when it never shows.
    pub async fn wait_until_sprint_ends_with(
        &self,
        sprint_id: u64,
        key: &str,
    ) -> ClientResult<bool> {
        let url = format!("{}/search/jql", self.api_root);
        let body = json!({
            "jql": sprint_bottom_jql(sprint_id),
            "maxResults": 1,
            "fields": ["key"]
        });
        for attempt in 1..=SPRINT_VISIBILITY_ATTEMPTS {
            let raw: Value = self.post_json(&url, &body).await?;
            let issues = raw.get("issues").and_then(Value::as_array).ok_or_else(|| {
                ClientError::upstream("Jira sprint issue response missing issues")
            })?;
            if issues.first().is_some_and(|top| issue_matches(top, key)) {
                return Ok(true);
            }
            if attempt < SPRINT_VISIBILITY_ATTEMPTS {
                self.http.pause(SPRINT_VISIBILITY_PAUSE).await;
            }
        }
        Ok(false)
    }

    /// Rank issues right after `after`, in the order given. PUT /rest/agile/1.0/issue/rank.
    /// A 207 reply lists per-issue entries; any entry outside 2xx fails the call.
    pub async fn rank_issues_after(&self, issue_keys: &[String], after: &str) -> ClientResult<()> {
        let url = format!("{}/issue/rank", self.agile_root);
        let payload = json!({ "issues": issue_keys, "rankAfterIssue": after });
        let req = self
            .http
            .put(&url)
            .basic_auth(&self.email, Some(&self.token))
            .header("Accept", "application/json")
            .header("Content-Type", "application/json")
            .json(&payload);
        let bytes = self.send(req).await?;
        if bytes.is_empty() {
            return Ok(());
        }
        let reply: Value = serde_json::from_slice(&bytes)
            .map_err(|e| ClientError::upstream(format!("Invalid JSON from Jira: {e}")))?;
        let failed: Vec<String> = reply
            .get("entries")
            .and_then(Value::as_array)
            .map(|entries| entries.iter().filter_map(failed_rank_entry).collect())
            .unwrap_or_default();
        if failed.is_empty() {
            return Ok(());
        }
        Err(ClientError::upstream(format!(
            "Jira could not rank {}",
            failed.join(", ")
        )))
    }

    /// Search for Jira users by name or email. Returns accountId (needed for ADF mentions), displayName, emailAddress, and active status.
    pub async fn search_users(&self, query: &str, max_results: u32) -> ClientResult<Value> {
        let query = query.trim();
        if query.is_empty() {
            return Err(ClientError::invalid("query must not be empty"));
        }

        check_range("max_results", u64::from(max_results), 1, 50)?;
        let url = format!("{}/user/search", self.api_root);
        let req = self
            .http
            .get(&url)
            .basic_auth(&self.email, Some(&self.token))
            .header("Accept", "application/json")
            .query(&[("query", query), ("maxResults", &max_results.to_string())]);
        let bytes = self.send(req).await?;

        let users: Value = serde_json::from_slice(&bytes)
            .map_err(|e| ClientError::upstream(format!("Invalid JSON from Jira: {e}")))?;

        let slimmed = users
            .as_array()
            .map(|arr| {
                arr.iter()
                    .filter_map(|u| {
                        let obj = u.as_object()?;
                        Some(json!({
                            "accountId": obj.get("accountId")?,
                            "displayName": obj.get("displayName").unwrap_or(&Value::Null),
                            "emailAddress": obj.get("emailAddress").unwrap_or(&Value::Null),
                            "active": obj.get("active").unwrap_or(&Value::Null),
                        }))
                    })
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();

        Ok(json!({
            "users": slimmed,
            "total": slimmed.len(),
        }))
    }

    /// List attachments on a Jira issue.
    pub async fn list_attachments(&self, issue_key: &str) -> ClientResult<Value> {
        let key = issue_key.trim();
        if key.is_empty() {
            return Err(ClientError::invalid("issue_key must not be empty"));
        }

        let url = format!(
            "{}/issue/{}?fields=attachment",
            self.api_root,
            encode_path_segment(key)
        );
        let issue: Value = self.get_json(&url).await?;

        let attachments = issue
            .get("fields")
            .and_then(|f| f.get("attachment"))
            .and_then(|a| a.as_array())
            .map(|arr| {
                arr.iter()
                    .filter_map(|a| a.as_object().map(slim_attachment))
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();

        Ok(json!({
            "key": key,
            "attachments": attachments,
            "total": attachments.len(),
        }))
    }

    /// Upload a file attachment to a Jira issue. File content is provided as raw bytes.
    pub async fn add_attachment(
        &self,
        issue_key: &str,
        filename: &str,
        file_bytes: Vec<u8>,
    ) -> ClientResult<Value> {
        let key = issue_key.trim();
        if key.is_empty() {
            return Err(ClientError::invalid("issue_key must not be empty"));
        }
        let filename = filename.trim();
        if filename.is_empty() {
            return Err(ClientError::invalid("filename must not be empty"));
        }

        let url = format!(
            "{}/issue/{}/attachments",
            self.api_root,
            encode_path_segment(key)
        );

        // A multipart body cannot be cloned, so the form is rebuilt for every attempt; the bytes are shared.
        let file = Bytes::from(file_bytes);
        let size = file.len() as u64;
        let reply = self
            .http
            .send_rebuilt(transport::JIRA_UPLOAD, || {
                let part = multipart::Part::stream_with_length(file.clone(), size)
                    .file_name(filename.to_string())
                    .mime_str("application/octet-stream")
                    .map_err(|e| ClientError::upstream(format!("Invalid MIME type: {e}")))?;
                Ok(self
                    .http
                    .post(&url)
                    .basic_auth(&self.email, Some(&self.token))
                    .header("Accept", "application/json")
                    .header("X-Atlassian-Token", "no-check")
                    .multipart(multipart::Form::new().part("file", part)))
            })
            .await?;
        check_login(&reply.headers)?;
        let bytes = reply.success()?;

        let attachments: Value = serde_json::from_slice(&bytes)
            .map_err(|e| ClientError::upstream(format!("Invalid JSON from Jira: {e}")))?;

        // Jira returns an array of created attachments; slim them down
        let slimmed = attachments
            .as_array()
            .map(|arr| {
                arr.iter()
                    .filter_map(|a| a.as_object().map(slim_attachment))
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();

        Ok(json!({
            "ok": true,
            "attachments": slimmed,
        }))
    }

    /// Delete a Jira attachment by its ID.
    pub async fn delete_attachment(&self, attachment_id: &str) -> ClientResult<Value> {
        let id = attachment_id.trim();
        if id.is_empty() {
            return Err(ClientError::invalid("attachment_id must not be empty"));
        }

        let url = format!("{}/attachment/{}", self.api_root, encode_path_segment(id));

        let req = self
            .http
            .delete(&url)
            .basic_auth(&self.email, Some(&self.token));
        self.send(req).await?;

        Ok(json!({ "ok": true }))
    }

    /// List available transitions for a Jira issue.
    pub async fn get_transitions(&self, issue_key: &str) -> ClientResult<Value> {
        let key = issue_key.trim();
        if key.is_empty() {
            return Err(ClientError::invalid("issue_key must not be empty"));
        }

        let url = format!(
            "{}/issue/{}/transitions",
            self.api_root,
            encode_path_segment(key)
        );
        let raw: Value = self.get_json(&url).await?;

        let transitions = raw
            .get("transitions")
            .and_then(|t| t.as_array())
            .map(|arr| {
                arr.iter()
                    .filter_map(|t| {
                        let obj = t.as_object()?;
                        Some(json!({
                            "id": obj.get("id").and_then(|x| x.as_str()),
                            "name": obj.get("name").and_then(|x| x.as_str()),
                            "to": obj.get("to").map(slim_status),
                        }))
                    })
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();

        Ok(json!({
            "key": key,
            "transitions": transitions,
        }))
    }

    /// Fetch an issue's change history (`GET /rest/api/3/issue/{key}/changelog`).
    /// `field` filters to one changed field name (e.g. `status`); `None` returns every change.
    pub async fn get_changelog(
        &self,
        issue_key: &str,
        field: Option<&str>,
        max_results: u32,
        start_at: u32,
    ) -> ClientResult<Value> {
        let key = issue_key.trim();
        if key.is_empty() {
            return Err(ClientError::invalid("issue_key must not be empty"));
        }
        check_range("max_results", u64::from(max_results), 1, 100)?;
        let max = max_results as usize;
        let field_filter = field.map(|f| f.trim().to_ascii_lowercase());

        const PAGE_SIZE: u32 = 100;
        const MAX_PAGES: u32 = 50;

        let mut collected: Vec<Value> = Vec::new();
        // Raw changelog entries walked, filtered-out ones included, so the resume cursor stays exact.
        let mut consumed: u32 = 0;
        let mut pages = 0u32;
        let mut total: Option<u64> = None;
        let mut exhausted = false;

        'pages: while collected.len() < max && pages < MAX_PAGES {
            pages += 1;
            let url = format!(
                "{}/issue/{}/changelog?startAt={}&maxResults={}",
                self.api_root,
                encode_path_segment(key),
                start_at.saturating_add(consumed),
                PAGE_SIZE
            );
            let raw: Value = self.get_json(&url).await?;

            if total.is_none() {
                total = raw.get("total").and_then(|t| t.as_u64());
            }

            let values = raw
                .get("values")
                .and_then(|v| v.as_array())
                .cloned()
                .unwrap_or_default();
            let page_len = values.len() as u32;

            if page_len == 0 {
                exhausted = true;
                break;
            }

            for entry in &values {
                consumed += 1;
                let Some(obj) = entry.as_object() else {
                    continue;
                };
                let items = obj
                    .get("items")
                    .and_then(|i| i.as_array())
                    .map(|arr| {
                        arr.iter()
                            .filter(|it| match &field_filter {
                                None => true,
                                Some(want) => it
                                    .get("field")
                                    .and_then(|f| f.as_str())
                                    .is_some_and(|f| f.to_ascii_lowercase() == *want),
                            })
                            .map(slim_change_item)
                            .collect::<Vec<_>>()
                    })
                    .unwrap_or_default();

                if !items.is_empty() {
                    collected.push(json!({
                        "id": obj.get("id").and_then(|x| x.as_str()),
                        "author": obj.get("author").map(slim_user).unwrap_or(Value::Null),
                        "created": obj.get("created").and_then(|x| x.as_str()),
                        "items": items,
                    }));
                }

                if collected.len() >= max {
                    break 'pages;
                }
            }

            let is_last = raw
                .get("isLast")
                .and_then(|l| l.as_bool())
                .unwrap_or(page_len < PAGE_SIZE);
            if is_last {
                exhausted = true;
                break;
            }
        }

        Ok(json!({
            "key": key,
            "field": field_filter,
            "total_changes": total,
            "returned": collected.len(),
            "next_start_at": if exhausted { Value::Null } else { json!(start_at.saturating_add(consumed)) },
            "history": collected,
        }))
    }

    /// Set the assignee for a Jira issue. `account_id`:
    /// - `Some("<accountId>")` assigns that user
    /// - `Some("-1")` uses the project's default assignee
    /// - `None` unassigns the issue (sends `null`)
    pub async fn set_assignee(
        &self,
        issue_key: &str,
        account_id: Option<&str>,
    ) -> ClientResult<Value> {
        let key = issue_key.trim();
        if key.is_empty() {
            return Err(ClientError::invalid("issue_key must not be empty"));
        }

        let url = format!(
            "{}/issue/{}/assignee",
            self.api_root,
            encode_path_segment(key)
        );
        let account_value = match account_id.map(str::trim) {
            None | Some("") => Value::Null,
            Some(id) => Value::String(id.to_string()),
        };
        let payload = json!({ "accountId": account_value });

        self.put_json(&url, &payload).await
    }

    /// Transition a Jira issue to a new status.
    pub async fn transition_issue(
        &self,
        issue_key: &str,
        transition_id: &str,
    ) -> ClientResult<Value> {
        let key = issue_key.trim();
        if key.is_empty() {
            return Err(ClientError::invalid("issue_key must not be empty"));
        }
        let tid = transition_id.trim();
        if tid.is_empty() {
            return Err(ClientError::invalid("transition_id must not be empty"));
        }

        let url = format!(
            "{}/issue/{}/transitions",
            self.api_root,
            encode_path_segment(key)
        );
        let payload = json!({
            "transition": { "id": tid }
        });

        self.post_json_no_content(&url, &payload).await
    }

    /// Every JSON request to Jira: the shared retry path, then the login check, then the status check.
    async fn send(&self, req: reqwest::RequestBuilder) -> ClientResult<Bytes> {
        let reply = self.http.send(transport::JIRA, req).await?;
        check_login(&reply.headers)?;
        reply.success()
    }

    /// POST that accepts 204 No Content (used by transitions endpoint).
    async fn post_json_no_content(&self, url: &str, payload: &Value) -> ClientResult<Value> {
        let req = self
            .http
            .post(url)
            .basic_auth(&self.email, Some(&self.token))
            .header("Accept", "application/json")
            .header("Content-Type", "application/json")
            .json(payload);
        let bytes = self.send(req).await?;

        if bytes.is_empty() {
            return Ok(json!({ "ok": true }));
        }

        serde_json::from_slice(&bytes)
            .map_err(|e| ClientError::upstream(format!("Invalid JSON from Jira: {e}")))
    }

    async fn get_json(&self, url: &str) -> ClientResult<Value> {
        let req = self
            .http
            .get(url)
            .basic_auth(&self.email, Some(&self.token))
            .header("Accept", "application/json");
        let bytes = self.send(req).await?;

        serde_json::from_slice(&bytes)
            .map_err(|e| ClientError::upstream(format!("Invalid JSON from Jira: {e}")))
    }

    async fn post_json(&self, url: &str, payload: &Value) -> ClientResult<Value> {
        let req = self
            .http
            .post(url)
            .basic_auth(&self.email, Some(&self.token))
            .header("Accept", "application/json")
            .header("Content-Type", "application/json")
            .json(payload);
        let bytes = self.send(req).await?;

        serde_json::from_slice(&bytes)
            .map_err(|e| ClientError::upstream(format!("Invalid JSON from Jira: {e}")))
    }

    async fn put_json(&self, url: &str, payload: &Value) -> ClientResult<Value> {
        let req = self
            .http
            .put(url)
            .basic_auth(&self.email, Some(&self.token))
            .header("Accept", "application/json")
            .header("Content-Type", "application/json")
            .json(payload);
        let bytes = self.send(req).await?;

        // PUT may return empty body on success
        if bytes.is_empty() {
            return Ok(json!({ "ok": true }));
        }

        serde_json::from_slice(&bytes)
            .map_err(|e| ClientError::upstream(format!("Invalid JSON from Jira: {e}")))
    }
}

pub(crate) fn slim_search_issue(issue: &serde_json::Map<String, Value>) -> Value {
    let fields = issue.get("fields").and_then(|f| f.as_object());
    json!({
        "key": issue.get("key").and_then(|k| k.as_str()),
        "summary": fields.and_then(|f| f.get("summary")).and_then(|s| s.as_str()),
        "status": fields.and_then(|f| f.get("status")).map(slim_status),
        "issuetype": fields.and_then(|f| f.get("issuetype")).and_then(|t| t.as_object()).map(|t| {
            json!({
                "name": t.get("name").and_then(|n| n.as_str()),
            })
        }),
        "assignee": fields.and_then(|f| f.get("assignee")).map(slim_user),
        "updated": fields.and_then(|f| f.get("updated")).and_then(|u| u.as_str()),
    })
}

/// Request body for one cursor-mode `search/jql` call; `fields` defaults to the slim field list.
fn search_jql_cursor_body(
    jql: &str,
    max: u32,
    fields: Option<&[String]>,
    token: Option<&str>,
) -> ClientResult<Value> {
    let fields: Vec<String> = match fields {
        None => [
            "key",
            "summary",
            "status",
            "issuetype",
            "assignee",
            "updated",
        ]
        .iter()
        .map(|f| f.to_string())
        .collect(),
        Some(list) => {
            let kept: Vec<String> = list
                .iter()
                .map(|f| f.trim())
                .filter(|f| !f.is_empty())
                .map(str::to_string)
                .collect();
            if kept.is_empty() {
                return Err(ClientError::invalid("fields must list at least one field"));
            }
            kept
        }
    };
    let mut body = json!({
        "jql": jql,
        "maxResults": max,
        "fields": fields,
    });
    if let Some(t) = token.filter(|t| !t.trim().is_empty()) {
        body["nextPageToken"] = json!(t);
    }
    Ok(body)
}

/// Jira answers bad credentials with 200, 401 or 404 and sets `X-Seraph-LoginReason`.
fn login_failure(reason: Option<&str>) -> Option<String> {
    match reason {
        Some(r) if r.contains("AUTHENTICATED_FAILED") || r.contains("AUTHENTICATION_DENIED") => {
            Some(format!(
                "Jira returned 401 Unauthorized: X-Seraph-LoginReason {r} (check email and API token)"
            ))
        }
        _ => None,
    }
}

/// Runs before the status check, so a failed login is never reported as a missing issue.
fn check_login(headers: &reqwest::header::HeaderMap) -> ClientResult<()> {
    let reason = headers
        .get("X-Seraph-LoginReason")
        .and_then(|v| v.to_str().ok());
    match login_failure(reason) {
        Some(err) => Err(ClientError::upstream(err)),
        None => Ok(()),
    }
}

/// Cursor mode pages by `nextPageToken` only, so `start_at` must be 0.
fn check_cursor_start_at(start_at: u32) -> ClientResult<()> {
    if start_at > 0 {
        return Err(ClientError::invalid(
            "start_at cannot be combined with fields or next_page_token; page with next_page_token",
        ));
    }
    Ok(())
}

/// Shapes one cursor-mode response; `raw_issues` keeps Jira's issue objects untouched.
fn shape_cursor_response(raw: &Value, max: u32, raw_issues: bool) -> Value {
    let issues: Vec<Value> = raw
        .get("issues")
        .and_then(Value::as_array)
        .map(|items| {
            if raw_issues {
                items.clone()
            } else {
                items
                    .iter()
                    .filter_map(|i| i.as_object().map(slim_search_issue))
                    .collect()
            }
        })
        .unwrap_or_default();
    let total = raw
        .get("total")
        .cloned()
        .or_else(|| raw.get("totalIssueCount").cloned());
    json!({
        "startAt": 0,
        "maxResults": max,
        "total": total,
        "issues": issues,
        "isLast": raw.get("isLast").and_then(Value::as_bool).unwrap_or(true),
        "nextPageToken": raw.get("nextPageToken").and_then(Value::as_str),
    })
}

fn slim_comment(obj: &serde_json::Map<String, Value>, include_adf: bool) -> Value {
    let id = obj.get("id").cloned().unwrap_or(Value::Null);
    let plain = obj.get("body").and_then(adf_to_plain);
    if include_adf {
        json!({
            "id": id,
            "author": obj.get("author").map(slim_user).unwrap_or(Value::Null),
            "created": obj.get("created").and_then(|v| v.as_str()),
            "updated": obj.get("updated").and_then(|v| v.as_str()),
            "body": plain,
            "body_adf": obj.get("body").cloned().unwrap_or(Value::Null),
        })
    } else {
        json!({
            "id": id,
            "author": obj.get("author").map(slim_user).unwrap_or(Value::Null),
            "created": obj.get("created").and_then(|v| v.as_str()),
            "updated": obj.get("updated").and_then(|v| v.as_str()),
            "body": plain,
        })
    }
}

fn slim_user(v: &Value) -> Value {
    let Some(o) = v.as_object() else {
        return Value::Null;
    };
    json!({
        "displayName": o.get("displayName").and_then(|x| x.as_str()),
        "emailAddress": o.get("emailAddress").and_then(|x| x.as_str()),
    })
}

fn slim_change_item(v: &Value) -> Value {
    let Some(o) = v.as_object() else {
        return Value::Null;
    };
    json!({
        "field": o.get("field").and_then(|x| x.as_str()),
        "from": o.get("fromString").and_then(|x| x.as_str()),
        "to": o.get("toString").and_then(|x| x.as_str()),
    })
}

fn slim_status(v: &Value) -> Value {
    let Some(o) = v.as_object() else {
        return Value::Null;
    };
    let cat = o.get("statusCategory").and_then(|c| c.as_object());
    json!({
        "name": o.get("name").and_then(|x| x.as_str()),
        "id": o.get("id").and_then(|x| x.as_str()),
        "statusCategory": cat.map(|c| {
            json!({
                "key": c.get("key").and_then(|x| x.as_str()),
                "name": c.get("name").and_then(|x| x.as_str()),
            })
        }),
    })
}

fn slim_attachment(o: &serde_json::Map<String, Value>) -> Value {
    json!({
        "id": o.get("id").cloned().unwrap_or(Value::Null),
        "filename": o.get("filename").and_then(|x| x.as_str()),
        "mimeType": o.get("mimeType").and_then(|x| x.as_str()),
        "size": o.get("size"),
        "content": o.get("content").and_then(|x| x.as_str()),
        "created": o.get("created").and_then(|x| x.as_str()),
        "author": o.get("author").map(slim_user).unwrap_or(Value::Null),
    })
}

fn adf_to_plain(value: &Value) -> Option<String> {
    let obj = value.as_object()?;
    if obj.get("type")?.as_str()? != "doc" {
        return None;
    }
    let mut out = String::new();
    if let Some(content) = obj.get("content").and_then(|c| c.as_array()) {
        for block in content {
            adf_walk_adf(block, &mut out);
        }
    }
    let s = out.trim().to_string();
    if s.is_empty() { None } else { Some(s) }
}

fn adf_walk_adf(node: &Value, out: &mut String) {
    let Some(obj) = node.as_object() else {
        return;
    };
    let ty = obj.get("type").and_then(|t| t.as_str()).unwrap_or("");

    match ty {
        "text" => {
            if let Some(t) = obj.get("text").and_then(|x| x.as_str()) {
                out.push_str(t);
            }
        }
        "hardBreak" => out.push('\n'),
        "mediaSingle" | "mediaGroup" | "media" | "embedCard" | "extension" => {
            out.push_str("[media]");
            if let Some(children) = obj.get("content").and_then(|c| c.as_array()) {
                for ch in children {
                    adf_walk_adf(ch, out);
                }
            }
        }
        "emoji" => {
            if let Some(s) = obj
                .get("attrs")
                .and_then(|a| a.get("shortName"))
                .and_then(|x| x.as_str())
            {
                out.push_str(s);
            }
        }
        "mention" => {
            if let Some(t) = obj
                .get("attrs")
                .and_then(|a| a.get("text"))
                .and_then(|x| x.as_str())
            {
                // Jira's mention text usually starts with `@` already.
                if !t.starts_with('@') {
                    out.push('@');
                }
                out.push_str(t);
            } else {
                out.push_str("@mention");
            }
        }
        _ => {
            if let Some(children) = obj.get("content").and_then(|c| c.as_array()) {
                for ch in children {
                    adf_walk_adf(ch, out);
                }
            }
            if matches!(
                ty,
                "paragraph" | "heading" | "listItem" | "codeBlock" | "blockquote"
            ) {
                out.push('\n');
            }
        }
    }
}

fn encode_path_segment(key: &str) -> String {
    let mut out = String::with_capacity(key.len());
    for &b in key.as_bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' => out.push(b as char),
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

/// Trimmed issue or project key for a URL path; rejects blank and the dot segments `.` and `..`.
fn path_key<'a>(arg: &str, value: &'a str) -> ClientResult<&'a str> {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        return Err(ClientError::invalid(format!("{arg} must not be empty")));
    }
    if trimmed == "." || trimmed == ".." {
        return Err(ClientError::invalid(format!(
            "{arg} must not be \".\" or \"..\""
        )));
    }
    Ok(trimmed)
}

/// Trimmed numeric id for a URL path; rejects blank and anything but ASCII digits.
fn numeric_id<'a>(arg: &str, value: &'a str) -> ClientResult<&'a str> {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        return Err(ClientError::invalid(format!("{arg} must not be empty")));
    }
    if !trimmed.bytes().all(|b| b.is_ascii_digit()) {
        return Err(ClientError::invalid(format!(
            "{arg} must be a numeric id, got {value:?}"
        )));
    }
    Ok(trimmed)
}

/// JQL for the last-ranked issue of a sprint, leaving out `exclude`; keys are quoted and escaped.
pub(crate) fn last_issue_jql(sprint_id: u64, exclude: &[String]) -> String {
    format!(
        "sprint = {sprint_id} AND key not in ({}) ORDER BY Rank DESC",
        quoted_keys(exclude)
    )
}

/// JQL listing the sprint's issues with the bottom-ranked one first.
fn sprint_bottom_jql(sprint_id: u64) -> String {
    format!("sprint = {sprint_id} ORDER BY Rank DESC")
}

/// True when the issue's key equals `key` ignoring ASCII case, or its id equals `key`.
fn issue_matches(issue: &Value, key: &str) -> bool {
    let by_key = issue
        .get("key")
        .and_then(Value::as_str)
        .is_some_and(|k| k.eq_ignore_ascii_case(key));
    let by_id = match issue.get("id") {
        Some(Value::String(id)) => id == key,
        Some(Value::Number(id)) => id.to_string() == key,
        _ => false,
    };
    by_key || by_id
}

/// Keys as a JQL list: each double-quoted, with `\` and `"` escaped.
fn quoted_keys(keys: &[String]) -> String {
    keys.iter()
        .map(|key| format!("\"{}\"", key.replace('\\', "\\\\").replace('"', "\\\"")))
        .collect::<Vec<_>>()
        .join(", ")
}

/// One 207 entry as "KEY: errors" when its status is not 2xx; None when it was ranked.
fn failed_rank_entry(entry: &Value) -> Option<String> {
    let status = entry.get("status").and_then(Value::as_u64);
    if status.is_some_and(|s| (200..300).contains(&s)) {
        return None;
    }
    let key = entry
        .get("issueKey")
        .and_then(Value::as_str)
        .unwrap_or("unknown issue");
    let errors: Vec<&str> = entry
        .get("errors")
        .and_then(Value::as_array)
        .map(|items| items.iter().filter_map(Value::as_str).collect())
        .unwrap_or_default();
    Some(format!("{key}: {}", errors.join("; ")))
}

/// Parse a user-supplied JSON string as a Jira/Confluence **Atlassian Document Format** root document.
/// Expects `{"type":"doc","version":1,"content":[...]}` (same shape Jira REST API v3 uses for description and comments).
pub fn parse_adf_document_json(text: &str) -> ClientResult<Value> {
    let text = text.trim();
    if text.is_empty() {
        return Err(ClientError::invalid("ADF document JSON must not be empty"));
    }
    let v: Value = serde_json::from_str(text)
        .map_err(|e| ClientError::invalid(format!("invalid JSON for ADF document: {e}")))?;
    let obj = v
        .as_object()
        .ok_or_else(|| ClientError::invalid("ADF document root must be a JSON object"))?;
    let ty = obj
        .get("type")
        .and_then(|t| t.as_str())
        .ok_or_else(|| ClientError::invalid("ADF document must have string field \"type\""))?;
    if ty != "doc" {
        return Err(ClientError::invalid(format!(
            "ADF document \"type\" must be \"doc\" (Jira Cloud REST v3), got {ty:?}"
        )));
    }
    if !obj.contains_key("version") {
        return Err(ClientError::invalid(
            "ADF document must include \"version\" (use 1 with Jira Cloud REST v3)",
        ));
    }
    if obj.get("version").and_then(|x| x.as_u64()).is_none()
        && obj.get("version").and_then(|x| x.as_i64()).is_none()
    {
        return Err(ClientError::invalid(
            "ADF document \"version\" must be a number",
        ));
    }
    Ok(v)
}

/// Build an ADF document from tool input: `plain` wraps lines as paragraphs; `adf` parses full ADF JSON.
pub fn document_from_content_format(content_format: &str, text: &str) -> ClientResult<Value> {
    match content_format.trim().to_ascii_lowercase().as_str() {
        "plain" => {
            if text.trim().is_empty() {
                return Err(ClientError::invalid(
                    "body text must not be empty when content_format is \"plain\"",
                ));
            }
            Ok(plain_text_to_adf(text))
        }
        "adf" => parse_adf_document_json(text),
        other => Err(ClientError::invalid(format!(
            "content_format must be \"plain\" or \"adf\", got {other:?}"
        ))),
    }
}

fn summary_payload(summary: &str) -> ClientResult<Value> {
    let trimmed = summary.trim();
    if trimmed.is_empty() {
        return Err(ClientError::invalid("summary must not be empty"));
    }
    Ok(json!({ "fields": { "summary": trimmed } }))
}

/// Trimmed labels without duplicates, in order; blank or multi-word labels are rejected.
fn clean_labels(arg: &str, labels: &[String]) -> ClientResult<Vec<String>> {
    let mut seen: HashSet<&str> = HashSet::new();
    let mut out = Vec::with_capacity(labels.len());
    for (i, raw) in labels.iter().enumerate() {
        let label = raw.trim();
        if label.is_empty() {
            return Err(ClientError::invalid(format!(
                "{arg}[{i}] must not be blank"
            )));
        }
        if label.chars().any(char::is_whitespace) {
            return Err(ClientError::invalid(format!(
                "{arg}[{i}] must not contain whitespace (Jira labels are single words), got {label:?}"
            )));
        }
        if seen.insert(label) {
            out.push(label.to_string());
        }
    }
    Ok(out)
}

/// Trimmed version names or ids without duplicates, in order; ids must be all digits when `as_ids`.
fn version_refs(arg: &str, versions: &[String], as_ids: bool) -> ClientResult<Vec<String>> {
    let mut seen: HashSet<&str> = HashSet::new();
    let mut out = Vec::with_capacity(versions.len());
    for (i, raw) in versions.iter().enumerate() {
        let version = raw.trim();
        if version.is_empty() {
            return Err(ClientError::invalid(format!(
                "{arg}[{i}] must not be blank"
            )));
        }
        if as_ids && !version.bytes().all(|b| b.is_ascii_digit()) {
            return Err(ClientError::invalid(format!(
                "{arg}[{i}] must be a numeric version id because fix_versions_as_ids is true, got {version:?}"
            )));
        }
        if seen.insert(version) {
            out.push(version.to_string());
        }
    }
    Ok(out)
}

/// A Jira version reference: `{"id": ...}` when `as_ids`, else `{"name": ...}`.
fn version_ref(value: &str, as_ids: bool) -> Value {
    if as_ids {
        json!({ "id": value })
    } else {
        json!({ "name": value })
    }
}

/// Trimmed text, or None when the value is missing or blank.
fn optional_text(value: Option<&str>) -> Option<&str> {
    value.map(str::trim).filter(|s| !s.is_empty())
}

/// Request payload for `update_fields` and the summary of what it applies.
fn update_fields_payload(changes: &FieldChanges) -> ClientResult<(Value, Value)> {
    let add_labels = clean_labels("add_labels", &changes.add_labels)?;
    let remove_labels = clean_labels("remove_labels", &changes.remove_labels)?;
    let as_ids = changes.fix_versions_as_ids;
    let add_versions = version_refs("add_fix_versions", &changes.add_fix_versions, as_ids)?;
    let remove_versions =
        version_refs("remove_fix_versions", &changes.remove_fix_versions, as_ids)?;
    let parent = optional_text(changes.parent.as_deref());
    let priority = optional_text(changes.priority.as_deref());

    let remove_label_set: HashSet<&str> = remove_labels.iter().map(String::as_str).collect();
    if let Some(label) = add_labels
        .iter()
        .find(|l| remove_label_set.contains(l.as_str()))
    {
        return Err(ClientError::invalid(format!(
            "label {label:?} is in both add_labels and remove_labels"
        )));
    }
    let remove_version_set: HashSet<&str> = remove_versions.iter().map(String::as_str).collect();
    if let Some(v) = add_versions
        .iter()
        .find(|v| remove_version_set.contains(v.as_str()))
    {
        return Err(ClientError::invalid(format!(
            "fix version {v:?} is in both add_fix_versions and remove_fix_versions"
        )));
    }

    let nothing_to_change = add_labels.is_empty()
        && remove_labels.is_empty()
        && add_versions.is_empty()
        && remove_versions.is_empty()
        && parent.is_none()
        && priority.is_none();
    if nothing_to_change {
        return Err(ClientError::invalid(
            "nothing to change: give at least one of add_labels, remove_labels, add_fix_versions, remove_fix_versions, parent, priority",
        ));
    }

    let mut label_ops: Vec<Value> = add_labels.iter().map(|l| json!({ "add": l })).collect();
    label_ops.extend(remove_labels.iter().map(|l| json!({ "remove": l })));
    let mut version_ops: Vec<Value> = add_versions
        .iter()
        .map(|v| json!({ "add": version_ref(v, as_ids) }))
        .collect();
    version_ops.extend(
        remove_versions
            .iter()
            .map(|v| json!({ "remove": version_ref(v, as_ids) })),
    );

    let mut update = serde_json::Map::new();
    if !label_ops.is_empty() {
        update.insert("labels".into(), Value::Array(label_ops));
    }
    if !version_ops.is_empty() {
        update.insert("fixVersions".into(), Value::Array(version_ops));
    }

    let mut fields = serde_json::Map::new();
    if let Some(parent) = parent {
        fields.insert("parent".into(), json!({ "key": parent }));
    }
    if let Some(priority) = priority {
        fields.insert("priority".into(), json!({ "name": priority }));
    }

    let mut payload = serde_json::Map::new();
    if !update.is_empty() {
        payload.insert("update".into(), Value::Object(update));
    }
    if !fields.is_empty() {
        payload.insert("fields".into(), Value::Object(fields));
    }

    let mut applied = serde_json::Map::new();
    if !add_labels.is_empty() {
        applied.insert("labels_added".into(), json!(add_labels));
    }
    if !remove_labels.is_empty() {
        applied.insert("labels_removed".into(), json!(remove_labels));
    }
    if !add_versions.is_empty() {
        applied.insert("fix_versions_added".into(), json!(add_versions));
    }
    if !remove_versions.is_empty() {
        applied.insert("fix_versions_removed".into(), json!(remove_versions));
    }
    if let Some(parent) = parent {
        applied.insert("parent".into(), json!(parent));
    }
    if let Some(priority) = priority {
        applied.insert("priority".into(), json!(priority));
    }

    Ok((Value::Object(payload), Value::Object(applied)))
}

/// Adds the optional create fields that were given; `fields` already holds project, type and summary.
fn add_issue_extras(
    fields: &mut serde_json::Map<String, Value>,
    extras: &IssueExtras,
) -> ClientResult<()> {
    let labels = clean_labels("labels", &extras.labels)?;
    let versions = version_refs(
        "fix_versions",
        &extras.fix_versions,
        extras.fix_versions_as_ids,
    )?;
    if !labels.is_empty() {
        fields.insert("labels".into(), json!(labels));
    }
    if !versions.is_empty() {
        let refs: Vec<Value> = versions
            .iter()
            .map(|v| version_ref(v, extras.fix_versions_as_ids))
            .collect();
        fields.insert("fixVersions".into(), Value::Array(refs));
    }
    if let Some(parent) = optional_text(extras.parent.as_deref()) {
        fields.insert("parent".into(), json!({ "key": parent }));
    }
    if let Some(priority) = optional_text(extras.priority.as_deref()) {
        fields.insert("priority".into(), json!({ "name": priority }));
    }
    Ok(())
}

/// The version fields an agent needs; missing values become null, a non-object becomes null.
fn slim_version(v: &Value) -> Value {
    let Some(o) = v.as_object() else {
        return Value::Null;
    };
    let field = |name: &str| o.get(name).cloned().unwrap_or(Value::Null);
    json!({
        "id": field("id"),
        "name": field("name"),
        "description": field("description"),
        "released": field("released"),
        "archived": field("archived"),
        "startDate": field("startDate"),
        "releaseDate": field("releaseDate"),
        "overdue": field("overdue"),
    })
}

/// Trimmed and lowercased, with each run of whitespace as one space.
fn normalize_phrase(s: &str) -> String {
    s.split_whitespace()
        .map(str::to_lowercase)
        .collect::<Vec<_>>()
        .join(" ")
}

/// The link type fields an agent needs; a missing field becomes null.
fn slim_link_type(v: &Value) -> Value {
    let field = |name: &str| v.get(name).cloned().unwrap_or(Value::Null);
    json!({
        "id": field("id"),
        "name": field("name"),
        "outward": field("outward"),
        "inward": field("inward"),
    })
}

/// The type list of a link-types reply.
fn link_types_from(raw: &Value) -> ClientResult<Vec<Value>> {
    raw.get("issueLinkTypes")
        .and_then(Value::as_array)
        .cloned()
        .ok_or_else(|| ClientError::upstream("Jira link types response had no issueLinkTypes list"))
}

/// Name, inward and outward phrase of a link type; None when one of them is not a string.
fn link_type_parts(v: &Value) -> Option<(&str, &str, &str)> {
    Some((
        v.get("name")?.as_str()?,
        v.get("inward")?.as_str()?,
        v.get("outward")?.as_str()?,
    ))
}

/// Every relation phrase of the site, one item per link type, joined with `, `.
fn available_relations(types: &[Value]) -> String {
    let parts: Vec<(&str, &str, &str)> = types.iter().filter_map(link_type_parts).collect();
    relation_phrases(&parts)
}

/// One item per link type, `"outward" / "inward" (Name)`, joined with `, `.
fn relation_phrases(parts: &[(&str, &str, &str)]) -> String {
    parts
        .iter()
        .map(|&(name, inward, outward)| {
            if normalize_phrase(outward) == normalize_phrase(inward) {
                format!("\"{outward}\" ({name})")
            } else {
                format!("\"{outward}\" / \"{inward}\" ({name})")
            }
        })
        .collect::<Vec<_>>()
        .join(", ")
}

/// Maps `issue_key relation other_issue_key` onto Jira's inward and outward sides.
fn plan_link(
    types: &[Value],
    issue_key: &str,
    relation: &str,
    other_issue_key: &str,
    link_type: Option<&str>,
) -> ClientResult<LinkPlan> {
    let usable: Vec<(&str, &str, &str)> = types.iter().filter_map(link_type_parts).collect();
    if usable.is_empty() {
        return Err(ClientError::upstream(
            "Jira returned no usable issue link types",
        ));
    }
    let scoped: Vec<(&str, &str, &str)> = match link_type {
        None => usable.clone(),
        Some(wanted) => {
            let want_name = normalize_phrase(wanted);
            let found: Vec<(&str, &str, &str)> = usable
                .iter()
                .copied()
                .filter(|(name, _, _)| normalize_phrase(name) == want_name)
                .collect();
            if found.is_empty() {
                let names: Vec<&str> = usable.iter().map(|(name, _, _)| *name).collect();
                return Err(ClientError::invalid(format!(
                    "link_type {wanted:?} is not a link type on this Jira site; available: {}",
                    names.join(", ")
                )));
            }
            found
        }
    };

    let want = normalize_phrase(relation);
    let matched: Vec<(&str, &str, &str)> = scoped
        .iter()
        .copied()
        .filter(|(_, inward, outward)| {
            normalize_phrase(outward) == want || normalize_phrase(inward) == want
        })
        .collect();
    match matched.as_slice() {
        [] if link_type.is_some() => {
            let names: Vec<&str> = scoped.iter().map(|(name, _, _)| *name).collect();
            Err(ClientError::invalid(format!(
                "relation {relation:?} is not a relation of link type {} on this Jira site; use one of: {}",
                names.join(", "),
                relation_phrases(&scoped)
            )))
        }
        [] => Err(ClientError::invalid(format!(
            "relation {relation:?} is not a relation on this Jira site; use one of: {}",
            available_relations(types)
        ))),
        [(name, inward, outward)] => {
            if normalize_phrase(outward) == want {
                Ok(LinkPlan {
                    type_name: name.to_string(),
                    relation: outward.to_string(),
                    inward_issue: issue_key.to_string(),
                    outward_issue: other_issue_key.to_string(),
                })
            } else {
                Ok(LinkPlan {
                    type_name: name.to_string(),
                    relation: inward.to_string(),
                    inward_issue: other_issue_key.to_string(),
                    outward_issue: issue_key.to_string(),
                })
            }
        }
        many => {
            let names: Vec<&str> = many.iter().map(|(name, _, _)| *name).collect();
            Err(ClientError::invalid(format!(
                "relation {relation:?} is ambiguous on this Jira site: it belongs to link types {}; pass link_type to choose one",
                names.join(", ")
            )))
        }
    }
}

/// The `issueLink` POST body: the type name, then the inward and outward issues.
fn link_payload(plan: &LinkPlan) -> Value {
    json!({
        "type": { "name": plan.type_name },
        "inwardIssue": { "key": plan.inward_issue },
        "outwardIssue": { "key": plan.outward_issue },
    })
}

/// One link read from `issue_key`'s side: the other issue is whichever side holds it; None when neither does.
fn slim_issue_link(issue_key: &str, entry: &Value) -> Option<Value> {
    let link_type = entry.get("type");
    let (other, relation) = match (entry.get("outwardIssue"), entry.get("inwardIssue")) {
        (Some(other), _) if other.is_object() => (other, link_type.and_then(|t| t.get("outward"))),
        (_, Some(other)) if other.is_object() => (other, link_type.and_then(|t| t.get("inward"))),
        _ => return None,
    };

    let relation = relation.and_then(Value::as_str);
    let other_key = other.get("key").and_then(Value::as_str);
    let fields = other.get("fields");
    let statement = match (relation, other_key) {
        (Some(rel), Some(key)) => json!(format!("{issue_key} {rel} {key}")),
        _ => Value::Null,
    };
    Some(json!({
        "link_id": entry.get("id").cloned().unwrap_or(Value::Null),
        "link_type": link_type.and_then(|t| t.get("name")).and_then(Value::as_str),
        "relation": relation,
        "other_issue": {
            "key": other_key,
            "summary": fields.and_then(|f| f.get("summary")).and_then(Value::as_str),
            "status": fields
                .and_then(|f| f.get("status"))
                .and_then(|s| s.get("name"))
                .and_then(Value::as_str),
        },
        "statement": statement,
    }))
}

fn plain_text_to_adf(text: &str) -> Value {
    let lines: Vec<&str> = text.split('\n').collect();
    let mut paragraphs: Vec<Value> = Vec::new();

    for line in lines {
        if line.is_empty() {
            paragraphs.push(json!({
                "type": "paragraph",
                "content": []
            }));
            continue;
        }
        paragraphs.push(json!({
            "type": "paragraph",
            "content": [{ "type": "text", "text": line }]
        }));
    }

    if paragraphs.is_empty() {
        paragraphs.push(json!({
            "type": "paragraph",
            "content": []
        }));
    }

    json!({
        "type": "doc",
        "version": 1,
        "content": paragraphs
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn slim_change_item_keeps_display_strings() {
        let item = json!({
            "field": "status",
            "fieldtype": "jira",
            "from": "10000",
            "fromString": "In Progress",
            "to": "10001",
            "toString": "Done"
        });
        assert_eq!(
            slim_change_item(&item),
            json!({ "field": "status", "from": "In Progress", "to": "Done" })
        );
    }

    #[test]
    fn summary_payload_wraps_trimmed_summary_in_fields() {
        assert_eq!(
            summary_payload("  New title  ").unwrap(),
            json!({"fields":{"summary":"New title"}})
        );
    }

    #[test]
    fn summary_payload_rejects_blank() {
        let err = summary_payload("   ").unwrap_err();
        assert_eq!(err, ClientError::invalid("summary must not be empty"));
    }

    #[test]
    fn encode_path_segment_allows_safe_chars() {
        assert_eq!(encode_path_segment("PROJ-123"), "PROJ-123");
    }

    #[test]
    fn encode_path_segment_percent_encodes_other_bytes() {
        assert_eq!(encode_path_segment("a/b"), "a%2Fb");
        assert_eq!(encode_path_segment("x y"), "x%20y");
    }

    #[test]
    fn sprint_bottom_jql_orders_by_rank_desc() {
        assert_eq!(sprint_bottom_jql(29), "sprint = 29 ORDER BY Rank DESC");
    }

    #[test]
    fn issue_matches_by_key_ignoring_ascii_case_or_by_id() {
        let issue = json!({"id": "10005", "key": "SWS-5"});
        assert!(issue_matches(&issue, "SWS-5"));
        assert!(issue_matches(&issue, "sws-5"));
        assert!(issue_matches(&issue, "10005"));
        assert!(!issue_matches(&issue, "SWS-6"));
        assert!(!issue_matches(&issue, "10006"));
        assert!(!issue_matches(&json!({"key": "SWS-5"}), "5"));
        assert!(issue_matches(&json!({"id": 10005}), "10005"));
    }

    #[test]
    fn last_issue_jql_quotes_each_key() {
        assert_eq!(
            last_issue_jql(29, &["SWS-1".to_string(), "SWS-2".to_string()]),
            r#"sprint = 29 AND key not in ("SWS-1", "SWS-2") ORDER BY Rank DESC"#
        );
    }

    #[test]
    fn last_issue_jql_escapes_quotes_and_backslashes() {
        assert_eq!(
            last_issue_jql(7, &[r#"A"B"#.to_string()]),
            r#"sprint = 7 AND key not in ("A\"B") ORDER BY Rank DESC"#
        );
        assert_eq!(
            last_issue_jql(7, &[r"A\B".to_string()]),
            r#"sprint = 7 AND key not in ("A\\B") ORDER BY Rank DESC"#
        );
    }

    #[test]
    fn plain_text_to_adf_single_line() {
        let v = plain_text_to_adf("hello");
        assert_eq!(v["type"], "doc");
        assert_eq!(v["content"][0]["type"], "paragraph");
        assert_eq!(v["content"][0]["content"][0]["text"], "hello");
    }

    #[test]
    fn adf_to_plain_round_trip_simple() {
        let adf = plain_text_to_adf("one\ntwo");
        let plain = adf_to_plain(&adf).expect("plain text");
        assert_eq!(plain, "one\ntwo");
    }

    #[test]
    fn adf_mention_is_not_double_prefixed() {
        let mention_doc = |attrs: Value| {
            json!({"type": "doc", "version": 1, "content": [
                {"type": "paragraph", "content": [{"type": "mention", "attrs": attrs}]}
            ]})
        };
        let plain = |attrs: Value| adf_to_plain(&mention_doc(attrs)).expect("plain text");
        assert_eq!(plain(json!({"text": "@Test User"})), "@Test User");
        assert_eq!(plain(json!({"text": "Test User"})), "@Test User");
        assert_eq!(plain(json!({"id": "acc-1"})), "@mention");
    }

    #[test]
    fn parse_adf_document_json_accepts_minimal_doc() {
        let s = r#"{"type":"doc","version":1,"content":[]}"#;
        let v = parse_adf_document_json(s).expect("adf");
        assert_eq!(v["type"], "doc");
    }

    #[test]
    fn parse_adf_document_json_rejects_wrong_type() {
        let err = parse_adf_document_json(r#"{"type":"paragraph","version":1}"#).unwrap_err();
        assert_eq!(
            err,
            ClientError::invalid(
                "ADF document \"type\" must be \"doc\" (Jira Cloud REST v3), got \"paragraph\""
            )
        );
    }

    #[test]
    fn document_from_content_format_adf_heading() {
        let s = r#"{"type":"doc","version":1,"content":[{"type":"heading","attrs":{"level":2},"content":[{"type":"text","text":"Hi"}]}]}"#;
        let v = document_from_content_format("adf", s).expect("doc");
        assert_eq!(v["content"][0]["type"], "heading");
    }

    fn cursor_fake_response() -> Value {
        json!({
            "issues": [{"id": "1", "key": "PROJ-1", "fields": {"summary": "s", "labels": ["a"]}}],
            "isLast": false,
            "nextPageToken": "tok"
        })
    }

    #[test]
    fn cursor_body_uses_given_fields_and_token() {
        let fields = vec![
            "summary".to_string(),
            " labels ".to_string(),
            "".to_string(),
        ];
        let body =
            search_jql_cursor_body("project = SIOS", 100, Some(fields.as_slice()), Some("tok"))
                .unwrap();
        assert_eq!(
            body,
            json!({
                "jql": "project = SIOS",
                "maxResults": 100,
                "fields": ["summary", "labels"],
                "nextPageToken": "tok"
            })
        );
        let default = search_jql_cursor_body("project = SIOS", 25, None, Some("  ")).unwrap();
        assert_eq!(
            default,
            json!({
                "jql": "project = SIOS",
                "maxResults": 25,
                "fields": ["key", "summary", "status", "issuetype", "assignee", "updated"]
            })
        );
    }

    #[test]
    fn cursor_body_rejects_empty_fields() {
        let empty: Vec<String> = Vec::new();
        let blank = vec!["  ".to_string()];
        assert_eq!(
            search_jql_cursor_body("x", 5, Some(empty.as_slice()), None),
            Err(ClientError::invalid("fields must list at least one field"))
        );
        assert_eq!(
            search_jql_cursor_body("x", 5, Some(blank.as_slice()), None),
            Err(ClientError::invalid("fields must list at least one field"))
        );
    }

    #[test]
    fn cursor_mode_rejects_start_at() {
        assert_eq!(check_cursor_start_at(0), Ok(()));
        assert_eq!(
            check_cursor_start_at(1),
            Err(ClientError::invalid(
                "start_at cannot be combined with fields or next_page_token; page with next_page_token",
            ))
        );
    }

    #[test]
    fn cursor_mode_keeps_raw_issues_when_fields_given() {
        let out = shape_cursor_response(&cursor_fake_response(), 25, true);
        assert_eq!(out["issues"][0]["fields"]["labels"][0], "a");
        assert_eq!(out["issues"][0]["id"], "1");
        assert_eq!(out["nextPageToken"], "tok");
        assert_eq!(out["isLast"], false);
        assert_eq!(out["startAt"], 0);
        assert_eq!(out["maxResults"], 25);
        assert!(out["total"].is_null());
    }

    #[test]
    fn cursor_mode_maps_issues_when_only_token_given() {
        let out = shape_cursor_response(&cursor_fake_response(), 25, false);
        assert_eq!(
            out["issues"],
            json!([{
                "key": "PROJ-1",
                "summary": "s",
                "status": null,
                "issuetype": null,
                "assignee": null,
                "updated": null
            }])
        );
    }

    #[test]
    fn cursor_mode_reads_total_issue_count() {
        let raw = json!({"issues": [], "totalIssueCount": 7});
        let out = shape_cursor_response(&raw, 25, true);
        assert_eq!(out["total"], 7);
        assert_eq!(out["isLast"], true);
        assert!(out["nextPageToken"].is_null());
    }

    #[test]
    fn login_failure_flags_failed_basic_auth() {
        let e = login_failure(Some("AUTHENTICATED_FAILED")).unwrap();
        assert!(e.starts_with("Jira returned 401 Unauthorized: "));
        assert!(login_failure(Some("OK")).is_none());
        assert!(login_failure(None).is_none());
    }

    #[test]
    fn slim_search_issue_keeps_documented_fields_and_drops_noise() {
        let issue = json!({
            "expand": "operations",
            "id": "10000",
            "key": "SWS-1",
            "self": "https://example.invalid/rest/api/3/issue/10000",
            "fields": {
                "summary": "Fix login",
                "priority": {"name": "High"},
                "labels": ["auth"],
                "status": {"name": "In Progress", "id": "3", "statusCategory": {"key": "indeterminate", "name": "In Progress", "colorName": "yellow"}},
                "issuetype": {"name": "Bug", "id": "10004", "subtask": false},
                "assignee": {"accountId": "acc-1", "displayName": "Test User", "emailAddress": "test.user@example.invalid", "active": true},
                "updated": "2026-11-01T10:00:00.000+0000"
            }
        });
        assert_eq!(
            slim_search_issue(issue.as_object().unwrap()),
            json!({
                "key": "SWS-1",
                "summary": "Fix login",
                "status": {"name": "In Progress", "id": "3", "statusCategory": {"key": "indeterminate", "name": "In Progress"}},
                "issuetype": {"name": "Bug"},
                "assignee": {"displayName": "Test User", "emailAddress": "test.user@example.invalid"},
                "updated": "2026-11-01T10:00:00.000+0000"
            })
        );
    }

    #[test]
    fn slim_search_issue_with_null_and_missing_fields_gives_nulls() {
        let unassigned = json!({
            "key": "SWS-2",
            "fields": {"summary": "No owner", "assignee": null, "issuetype": null, "status": null}
        });
        assert_eq!(
            slim_search_issue(unassigned.as_object().unwrap()),
            json!({
                "key": "SWS-2",
                "summary": "No owner",
                "status": null,
                "issuetype": null,
                "assignee": null,
                "updated": null
            })
        );
        let bare = json!({"key": "SWS-3"});
        assert_eq!(
            slim_search_issue(bare.as_object().unwrap()),
            json!({
                "key": "SWS-3",
                "summary": null,
                "status": null,
                "issuetype": null,
                "assignee": null,
                "updated": null
            })
        );
    }

    #[test]
    fn slim_comment_adds_adf_only_when_asked() {
        let comment = json!({
            "id": "10100",
            "self": "https://example.invalid/rest/api/3/comment/10100",
            "author": {"displayName": "Test User", "emailAddress": "test.user@example.invalid", "accountId": "acc-1"},
            "body": {"type": "doc", "version": 1, "content": [
                {"type": "paragraph", "content": [{"type": "text", "text": "Looks good"}]}
            ]},
            "created": "2026-11-02T10:00:00.000+0000",
            "updated": "2026-11-02T10:05:00.000+0000",
            "visibility": {"type": "role"}
        });
        let obj = comment.as_object().unwrap();
        assert_eq!(
            slim_comment(obj, false),
            json!({
                "id": "10100",
                "author": {"displayName": "Test User", "emailAddress": "test.user@example.invalid"},
                "created": "2026-11-02T10:00:00.000+0000",
                "updated": "2026-11-02T10:05:00.000+0000",
                "body": "Looks good"
            })
        );
        let with_adf = slim_comment(obj, true);
        assert_eq!(with_adf["body"], "Looks good");
        assert_eq!(with_adf["body_adf"], comment["body"]);
    }

    #[test]
    fn slim_comment_without_body_or_author_gives_nulls() {
        let comment = json!({"id": "10101", "created": 1700000000});
        let obj = comment.as_object().unwrap();
        assert_eq!(
            slim_comment(obj, true),
            json!({
                "id": "10101",
                "author": null,
                "created": null,
                "updated": null,
                "body": null,
                "body_adf": null
            })
        );
    }

    #[test]
    fn slim_user_handles_null_and_partial_users() {
        assert_eq!(slim_user(&Value::Null), Value::Null);
        assert_eq!(
            slim_user(&json!({"displayName": "Test User", "accountId": "acc-1"})),
            json!({"displayName": "Test User", "emailAddress": null})
        );
    }

    #[test]
    fn slim_status_keeps_category_and_tolerates_missing_parts() {
        assert_eq!(slim_status(&Value::Null), Value::Null);
        assert_eq!(
            slim_status(&json!({"name": "Done", "id": "10002"})),
            json!({"name": "Done", "id": "10002", "statusCategory": null})
        );
        assert_eq!(
            slim_status(&json!({
                "name": "Done",
                "id": "10002",
                "statusCategory": {"key": "done", "name": "Done", "colorName": "green"}
            })),
            json!({"name": "Done", "id": "10002", "statusCategory": {"key": "done", "name": "Done"}})
        );
    }

    #[test]
    fn slim_attachment_keeps_numeric_size_and_nulls_missing_parts() {
        let full = json!({
            "id": "10001",
            "filename": "report.pdf",
            "mimeType": "application/pdf",
            "size": 5,
            "content": "https://example.invalid/attachment/10001",
            "created": "2026-11-02T08:00:00.000+0000",
            "author": {"displayName": "Test User", "emailAddress": "test.user@example.invalid"},
            "thumbnail": "https://example.invalid/thumb/10001"
        });
        assert_eq!(
            slim_attachment(full.as_object().unwrap()),
            json!({
                "id": "10001",
                "filename": "report.pdf",
                "mimeType": "application/pdf",
                "size": 5,
                "content": "https://example.invalid/attachment/10001",
                "created": "2026-11-02T08:00:00.000+0000",
                "author": {"displayName": "Test User", "emailAddress": "test.user@example.invalid"}
            })
        );
        let bare = json!({"filename": "a.png", "author": null});
        assert_eq!(
            slim_attachment(bare.as_object().unwrap()),
            json!({
                "id": null,
                "filename": "a.png",
                "mimeType": null,
                "size": null,
                "content": null,
                "created": null,
                "author": null
            })
        );
    }

    #[test]
    fn clean_labels_trims_dedupes_and_keeps_order() {
        let input = ["  qa ", "qa", "backend"].map(String::from);
        assert_eq!(
            clean_labels("add_labels", &input).unwrap(),
            vec!["qa", "backend"]
        );
        assert_eq!(
            clean_labels("add_labels", &[]).unwrap(),
            Vec::<String>::new()
        );
    }

    #[test]
    fn clean_labels_rejects_blank_and_whitespace() {
        let err = clean_labels("add_labels", &["a b".to_string()]).unwrap_err();
        assert_eq!(
            err,
            ClientError::invalid(
                r#"add_labels[0] must not contain whitespace (Jira labels are single words), got "a b""#
            )
        );
        let err = clean_labels("labels", &["x".to_string(), " ".to_string()]).unwrap_err();
        assert_eq!(err, ClientError::invalid("labels[1] must not be blank"));
    }

    #[test]
    fn version_refs_rejects_non_numeric_id_only_when_as_ids() {
        assert_eq!(
            version_refs("add_fix_versions", &[" 2.4.0 ".to_string()], false).unwrap(),
            vec!["2.4.0"]
        );
        assert_eq!(
            version_refs(
                "add_fix_versions",
                &["1.0 beta".to_string(), "1.0 beta".to_string()],
                false
            )
            .unwrap(),
            vec!["1.0 beta"]
        );
        let err = version_refs("add_fix_versions", &["2.4.0".to_string()], true).unwrap_err();
        assert_eq!(
            err,
            ClientError::invalid(
                r#"add_fix_versions[0] must be a numeric version id because fix_versions_as_ids is true, got "2.4.0""#
            )
        );
        assert_eq!(
            version_refs("add_fix_versions", &["10001".to_string()], true).unwrap(),
            vec!["10001"]
        );
    }

    #[test]
    fn update_fields_payload_uses_update_ops_for_labels_and_versions() {
        let changes = FieldChanges {
            add_labels: vec!["qa".into(), " backend ".into()],
            remove_labels: vec!["old".into()],
            add_fix_versions: vec!["2.4.0".into()],
            remove_fix_versions: vec!["2.3.0".into()],
            fix_versions_as_ids: false,
            parent: Some(" PROJ-1 ".into()),
            priority: Some("High".into()),
        };
        let (payload, applied) = update_fields_payload(&changes).unwrap();
        assert_eq!(
            payload,
            json!({
                "update": {
                    "labels": [{"add": "qa"}, {"add": "backend"}, {"remove": "old"}],
                    "fixVersions": [{"add": {"name": "2.4.0"}}, {"remove": {"name": "2.3.0"}}]
                },
                "fields": {"parent": {"key": "PROJ-1"}, "priority": {"name": "High"}}
            })
        );
        assert_eq!(
            applied,
            json!({
                "labels_added": ["qa", "backend"],
                "labels_removed": ["old"],
                "fix_versions_added": ["2.4.0"],
                "fix_versions_removed": ["2.3.0"],
                "parent": "PROJ-1",
                "priority": "High"
            })
        );
        assert!(payload["fields"].get("labels").is_none());
        assert!(payload["fields"].get("fixVersions").is_none());
    }

    #[test]
    fn update_fields_payload_omits_empty_sections() {
        let ids = FieldChanges {
            add_fix_versions: vec!["10001".into()],
            fix_versions_as_ids: true,
            ..Default::default()
        };
        let (payload, applied) = update_fields_payload(&ids).unwrap();
        assert_eq!(
            payload,
            json!({"update": {"fixVersions": [{"add": {"id": "10001"}}]}})
        );
        assert_eq!(applied, json!({"fix_versions_added": ["10001"]}));

        let parent_only = FieldChanges {
            parent: Some("PROJ-9".into()),
            ..Default::default()
        };
        let (payload, applied) = update_fields_payload(&parent_only).unwrap();
        assert_eq!(payload, json!({"fields": {"parent": {"key": "PROJ-9"}}}));
        assert_eq!(applied, json!({"parent": "PROJ-9"}));
    }

    #[test]
    fn update_fields_payload_rejects_conflicts_and_nothing_to_change() {
        let err = update_fields_payload(&FieldChanges::default()).unwrap_err();
        assert_eq!(
            err,
            ClientError::invalid(
                "nothing to change: give at least one of add_labels, remove_labels, add_fix_versions, remove_fix_versions, parent, priority"
            )
        );
        let both_labels = FieldChanges {
            add_labels: vec!["x".into()],
            remove_labels: vec!["x".into()],
            ..Default::default()
        };
        let err = update_fields_payload(&both_labels).unwrap_err();
        assert_eq!(
            err,
            ClientError::invalid(r#"label "x" is in both add_labels and remove_labels"#)
        );
        let both_versions = FieldChanges {
            add_fix_versions: vec!["2.4.0".into()],
            remove_fix_versions: vec!["2.4.0".into()],
            ..Default::default()
        };
        let err = update_fields_payload(&both_versions).unwrap_err();
        assert_eq!(
            err,
            ClientError::invalid(
                r#"fix version "2.4.0" is in both add_fix_versions and remove_fix_versions"#
            )
        );
    }

    #[test]
    fn slim_version_keeps_documented_fields_and_nulls_missing() {
        let full = json!({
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
        });
        assert_eq!(
            slim_version(&full),
            json!({
                "id": "10001",
                "name": "2.4.0",
                "description": "Spring release",
                "released": false,
                "archived": false,
                "startDate": "2026-01-05",
                "releaseDate": "2026-02-01",
                "overdue": false
            })
        );
        let bare = json!({"id": "10002", "name": "2.5.0", "archived": false, "released": true});
        assert_eq!(
            slim_version(&bare),
            json!({
                "id": "10002",
                "name": "2.5.0",
                "description": null,
                "released": true,
                "archived": false,
                "startDate": null,
                "releaseDate": null,
                "overdue": null
            })
        );
        assert_eq!(slim_version(&json!("2.4.0")), Value::Null);
    }

    /// The example link types of the link tests.
    fn example_types() -> Vec<Value> {
        link_types_from(&json!({"issueLinkTypes":[
            {"id":"10000","name":"Blocks","inward":"is blocked by","outward":"blocks","self":"https://example.invalid/rest/api/3/issueLinkType/10000"},
            {"id":"10002","name":"Duplicate","inward":"is duplicated by","outward":"duplicates","self":"https://example.invalid/rest/api/3/issueLinkType/10002"},
            {"id":"10003","name":"Relates","inward":"relates to","outward":"relates to","self":"https://example.invalid/rest/api/3/issueLinkType/10003"}]}))
        .expect("example link types")
    }

    fn link_plan(type_name: &str, relation: &str, inward: &str, outward: &str) -> LinkPlan {
        LinkPlan {
            type_name: type_name.into(),
            relation: relation.into(),
            inward_issue: inward.into(),
            outward_issue: outward.into(),
        }
    }

    #[test]
    fn plan_link_outward_phrase_puts_first_issue_in_inward_issue() {
        let types = example_types();
        assert_eq!(
            plan_link(&types, "PROJ-1", "blocks", "PROJ-2", None).unwrap(),
            link_plan("Blocks", "blocks", "PROJ-1", "PROJ-2")
        );
        assert_eq!(
            plan_link(&types, "PROJ-1", "duplicates", "PROJ-2", None).unwrap(),
            link_plan("Duplicate", "duplicates", "PROJ-1", "PROJ-2")
        );
    }

    #[test]
    fn plan_link_inward_phrase_puts_first_issue_in_outward_issue() {
        let types = example_types();
        assert_eq!(
            plan_link(&types, "PROJ-1", "is blocked by", "PROJ-2", None).unwrap(),
            link_plan("Blocks", "is blocked by", "PROJ-2", "PROJ-1")
        );
        assert_eq!(
            plan_link(&types, "PROJ-1", "is duplicated by", "PROJ-2", None).unwrap(),
            link_plan("Duplicate", "is duplicated by", "PROJ-2", "PROJ-1")
        );
    }

    #[test]
    fn plan_link_ignores_case_and_extra_spaces() {
        let types = example_types();
        assert_eq!(
            plan_link(&types, "PROJ-1", "  Is   Blocked BY ", "PROJ-2", None).unwrap(),
            link_plan("Blocks", "is blocked by", "PROJ-2", "PROJ-1")
        );
        assert_eq!(
            plan_link(&types, "PROJ-1", "Relates   TO", "PROJ-2", None).unwrap(),
            link_plan("Relates", "relates to", "PROJ-1", "PROJ-2")
        );
    }

    #[test]
    fn plan_link_symmetric_type_matches_once() {
        let types = example_types();
        assert_eq!(
            plan_link(&types, "PROJ-1", "relates to", "PROJ-2", None).unwrap(),
            link_plan("Relates", "relates to", "PROJ-1", "PROJ-2")
        );
    }

    #[test]
    fn plan_link_rejects_type_name_and_unknown_phrase_with_available_relations() {
        let types = example_types();
        let available = r#"use one of: "blocks" / "is blocked by" (Blocks), "duplicates" / "is duplicated by" (Duplicate), "relates to" (Relates)"#;
        assert_eq!(
            plan_link(&types, "PROJ-1", "Duplicate", "PROJ-2", None).unwrap_err(),
            ClientError::invalid(format!(
                r#"relation "Duplicate" is not a relation on this Jira site; {available}"#
            ))
        );
        assert_eq!(
            plan_link(&types, "PROJ-1", "blokcs", "PROJ-2", None).unwrap_err(),
            ClientError::invalid(format!(
                r#"relation "blokcs" is not a relation on this Jira site; {available}"#
            ))
        );
    }

    #[test]
    fn plan_link_ambiguous_phrase_needs_link_type() {
        let mut types = example_types();
        types.push(
            json!({"id":"10050","name":"Depends","inward":"is blocked by","outward":"depends on"}),
        );
        assert_eq!(
            plan_link(&types, "PROJ-1", "is blocked by", "PROJ-2", None).unwrap_err(),
            ClientError::invalid(
                r#"relation "is blocked by" is ambiguous on this Jira site: it belongs to link types Blocks, Depends; pass link_type to choose one"#
            )
        );
        assert_eq!(
            plan_link(&types, "PROJ-1", "is blocked by", "PROJ-2", Some("depends")).unwrap(),
            link_plan("Depends", "is blocked by", "PROJ-2", "PROJ-1")
        );
    }

    #[test]
    fn plan_link_rejects_unknown_link_type() {
        let types = example_types();
        assert_eq!(
            plan_link(&types, "PROJ-1", "blocks", "PROJ-2", Some("Nope")).unwrap_err(),
            ClientError::invalid(
                r#"link_type "Nope" is not a link type on this Jira site; available: Blocks, Duplicate, Relates"#
            )
        );
    }

    #[test]
    fn plan_link_skips_types_with_a_missing_phrase() {
        let mut types = example_types();
        types.push(json!({"id":"10060","name":"Broken","inward":null,"outward":"breaks"}));
        assert_eq!(
            plan_link(&types, "PROJ-1", "breaks", "PROJ-2", None).unwrap_err(),
            ClientError::invalid(
                r#"relation "breaks" is not a relation on this Jira site; use one of: "blocks" / "is blocked by" (Blocks), "duplicates" / "is duplicated by" (Duplicate), "relates to" (Relates)"#
            )
        );
    }

    #[test]
    fn plan_link_with_no_usable_types_is_an_upstream_error() {
        let message = "Jira returned no usable issue link types";
        assert_eq!(
            plan_link(&[], "PROJ-1", "blocks", "PROJ-2", None).unwrap_err(),
            ClientError::upstream(message)
        );
        let broken = vec![json!({"id": "1", "name": "Broken"})];
        assert_eq!(
            plan_link(&broken, "PROJ-1", "blocks", "PROJ-2", None).unwrap_err(),
            ClientError::upstream(message)
        );
    }

    #[test]
    fn plan_link_with_link_type_lists_only_that_types_phrases() {
        let types = example_types();
        assert_eq!(
            plan_link(&types, "PROJ-1", "duplicates", "PROJ-2", Some("blocks")).unwrap_err(),
            ClientError::invalid(
                r#"relation "duplicates" is not a relation of link type Blocks on this Jira site; use one of: "blocks" / "is blocked by" (Blocks)"#
            )
        );
        assert_eq!(
            plan_link(&types, "PROJ-1", "blocks", "PROJ-2", Some("Relates")).unwrap_err(),
            ClientError::invalid(
                r#"relation "blocks" is not a relation of link type Relates on this Jira site; use one of: "relates to" (Relates)"#
            )
        );
    }

    #[test]
    fn path_key_trims_and_rejects_blank_and_dot_segments() {
        assert_eq!(path_key("issue_key", " PROJ-1 "), Ok("PROJ-1"));
        assert_eq!(
            path_key("issue_key", "  "),
            Err(ClientError::invalid("issue_key must not be empty"))
        );
        for dot in [".", ".."] {
            assert_eq!(
                path_key("project_key", dot),
                Err(ClientError::invalid(
                    "project_key must not be \".\" or \"..\"",
                ))
            );
        }
        assert_eq!(path_key("issue_key", "a/../b"), Ok("a/../b"));
    }

    #[test]
    fn numeric_id_trims_and_rejects_non_digits() {
        assert_eq!(numeric_id("link_id", " 20001 "), Ok("20001"));
        assert_eq!(
            numeric_id("comment_id", "10042?notifyUsers=false"),
            Err(ClientError::invalid(
                r#"comment_id must be a numeric id, got "10042?notifyUsers=false""#
            ))
        );
        for dot in [".", ".."] {
            assert_eq!(
                numeric_id("comment_id", dot),
                Err(ClientError::invalid(format!(
                    "comment_id must be a numeric id, got {dot:?}"
                )))
            );
        }
        assert_eq!(
            numeric_id("comment_id", ""),
            Err(ClientError::invalid("comment_id must not be empty"))
        );
    }

    #[test]
    fn normalize_phrase_trims_lowercases_and_collapses_whitespace() {
        assert_eq!(normalize_phrase("  Is\t BLOCKED   by "), "is blocked by");
        assert_eq!(normalize_phrase("   "), "");
    }

    #[test]
    fn link_payload_names_type_and_both_sides() {
        assert_eq!(
            link_payload(&link_plan("Blocks", "blocks", "PROJ-1", "PROJ-2")),
            json!({"type":{"name":"Blocks"},"inwardIssue":{"key":"PROJ-1"},"outwardIssue":{"key":"PROJ-2"}})
        );
    }

    #[test]
    fn slim_issue_link_reads_direction_from_which_side_is_present() {
        let outward_entry = json!({"id":"20001","type":{"id":"10000","name":"Blocks","inward":"is blocked by","outward":"blocks"},"outwardIssue":{"id":"1","key":"PROJ-2","fields":{"summary":"Ship the importer","status":{"name":"To Do"}}}});
        let inward_entry = json!({"id":"20002","type":{"id":"10000","name":"Blocks","inward":"is blocked by","outward":"blocks"},"inwardIssue":{"id":"2","key":"PROJ-3","fields":{"summary":"Design the schema","status":{"name":"Done"}}}});
        assert_eq!(
            slim_issue_link("PROJ-1", &outward_entry),
            Some(
                json!({"link_id":"20001","link_type":"Blocks","relation":"blocks",
                "other_issue":{"key":"PROJ-2","summary":"Ship the importer","status":"To Do"},
                "statement":"PROJ-1 blocks PROJ-2"})
            )
        );
        assert_eq!(
            slim_issue_link("PROJ-1", &inward_entry),
            Some(
                json!({"link_id":"20002","link_type":"Blocks","relation":"is blocked by",
                "other_issue":{"key":"PROJ-3","summary":"Design the schema","status":"Done"},
                "statement":"PROJ-1 is blocked by PROJ-3"})
            )
        );
        let neither = json!({"id":"20003","type":{"id":"10000","name":"Blocks","inward":"is blocked by","outward":"blocks"}});
        assert_eq!(slim_issue_link("PROJ-1", &neither), None);
    }

    #[test]
    fn listed_relation_round_trips_through_plan_link() {
        let types = example_types();
        let outward_entry = json!({"id":"20001","type":{"name":"Blocks","inward":"is blocked by","outward":"blocks"},"outwardIssue":{"key":"PROJ-2"}});
        let inward_entry = json!({"id":"20002","type":{"name":"Blocks","inward":"is blocked by","outward":"blocks"},"inwardIssue":{"key":"PROJ-3"}});

        let slim = slim_issue_link("PROJ-1", &outward_entry).expect("outward link");
        let other = slim["other_issue"]["key"].as_str().expect("other key");
        let relation = slim["relation"].as_str().expect("relation");
        assert_eq!(
            plan_link(&types, "PROJ-1", relation, other, None).unwrap(),
            link_plan("Blocks", "blocks", "PROJ-1", "PROJ-2")
        );

        let slim = slim_issue_link("PROJ-1", &inward_entry).expect("inward link");
        let other = slim["other_issue"]["key"].as_str().expect("other key");
        let relation = slim["relation"].as_str().expect("relation");
        assert_eq!(
            plan_link(&types, "PROJ-1", relation, other, None).unwrap(),
            link_plan("Blocks", "is blocked by", "PROJ-3", "PROJ-1")
        );
    }

    #[test]
    fn link_types_from_requires_an_issue_link_types_list() {
        assert_eq!(
            link_types_from(&json!({"oops": true})).unwrap_err(),
            ClientError::upstream("Jira link types response had no issueLinkTypes list")
        );
    }

    #[test]
    fn slim_link_type_nulls_missing_fields() {
        assert_eq!(
            slim_link_type(&json!({"id": "1", "name": "Blocks"})),
            json!({"id": "1", "name": "Blocks", "outward": null, "inward": null})
        );
    }
}
