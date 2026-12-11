use std::fs;

use serde_json::json;

use super::harness::Mcp;

const FIXTURE: &str = concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/src/contract_tests/fixtures/tools_list.json"
);

#[tokio::test]
async fn tools_list_matches_snapshot() {
    let mcp = Mcp::start().await;
    let resp = mcp.rpc("tools/list", json!({})).await;
    let mut tools = resp["result"]["tools"]
        .as_array()
        .cloned()
        .unwrap_or_else(|| panic!("tools/list has no tools array: {resp:#}"));
    assert_eq!(tools.len(), 73, "expected 73 tools");
    tools.sort_by(|a, b| a["name"].as_str().cmp(&b["name"].as_str()));

    let mut actual = serde_json::to_string_pretty(&tools).expect("serialize tools");
    actual.push('\n');
    if std::env::var("UPDATE_TOOLS_SNAPSHOT").as_deref() == Ok("1") {
        fs::write(FIXTURE, &actual).expect("write tools snapshot");
        return;
    }
    let expected = fs::read_to_string(FIXTURE).expect("read tools snapshot");
    assert!(
        actual == expected,
        "tools/list differs from {FIXTURE}; rerun with UPDATE_TOOLS_SNAPSHOT=1 cargo test tools_list_matches_snapshot and review the diff"
    );
}

const READ_ONLY: [&str; 37] = [
    "jira_get_issue",
    "jira_list_project_versions",
    "jira_list_link_types",
    "jira_list_issue_links",
    "jira_get_transitions",
    "jira_get_issue_history",
    "jira_list_boards",
    "jira_board_issues",
    "jira_list_sprints",
    "jira_search",
    "jira_search_users",
    "jira_list_attachments",
    "confluence_search",
    "confluence_get_page",
    "bitbucket_list_repositories",
    "bitbucket_get_repository",
    "bitbucket_list_branches",
    "bitbucket_list_tags",
    "bitbucket_list_pull_requests",
    "bitbucket_get_pull_request",
    "bitbucket_get_pull_request_diff",
    "bitbucket_get_pull_request_diffstat",
    "bitbucket_list_pull_request_comments",
    "bitbucket_get_pull_request_comment",
    "bitbucket_list_commits",
    "bitbucket_get_commit",
    "bitbucket_get_file",
    "bitbucket_file_history",
    "bitbucket_list_pull_request_activity",
    "bitbucket_search_users",
    "bitbucket_list_pipelines",
    "bitbucket_get_pipeline",
    "bitbucket_list_pipeline_steps",
    "bitbucket_get_pipeline_step_log",
    "bitbucket_list_deployments",
    "bitbucket_list_deployment_environments",
    "bitbucket_list_pipeline_variables",
];

const ADDITIVE: [&str; 12] = [
    "jira_add_comment",
    "jira_create_issue",
    "jira_add_attachment",
    "jira_get_attachment_upload_url",
    "confluence_create_page",
    "bitbucket_create_pull_request",
    "bitbucket_create_pull_request_comment",
    "bitbucket_reply_pull_request_comment",
    "bitbucket_approve_pull_request",
    "bitbucket_request_changes",
    "bitbucket_create_pipeline_variable",
    "jira_link_issues",
];

const DESTRUCTIVE: [&str; 24] = [
    "jira_transition_issue",
    "jira_move_to_board",
    "jira_move_to_backlog",
    "jira_move_to_sprint",
    "confluence_update_page",
    "bitbucket_unapprove_pull_request",
    "bitbucket_remove_request_changes",
    "bitbucket_decline_pull_request",
    "bitbucket_merge_pull_request",
    "bitbucket_stop_pipeline",
    "bitbucket_trigger_pipeline",
    "jira_update_description",
    "jira_update_summary",
    "jira_update_fields",
    "jira_update_comment",
    "jira_set_assignee",
    "jira_delete_comment",
    "jira_delete_issue_link",
    "jira_delete_attachment",
    "bitbucket_update_pull_request",
    "bitbucket_update_pull_request_comment",
    "bitbucket_delete_pull_request_comment",
    "bitbucket_update_pipeline_variable",
    "bitbucket_delete_pipeline_variable",
];

const IDEMPOTENT: [&str; 14] = [
    "jira_link_issues",
    "jira_update_description",
    "jira_update_summary",
    "jira_update_fields",
    "jira_update_comment",
    "jira_set_assignee",
    "jira_delete_comment",
    "jira_delete_issue_link",
    "jira_delete_attachment",
    "bitbucket_update_pull_request",
    "bitbucket_update_pull_request_comment",
    "bitbucket_delete_pull_request_comment",
    "bitbucket_update_pipeline_variable",
    "bitbucket_delete_pipeline_variable",
];

#[tokio::test]
async fn every_tool_declares_its_hints() {
    let mcp = Mcp::start().await;
    let resp = mcp.rpc("tools/list", json!({})).await;
    let tools = resp["result"]["tools"]
        .as_array()
        .unwrap_or_else(|| panic!("tools/list has no tools array: {resp:#}"));
    assert_eq!(tools.len(), 73, "expected 73 tools");

    let names: Vec<&str> = tools
        .iter()
        .map(|t| {
            t["name"]
                .as_str()
                .unwrap_or_else(|| panic!("tool has no name: {t:#}"))
        })
        .collect();
    let mut listed: Vec<&str> = READ_ONLY
        .iter()
        .chain(&ADDITIVE)
        .chain(&DESTRUCTIVE)
        .copied()
        .collect();
    listed.sort_unstable();
    listed.dedup();
    assert_eq!(listed.len(), 73, "a name is in two hint groups");
    for name in listed.iter().chain(&IDEMPOTENT) {
        assert!(
            names.contains(name),
            "{name} is in a hint list but is not a tool"
        );
    }

    for tool in tools {
        let name = tool["name"].as_str().unwrap_or_default();
        let in_read = READ_ONLY.contains(&name);
        let in_additive = ADDITIVE.contains(&name);
        let in_destructive = DESTRUCTIVE.contains(&name);
        assert_eq!(
            usize::from(in_read) + usize::from(in_additive) + usize::from(in_destructive),
            1,
            "{name} must be in exactly one of READ_ONLY, ADDITIVE, DESTRUCTIVE"
        );

        let ann = &tool["annotations"];
        assert!(ann.is_object(), "{name} has no annotations object");
        if in_read {
            assert_eq!(ann["readOnlyHint"], json!(true), "{name} readOnlyHint");
            assert!(
                ann.get("destructiveHint").is_none(),
                "{name} sets destructiveHint"
            );
        } else if in_additive {
            assert_eq!(ann["readOnlyHint"], json!(false), "{name} readOnlyHint");
            assert_eq!(
                ann["destructiveHint"],
                json!(false),
                "{name} destructiveHint"
            );
        } else {
            assert_eq!(ann["readOnlyHint"], json!(false), "{name} readOnlyHint");
            assert_eq!(
                ann["destructiveHint"],
                json!(true),
                "{name} destructiveHint"
            );
        }

        if IDEMPOTENT.contains(&name) {
            assert_eq!(ann["idempotentHint"], json!(true), "{name} idempotentHint");
        } else {
            assert!(
                ann.get("idempotentHint").is_none(),
                "{name} sets idempotentHint"
            );
        }
    }
}
