//! `request_input`: mark a stalled task or issue as `needs_input` waiting on a
//! person, with the question written under its `## Needs input` heading, in one
//! call.
//!
//! Both ends are resolved and checked before anything is written, so a bad or
//! ambiguous id or title leaves the graph untouched.

use std::sync::Arc;
use std::time::Duration;

use nodespace_agent::local_agent::tools::GraphToolExecutor;
use nodespace_agent::{AgentToolExecutor, ToolError};
use nodespace_core::db::SqliteStore;
use nodespace_core::models::{Node, NodeUpdate};
use nodespace_core::services::{CreateNodeParams, InsertPositionOwned, NodeService};
use nodespace_core::PlaybookEngine;
use serde_json::{json, Value};
use tempfile::TempDir;
use tokio::sync::{watch, RwLock};

const ANOOP: &str = "6c2d8b41-3f5e-4a79-8b24-8d1e9f7a2b01";
const MARA: &str = "6c2d8b41-3f5e-4a79-8b24-8d1e9f7a2b02";
const INGRID: &str = "6c2d8b41-3f5e-4a79-8b24-8d1e9f7a2b08";
const STOPPED: &str = "6c2d8b41-3f5e-4a79-8b24-8d1e9f7a2b03";
const PROJECT: &str = "6c2d8b41-3f5e-4a79-8b24-8d1e9f7a2b04";
const LOOSE: &str = "6c2d8b41-3f5e-4a79-8b24-8d1e9f7a2b05";

const QUESTION: &str = "Does the migration guide cover the v1 export format or only v2?";

/// A graph with three people, a stopped task Mara owns inside a project, and a
/// task that sits in no project.
async fn executor() -> (GraphToolExecutor, Arc<NodeService>, TempDir) {
    let tmp = TempDir::new().unwrap();
    let mut store: Arc<SqliteStore> =
        Arc::new(SqliteStore::new(tmp.path().join("test.db")).await.unwrap());
    let ns = Arc::new(NodeService::new(&mut store).await.unwrap());

    for (id, first, last) in [
        (ANOOP, "Anoop", "Nair"),
        (MARA, "Mara", "Quint"),
        (INGRID, "Ingrid", "Solberg"),
    ] {
        ns.create_node(Node::new_with_id(
            id.to_string(),
            "person".to_string(),
            String::new(),
            json!({ "first_name": first, "last_name": last }),
        ))
        .await
        .unwrap();
    }
    ns.create_node(Node::new_with_id(
        PROJECT.to_string(),
        "project".to_string(),
        "Migration".to_string(),
        json!({}),
    ))
    .await
    .unwrap();
    for (id, title) in [
        (STOPPED, "Write the migration guide"),
        (LOOSE, "Tidy the wiki"),
    ] {
        ns.create_node(Node::new_with_id(
            id.to_string(),
            "task".to_string(),
            title.to_string(),
            json!({ "status": "in_progress" }),
        ))
        .await
        .unwrap();
        ns.create_relationship(MARA, "tasks", id, json!({}))
            .await
            .unwrap();
    }
    ns.create_relationship(PROJECT, "tasks", STOPPED, json!({}))
        .await
        .unwrap();

    let executor = GraphToolExecutor {
        node_service: Some(ns.clone()),
        embedding_service: Arc::new(RwLock::new(None)),
        inference_engine: None,
        playbook_lifecycle: None,
    };
    (executor, ns, tmp)
}

/// The ids at the far end of `relationship` from `id`, as bare ids.
async fn related(
    executor: &GraphToolExecutor,
    id: &str,
    relationship: &str,
    dir: &str,
) -> Vec<String> {
    let result = executor
        .execute(
            "get_related_nodes",
            json!({ "id": id, "relationship_type": relationship, "direction": dir }),
        )
        .await
        .expect("get_related_nodes must run");
    let mut ids: Vec<String> = result.result["nodes"]
        .as_array()
        .unwrap()
        .iter()
        .map(|n| {
            n["id"]
                .as_str()
                .unwrap()
                .trim_start_matches("nodespace://")
                .to_string()
        })
        .collect();
    ids.sort();
    ids
}

fn bare(result: &Value, key: &str) -> String {
    result[key]
        .as_str()
        .unwrap()
        .trim_start_matches("nodespace://")
        .to_string()
}

async fn task_count(executor: &GraphToolExecutor) -> usize {
    let result = executor
        .execute("search_nodes", json!({ "node_type": "task" }))
        .await
        .expect("search_nodes must run");
    result.result["nodes"].as_array().unwrap().len()
}

#[tokio::test(flavor = "multi_thread")]
async fn one_call_writes_question_under_needs_input_links_waiting_on_and_sets_status() {
    let (executor, ns, _tmp) = executor().await;
    let before = task_count(&executor).await;

    let result = executor
        .execute(
            "request_input",
            json!({ "question": QUESTION, "waiting_on": ANOOP, "task": STOPPED }),
        )
        .await
        .expect("request_input must run");
    assert!(!result.is_error, "{:?}", result.result);

    // No separate task is created.
    assert_eq!(task_count(&executor).await, before);
    assert_eq!(bare(&result.result, "id"), STOPPED);
    assert_eq!(bare(&result.result, "waiting_on"), ANOOP);
    assert_eq!(result.result["status"], "needs_input");

    // Stalled task takes needs_input, waits on Anoop, and keeps Mara as assignee.
    let stopped = ns.get_node(STOPPED).await.unwrap().unwrap();
    assert_eq!(stopped.properties["task"]["status"], "needs_input");
    assert_eq!(
        related(&executor, STOPPED, "waiting_on", "out").await,
        [ANOOP]
    );
    assert!(related(&executor, MARA, "tasks", "out")
        .await
        .contains(&STOPPED.to_string()));

    // Question sits under a `## Needs input` header child of the stalled task.
    let header_id = bare(&result.result, "header_id");
    let question_id = bare(&result.result, "question_id");
    let header = ns.get_node(&header_id).await.unwrap().unwrap();
    assert_eq!(header.node_type, "header");
    assert_eq!(header.content, "## Needs input");
    let question = ns.get_node(&question_id).await.unwrap().unwrap();
    assert_eq!(question.node_type, "text");
    assert_eq!(question.content, QUESTION);
    assert!(related(&executor, STOPPED, "has_child", "out")
        .await
        .contains(&header_id));
    assert!(related(&executor, &header_id, "has_child", "out")
        .await
        .contains(&question_id));

    // A second call naming Ingrid reuses the existing Needs input heading and
    // replaces Anoop as waiting_on.
    let second = executor
        .execute(
            "request_input",
            json!({ "question": "Also confirm the deadline?", "waiting_on": INGRID, "task": STOPPED }),
        )
        .await
        .expect("second request_input must run");
    assert_eq!(bare(&second.result, "header_id"), header_id);
    assert_eq!(
        related(&executor, STOPPED, "waiting_on", "out").await,
        [INGRID]
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_person_that_does_not_exist_refuses_with_nothing_written() {
    let (executor, ns, _tmp) = executor().await;
    let before = ns.get_node(STOPPED).await.unwrap().unwrap();

    let error = executor
        .execute(
            "request_input",
            json!({
                "question": QUESTION,
                "waiting_on": "6c2d8b41-3f5e-4a79-8b24-ffffffffffff",
                "task": STOPPED
            }),
        )
        .await
        .expect_err("a missing person must be refused");

    assert!(
        matches!(&error, ToolError::UnresolvedId { tool, .. } if tool == "request_input"),
        "{error:?}"
    );
    let after = ns.get_node(STOPPED).await.unwrap().unwrap();
    assert_eq!(after.version, before.version);
    assert!(ns.get_children(STOPPED).await.unwrap().is_empty());
}

#[tokio::test(flavor = "multi_thread")]
async fn ids_given_the_wrong_way_round_name_the_fix_and_write_nothing() {
    let (executor, ns, _tmp) = executor().await;
    let before = ns.get_node(STOPPED).await.unwrap().unwrap();

    let error = executor
        .execute(
            "request_input",
            json!({ "question": QUESTION, "waiting_on": STOPPED, "task": ANOOP }),
        )
        .await
        .expect_err("swapped ids must be refused");

    let ToolError::InvalidArguments { reason, .. } = &error else {
        panic!("expected InvalidArguments, got {error:?}");
    };
    assert!(reason.contains("'waiting_on' must be a person"), "{reason}");
    assert_eq!(
        ns.get_node(STOPPED).await.unwrap().unwrap().version,
        before.version
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn an_empty_question_is_refused() {
    let (executor, ns, _tmp) = executor().await;
    let before = ns.get_node(STOPPED).await.unwrap().unwrap();

    let error = executor
        .execute(
            "request_input",
            json!({ "question": "   ", "waiting_on": ANOOP, "task": STOPPED }),
        )
        .await
        .expect_err("an empty question must be refused");

    assert!(
        matches!(error, ToolError::InvalidArguments { .. }),
        "{error:?}"
    );
    assert_eq!(
        ns.get_node(STOPPED).await.unwrap().unwrap().version,
        before.version
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn the_task_and_the_person_may_be_named_by_title() {
    let (executor, ns, _tmp) = executor().await;

    let result = executor
        .execute(
            "request_input",
            json!({
                "question": QUESTION,
                "waiting_on": "anoop nair",
                "task": "Write the migration guide"
            }),
        )
        .await
        .expect("a title that names one node must resolve");

    assert_eq!(bare(&result.result, "id"), STOPPED);
    assert_eq!(bare(&result.result, "waiting_on"), ANOOP);
    assert_eq!(
        ns.get_node(STOPPED).await.unwrap().unwrap().properties["task"]["status"],
        "needs_input"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_title_nothing_has_is_a_missing_node() {
    let (executor, _ns, _tmp) = executor().await;

    let error = executor
        .execute(
            "request_input",
            json!({
                "question": QUESTION,
                "waiting_on": ANOOP,
                "task": "Write the changelog"
            }),
        )
        .await
        .expect_err("an unknown title must be refused");

    assert!(
        matches!(&error, ToolError::UnresolvedId { id, .. } if id == "Write the changelog"),
        "{error:?}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_title_two_tasks_share_is_refused_with_their_ids() {
    let (executor, ns, _tmp) = executor().await;
    const TWIN: &str = "6c2d8b41-3f5e-4a79-8b24-8d1e9f7a2b06";
    ns.create_node(Node::new_with_id(
        TWIN.to_string(),
        "task".to_string(),
        "Write the migration guide".to_string(),
        json!({}),
    ))
    .await
    .unwrap();

    let error = executor
        .execute(
            "request_input",
            json!({
                "question": QUESTION,
                "waiting_on": ANOOP,
                "task": "Write the migration guide"
            }),
        )
        .await
        .expect_err("a shared title must be refused");

    let ToolError::InvalidArguments { reason, .. } = &error else {
        panic!("expected InvalidArguments, got {error:?}");
    };
    assert!(
        reason.contains(STOPPED) && reason.contains(TWIN),
        "{reason}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn an_archived_person_named_by_id_is_a_missing_node() {
    let (executor, ns, _tmp) = executor().await;
    const GONE: &str = "6c2d8b41-3f5e-4a79-8b24-8d1e9f7a2b07";
    nodespace_core::ops::node_ops::create_node(
        &ns,
        nodespace_core::ops::node_ops::CreateNodeInput {
            id: Some(GONE.to_string()),
            node_type: "person".to_string(),
            content: String::new(),
            parent_id: None,
            position: nodespace_core::services::InsertPositionOwned::End,
            properties: json!({ "first_name": "Gone", "last_name": "Person" }),
            collections: Vec::new(),
            collection_ids: Vec::new(),
            lifecycle_status: Some("archived".to_string()),
            relationships: Vec::new(),
        },
    )
    .await
    .unwrap();

    let error = executor
        .execute(
            "request_input",
            json!({ "question": QUESTION, "waiting_on": GONE, "task": STOPPED }),
        )
        .await
        .expect_err("an archived person must be refused");

    assert!(
        matches!(&error, ToolError::UnresolvedId { id, .. } if id == GONE),
        "{error:?}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_short_title_many_tasks_contain_still_finds_the_exact_one() {
    let (executor, ns, _tmp) = executor().await;
    for i in 0..60 {
        ns.create_node(Node::new_with_id(
            format!("7d3e9c52-4a6f-4b8a-9c35-9e2f0a8b3c{i:02}"),
            "task".to_string(),
            format!("Fix the Docs {i:02}"),
            json!({}),
        ))
        .await
        .unwrap();
    }
    ns.create_node(Node::new_with_id(
        "7d3e9c52-4a6f-4b8a-9c35-9e2f0a8b3cff".to_string(),
        "task".to_string(),
        "Docs".to_string(),
        json!({}),
    ))
    .await
    .unwrap();

    let result = executor
        .execute(
            "request_input",
            json!({ "question": QUESTION, "waiting_on": ANOOP, "task": "Docs" }),
        )
        .await
        .expect("the exact title must be found among the substring matches");

    assert_eq!(
        bare(&result.result, "id"),
        "7d3e9c52-4a6f-4b8a-9c35-9e2f0a8b3cff"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn works_on_a_task_with_no_project() {
    let (executor, ns, _tmp) = executor().await;

    let result = executor
        .execute(
            "request_input",
            json!({ "question": QUESTION, "waiting_on": ANOOP, "task": LOOSE }),
        )
        .await
        .expect("request_input must run");
    assert_eq!(bare(&result.result, "id"), LOOSE);
    assert_eq!(
        ns.get_node(LOOSE).await.unwrap().unwrap().properties["task"]["status"],
        "needs_input"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_refused_status_move_rolls_back_the_question_and_waiting_on() {
    let (executor, ns, _tmp) = executor().await;

    // Seed a custom Play that refuses moving any task to `needs_input`, so
    // `request_input` reaches the final status update and hits a refusal.
    let play_id = ns
        .create_node(Node::new(
            "play".to_string(),
            "Block needs_input for rollback test".to_string(),
            json!({
                "enabled": true,
                "rules": [{
                    "name": "reject-all-needs-input",
                    "description": "Reject all moves to needs_input for rollback test",
                    "class": "invariant",
                    "trigger": {
                        "type": "graph_event",
                        "on": "property_changed",
                        "select": { "target_type": "task" },
                        "property_key": "task.status"
                    },
                    "conditions": [{
                        "expr": "node.status == 'needs_input'",
                        "description": "The task is being moved to needs_input"
                    }],
                    "actions": [{
                        "action_type": "reject",
                        "description": "Reject the status change for test",
                        "params": { "message": "needs_input is frozen for test" }
                    }]
                }]
            }),
        ))
        .await
        .unwrap();

    let engine = Arc::new(PlaybookEngine::new(ns.clone()));
    ns.set_playbook_lifecycle(engine.lifecycle().clone());
    let (shutdown_tx, shutdown_rx) = watch::channel(false);
    let engine_task = engine.clone();
    tokio::spawn(async move { engine_task.start(shutdown_rx).await });
    // The engine loads its Plays after `start` is spawned; wait until it runs
    // the refusing one, bounded so a Play that never loads fails the test.
    tokio::time::timeout(Duration::from_secs(30), async {
        while !engine.lifecycle().read().unwrap().is_running(&play_id) {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("the engine must load the refusing Play");

    // Case 1: no existing Needs input header, no prior waiting_on -> both the
    // newly created header/question and the new waiting_on link are rolled back.
    let err = executor
        .execute(
            "request_input",
            json!({ "question": QUESTION, "waiting_on": ANOOP, "task": STOPPED }),
        )
        .await
        .expect_err("refused status move must return an error");
    assert!(
        err.to_string().contains("needs_input is frozen for test"),
        "{err:?}"
    );
    assert!(
        ns.get_children(STOPPED).await.unwrap().is_empty(),
        "newly created header and question must be rolled back"
    );
    assert!(
        related(&executor, STOPPED, "waiting_on", "out")
            .await
            .is_empty(),
        "newly created waiting_on link must be rolled back"
    );

    // Case 2: pre-existing Needs input header and prior waiting_on (Ingrid) ->
    // only the newly created question node is deleted, the existing header stays,
    // and waiting_on is restored to Ingrid.
    let existing_header = ns
        .create_node_with_parent(CreateNodeParams {
            id: None,
            node_type: "header".to_string(),
            content: "## Needs input".to_string(),
            parent_id: Some(STOPPED.to_string()),
            position: InsertPositionOwned::End,
            properties: json!({}),
            lifecycle_status: None,
        })
        .await
        .unwrap();
    ns.create_relationship(STOPPED, "waiting_on", INGRID, json!({}))
        .await
        .unwrap();

    let err = executor
        .execute(
            "request_input",
            json!({ "question": QUESTION, "waiting_on": ANOOP, "task": STOPPED }),
        )
        .await
        .expect_err("second refused status move must return an error");
    assert!(
        err.to_string().contains("needs_input is frozen for test"),
        "{err:?}"
    );
    let task_children = ns.get_children(STOPPED).await.unwrap();
    assert_eq!(task_children.len(), 1, "existing header must remain");
    assert_eq!(task_children[0].id, existing_header);
    assert!(
        ns.get_children(&existing_header).await.unwrap().is_empty(),
        "newly created question under existing header must be rolled back"
    );
    assert_eq!(
        related(&executor, STOPPED, "waiting_on", "out").await,
        [INGRID],
        "previous waiting_on person must be restored"
    );

    let _ = shutdown_tx.send(true);
}

#[tokio::test(flavor = "multi_thread")]
async fn an_archived_needs_input_header_is_not_reused() {
    let (executor, ns, _tmp) = executor().await;

    let archived_header = ns
        .create_node_with_parent(CreateNodeParams {
            id: None,
            node_type: "header".to_string(),
            content: "## Needs input".to_string(),
            parent_id: Some(STOPPED.to_string()),
            position: InsertPositionOwned::End,
            properties: json!({}),
            lifecycle_status: None,
        })
        .await
        .unwrap();
    ns.update_node(
        &archived_header,
        1,
        NodeUpdate {
            lifecycle_status: Some("archived".to_string()),
            ..Default::default()
        },
    )
    .await
    .unwrap();

    let result = executor
        .execute(
            "request_input",
            json!({ "question": QUESTION, "waiting_on": ANOOP, "task": STOPPED }),
        )
        .await
        .expect("request_input must create a fresh active header");
    let header_id = bare(&result.result, "header_id");
    assert_ne!(
        header_id, archived_header,
        "must not reuse an archived Needs input header"
    );
}
