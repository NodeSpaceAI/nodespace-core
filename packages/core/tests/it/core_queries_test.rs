//! The saved queries every database is seeded with (ADR-092 §7 and §8): the
//! two status boards, "Ready issues" and the three review queues, and that a
//! user's edit to one survives a reopen.
//!
//! It also pins what the four task-level lists that are no longer seeded
//! mean ("Ready tasks", "In progress", "Needs shaping" and "Waiting on you";
//! ADR-099). Their definitions are kept in `fixtures/removed_task_queues.json`
//! and built here as ordinary saved queries, so the conditions a rule or skill
//! now carries are checked against the behaviour they had.

use anyhow::Result;
use nodespace_core::db::SqliteStore;
use nodespace_core::markdown::{prepare_nodes_from_template, NodeTemplate, SeedTier};
use nodespace_core::models::{Node, NodeUpdate, QueryFields};
use nodespace_core::ops::query_ops::{run_saved_query_nodes, AgentFilterItem, RunSavedQueryInput};
use nodespace_core::services::query_service::core_queries::{
    core_query_templates, AWAITING_REVIEW_QUERY_ID, CHANGES_REQUESTED_QUERY_ID, CORE_QUERY_IDS,
    READY_ISSUES_QUERY_ID, READY_TO_MERGE_QUERY_ID, WAITING_ON_YOU_QUERY_ID,
};
use nodespace_core::services::{CreateNodeParams, InsertPositionOwned, NodeService};
use serde_json::{json, Value};
use std::path::Path;
use std::sync::Arc;
use tempfile::TempDir;

async fn open(path: &Path) -> Result<Arc<NodeService>> {
    let mut store = Arc::new(SqliteStore::new(path.to_path_buf()).await?);
    Ok(Arc::new(NodeService::new(&mut store).await?))
}

async fn test_service() -> Result<(Arc<NodeService>, TempDir)> {
    let temp_dir = TempDir::new()?;
    let service = open(&temp_dir.path().join("test.db")).await?;
    Ok((service, temp_dir))
}

/// One of the four task-level lists core no longer seeds, built as an
/// ordinary saved query with the title it had. Returns its node id.
pub(crate) async fn define_removed_queue(service: &NodeService, title: &str) -> String {
    let definitions: Value =
        serde_json::from_str(include_str!("../fixtures/removed_task_queues.json")).unwrap();
    let definition = &definitions[title];
    assert!(definition.is_object(), "no removed list titled {title}");
    let template = NodeTemplate {
        id: uuid::Uuid::new_v4().to_string(),
        title: title.to_string(),
        markdown_content: String::new(),
        root_node_type: "query".to_string(),
        root_properties: json!({
            "target_type": definition["target_type"],
            "filters": definition["filters"],
            "sorting": definition["sorting"],
            "limit": null,
            "generated_by": "user",
            "view_config": null,
        }),
        child_node_type: None,
        tier: SeedTier::System,
    };
    let id = template.id.clone();
    let nodes = prepare_nodes_from_template(&template).unwrap();
    service
        .seed_nodes_from_templates(vec![nodes])
        .await
        .unwrap();
    id
}

/// A service holding the three removed lists beside the seeded queries.
async fn test_service_with_removed_queues() -> Result<(Arc<NodeService>, TempDir)> {
    let (service, tmp) = test_service().await?;
    for title in ["Ready tasks", "In progress", "Needs shaping"] {
        define_removed_queue(&service, title).await;
    }
    Ok((service, tmp))
}

async fn create(service: &NodeService, node_type: &str, content: &str, props: Value) -> String {
    service
        .create_node(Node::new(node_type.to_string(), content.to_string(), props))
        .await
        .unwrap_or_else(|e| panic!("creating the {node_type} '{content}' failed: {e}"))
}

async fn create_child(
    service: &NodeService,
    parent: &str,
    node_type: &str,
    content: &str,
) -> String {
    service
        .create_node_with_parent(CreateNodeParams {
            id: None,
            node_type: node_type.to_string(),
            content: content.to_string(),
            parent_id: Some(parent.to_string()),
            position: InsertPositionOwned::End,
            properties: json!({}),
            lifecycle_status: None,
        })
        .await
        .unwrap_or_else(|e| panic!("placing '{content}' under {parent} failed: {e}"))
}

async fn link(service: &NodeService, from: &str, name: &str, to: &str) {
    service
        .create_relationship(from, name, to, json!({}))
        .await
        .unwrap_or_else(|e| panic!("linking {from} -{name}-> {to} failed: {e}"));
}

async fn set(service: &NodeService, id: &str, properties: Value) {
    let version = service.get_node(id).await.unwrap().unwrap().version;
    service
        .update_node(id, version, NodeUpdate::new().with_properties(properties))
        .await
        .unwrap_or_else(|e| panic!("updating {id} failed: {e}"));
}

/// An open task with one unchecked checklist item.
async fn ready_task(service: &NodeService, name: &str, props: Value) -> String {
    let id = create(service, "task", name, props).await;
    create_child(service, &id, "checkbox", "- [ ] It works").await;
    id
}

/// The titles a saved query returns, in the order it returns them.
async fn run(service: &Arc<NodeService>, query: &str) -> Vec<String> {
    run_with(service, query, Vec::new()).await
}

/// [`run`], with `filters` ANDed with the stored ones for this run.
async fn run_with(
    service: &Arc<NodeService>,
    query: &str,
    filters: Vec<AgentFilterItem>,
) -> Vec<String> {
    run_saved_query_nodes(
        service,
        RunSavedQueryInput {
            query: query.to_string(),
            filters,
            limit: None,
            max_rows: None,
        },
    )
    .await
    .unwrap_or_else(|e| panic!("running '{query}' failed: {e}"))
    .nodes
    .into_iter()
    .map(|node| node.content)
    .collect()
}

#[tokio::test]
async fn every_database_is_seeded_with_the_seven_queries_under_their_fixed_ids() -> Result<()> {
    let (service, _tmp) = test_service().await?;

    let mut titles = Vec::new();
    for id in CORE_QUERY_IDS {
        let node = service
            .get_node(id)
            .await?
            .unwrap_or_else(|| panic!("no seeded query with id {id}"));
        assert_eq!(node.node_type, "query");
        // A saved view is listed under the one type it targets.
        assert_ne!(QueryFields::from_node(&node)?.target_type, "*");
        titles.push(node.content);
    }
    assert_eq!(
        titles,
        [
            "Specs by status",
            "Decisions by status",
            "Ready issues",
            "Awaiting review",
            "Changes requested",
            "Ready to merge",
            "Waiting on you"
        ]
    );

    // The three remaining task-level lists are filters a procedure carries.
    assert_eq!(CORE_QUERY_IDS.len(), 7);
    for title in ["Ready tasks", "In progress", "Needs shaping"] {
        assert!(!titles.iter().any(|t| t == title), "{title} is seeded");
    }

    // They are what a listing of saved queries returns, and nothing else is.
    let mut listed: Vec<String> = service
        .query_nodes_by_type("query", false)
        .await?
        .into_iter()
        .map(|node| node.id)
        .collect();
    listed.sort();
    let mut expected: Vec<String> = CORE_QUERY_IDS.iter().map(|id| id.to_string()).collect();
    expected.sort();
    assert_eq!(listed, expected);
    Ok(())
}

/// Each condition of "Ready tasks" excludes a task on its own, and a task
/// with a checklist and no blocker is ready.
#[tokio::test]
async fn ready_tasks_keeps_an_open_unblocked_task_with_a_checklist() -> Result<()> {
    let (service, _tmp) = test_service_with_removed_queues().await?;

    // Ready: a checklist, no blocker.
    ready_task(&service, "ready", json!({})).await;

    // Excluded by status alone.
    let started = ready_task(&service, "started", json!({})).await;
    set(&service, &started, json!({ "status": "in_progress" })).await;

    // Excluded by having no checkbox child alone: a text child is not one.
    let no_checklist = create(&service, "task", "no checklist", json!({})).await;
    create_child(&service, &no_checklist, "text", "Notes").await;

    // Excluded by an unfinished blocker alone.
    let blocker = ready_task(&service, "blocker", json!({})).await;
    let blocked = ready_task(&service, "blocked", json!({})).await;
    link(&service, &blocker, "blocks", &blocked).await;

    // Kept: its only blocker is finished.
    let finished = ready_task(&service, "finished blocker", json!({})).await;
    let unblocked = ready_task(&service, "unblocked", json!({})).await;
    link(&service, &finished, "blocks", &unblocked).await;
    set(&service, &finished, json!({ "status": "cancelled" })).await;

    let mut ready = run(&service, "Ready tasks").await;
    ready.sort();
    assert_eq!(ready, ["blocker", "ready", "unblocked"]);
    Ok(())
}

#[tokio::test]
async fn ready_tasks_are_ordered_by_priority_then_by_creation_time() -> Result<()> {
    let (service, _tmp) = test_service_with_removed_queues().await?;

    ready_task(&service, "low", json!({ "priority": "low" })).await;
    ready_task(&service, "first high", json!({ "priority": "high" })).await;
    ready_task(&service, "highest", json!({ "priority": "highest" })).await;
    ready_task(&service, "second high", json!({ "priority": "high" })).await;

    assert_eq!(
        run(&service, "Ready tasks").await,
        ["highest", "first high", "second high", "low"]
    );
    Ok(())
}

/// A task is in exactly the queue of the stage it is in.
#[tokio::test]
async fn a_task_moves_from_queue_to_queue_with_its_status() -> Result<()> {
    let (service, _tmp) = test_service_with_removed_queues().await?;
    let task = ready_task(&service, "the task", json!({})).await;
    let queues = ["Ready tasks", "In progress"];

    for (status, queue) in [
        ("open", Some("Ready tasks")),
        ("in_progress", Some("In progress")),
        // A plain task in review is in no queue: Awaiting review lists issues.
        ("in_review", None),
        ("cancelled", None),
    ] {
        set(&service, &task, json!({ "status": status })).await;
        for candidate in queues {
            let listed = !run(&service, candidate).await.is_empty();
            assert_eq!(
                listed,
                Some(candidate) == queue,
                "a task that is {status} and the queue {candidate}"
            );
        }
    }
    Ok(())
}

/// An issue is in exactly the queue of the status it stores: the three queues
/// that follow it through review are written against `issue`, where
/// `ready_to_merge` is not `in_review`. "In progress" is written against
/// `task`, where `changes_requested` reads as `in_progress`, and compares the
/// stored value to leave the issue to "Changes requested" alone.
#[tokio::test]
async fn an_issue_is_in_the_review_queue_of_the_status_it_stores() -> Result<()> {
    let (service, _tmp) = test_service_with_removed_queues().await?;
    let issue = create(&service, "issue", "the issue", json!({})).await;
    create_child(&service, &issue, "checkbox", "- [x] It works").await;
    let queues = [
        "In progress",
        AWAITING_REVIEW_QUERY_ID,
        CHANGES_REQUESTED_QUERY_ID,
        READY_TO_MERGE_QUERY_ID,
    ];

    for (status, queue) in [
        ("in_progress", Some("In progress")),
        ("in_review", Some(AWAITING_REVIEW_QUERY_ID)),
        ("changes_requested", Some(CHANGES_REQUESTED_QUERY_ID)),
        ("in_review", Some(AWAITING_REVIEW_QUERY_ID)),
        ("ready_to_merge", Some(READY_TO_MERGE_QUERY_ID)),
        ("done", None),
    ] {
        set(&service, &issue, json!({ "status": status })).await;
        for candidate in queues {
            let listed = !run(&service, candidate).await.is_empty();
            assert_eq!(
                listed,
                Some(candidate) == queue,
                "an issue that is {status} and the queue {candidate}"
            );
        }
    }
    Ok(())
}

/// A plain task has neither review status, so none of the issue queues lists
/// it, in review or out of it.
#[tokio::test]
async fn a_plain_task_is_in_none_of_the_issue_review_queues() -> Result<()> {
    let (service, _tmp) = test_service().await?;
    let task = ready_task(&service, "the task", json!({})).await;
    for status in ["in_progress", "in_review", "done"] {
        set(&service, &task, json!({ "status": status })).await;
        for queue in [
            AWAITING_REVIEW_QUERY_ID,
            CHANGES_REQUESTED_QUERY_ID,
            READY_TO_MERGE_QUERY_ID,
        ] {
            assert!(
                run(&service, queue).await.is_empty(),
                "a plain task that is {status} is in {queue}"
            );
        }
    }
    Ok(())
}

/// An issue in a software project, with one unchecked checklist item: the
/// rules start an issue only once it is in a project.
async fn ready_issue(service: &NodeService, project: &str, name: &str, props: Value) -> String {
    let id = create(service, "issue", name, props).await;
    create_child(service, &id, "checkbox", "- [ ] It works").await;
    link(service, project, "tasks", &id).await;
    id
}

/// "Ready issues" lists the open issues with a checklist and no unfinished
/// blocker, most urgent first, then oldest first. Each condition leaves an
/// issue out on its own, whatever its priority, and a plain task is never
/// listed. Its `permitted` condition needs the rules engine, so an issue the
/// rules would refuse to start is checked in the agent's workflow tests.
#[tokio::test]
async fn ready_issues_lists_the_open_unblocked_issues_with_a_checklist() -> Result<()> {
    let (service, _tmp) = test_service().await?;
    let project = create(&service, "software-project", "Core", json!({})).await;

    // Ready, listed by priority and then by age.
    ready_issue(&service, &project, "low", json!({ "priority": "low" })).await;
    ready_issue(
        &service,
        &project,
        "first high",
        json!({ "priority": "high" }),
    )
    .await;
    ready_issue(
        &service,
        &project,
        "highest",
        json!({ "priority": "highest" }),
    )
    .await;
    ready_issue(
        &service,
        &project,
        "second high",
        json!({ "priority": "high" }),
    )
    .await;
    // Ready: its only blocker is finished, and that blocker is not.
    let finished = ready_issue(&service, &project, "finished", json!({ "priority": "low" })).await;
    let freed = ready_issue(&service, &project, "freed", json!({ "priority": "low" })).await;
    link(&service, &finished, "blocks", &freed).await;
    set(&service, &finished, json!({ "status": "cancelled" })).await;

    // Not ready: an unfinished blocker, however its own status reads.
    let blocker = ready_issue(&service, &project, "blocker", json!({ "priority": "low" })).await;
    let blocked = ready_issue(
        &service,
        &project,
        "blocked",
        json!({ "priority": "highest" }),
    )
    .await;
    link(&service, &blocker, "blocks", &blocked).await;
    // Not ready: started.
    let started = ready_issue(
        &service,
        &project,
        "started",
        json!({ "priority": "highest" }),
    )
    .await;
    set(&service, &started, json!({ "status": "in_progress" })).await;
    // Not ready: no checklist, only notes.
    let bare = create(
        &service,
        "issue",
        "no checklist",
        json!({ "priority": "highest" }),
    )
    .await;
    create_child(&service, &bare, "text", "Notes").await;
    link(&service, &project, "tasks", &bare).await;
    // Not listed: a plain task, however ready.
    ready_task(&service, "plain task", json!({ "priority": "highest" })).await;

    assert_eq!(
        run(&service, READY_ISSUES_QUERY_ID).await,
        [
            "highest",
            "first high",
            "second high",
            "low",
            "freed",
            "blocker"
        ]
    );
    // It runs by its title as by its id.
    assert_eq!(
        run(&service, "Ready issues").await,
        run(&service, READY_ISSUES_QUERY_ID).await
    );
    Ok(())
}

/// Run with a project filter, "Ready issues" lists only that project's ready
/// issues.
#[tokio::test]
async fn ready_issues_with_a_project_filter_lists_that_project_only() -> Result<()> {
    let (service, _tmp) = test_service().await?;
    let core = create(&service, "software-project", "Core", json!({})).await;
    let sync = create(&service, "software-project", "Sync", json!({})).await;
    ready_issue(&service, &core, "core work", json!({})).await;
    ready_issue(&service, &sync, "sync work", json!({})).await;

    let mut everything = run(&service, "Ready issues").await;
    everything.sort();
    assert_eq!(everything, ["core work", "sync work"]);

    let in_project = |project: &str| -> Vec<AgentFilterItem> {
        vec![serde_json::from_value(json!({
            "type": "relationship", "operator": "equals",
            "path": ["project"], "node_id": project
        }))
        .unwrap()]
    };
    assert_eq!(
        run_with(&service, "Ready issues", in_project(&core)).await,
        ["core work"]
    );
    assert_eq!(
        run_with(&service, "Ready issues", in_project(&sync)).await,
        ["sync work"]
    );
    Ok(())
}

/// A task assigned to `person`, through the person's `tasks` relationship.
async fn assign(service: &NodeService, person: &str, task: &str) {
    link(service, person, "tasks", task).await;
}

/// A person who is not the one who owns the database.
async fn another_person(service: &NodeService) -> String {
    create(
        service,
        "person",
        "",
        json!({ "first_name": "Sam", "last_name": "Other" }),
    )
    .await
}

/// "Needs shaping" lists an open task with no checkbox child, the one typed
/// in by hand, and leaves out a task that has a checklist or has moved on.
#[tokio::test]
async fn needs_shaping_lists_an_open_task_with_no_checklist() -> Result<()> {
    let (service, _tmp) = test_service_with_removed_queues().await?;

    create(&service, "task", "typed by hand", json!({})).await;
    let notes_only = create(&service, "task", "notes only", json!({})).await;
    create_child(&service, &notes_only, "text", "Some notes").await;

    ready_task(&service, "has a checklist", json!({})).await;
    let started = create(&service, "task", "started", json!({})).await;
    set(&service, &started, json!({ "status": "in_progress" })).await;

    // A question task has no checklist and blocks the task it stopped: it is
    // answered from Waiting on you, not shaped.
    let stopped = ready_task(&service, "stopped work", json!({})).await;
    let question = create(&service, "task", "a question", json!({})).await;
    link(&service, &question, "blocks", &stopped).await;

    let mut listed = run(&service, "Needs shaping").await;
    listed.sort();
    assert_eq!(listed, ["notes only", "typed by hand"]);

    // Writing the checklist is what takes it out, and puts it in Ready tasks.
    let shaped = create(&service, "task", "shaped", json!({})).await;
    assert!(run(&service, "Needs shaping")
        .await
        .contains(&"shaped".to_string()));
    create_child(&service, &shaped, "checkbox", "- [ ] It works").await;
    assert!(!run(&service, "Needs shaping")
        .await
        .contains(&"shaped".to_string()));
    assert!(run(&service, "Ready tasks")
        .await
        .contains(&"shaped".to_string()));
    Ok(())
}

/// A task or issue that cannot go on without a person takes `needs_input` and
/// names that person in `waiting_on`. It leaves "Ready tasks" and "Ready
/// issues" while in `needs_input`, keeps its assignee, and appears in the
/// shipped "Waiting on you" query for the person it waits on and nobody else.
#[tokio::test]
async fn waiting_on_you_lists_tasks_and_issues_in_needs_input_for_the_reader() -> Result<()> {
    let (service, _tmp) = test_service_with_removed_queues().await?;
    let me = service.get_local_person().await?.unwrap().id;
    let teammate = another_person(&service).await;
    let project = create(&service, "software-project", "Core", json!({})).await;

    // A plain task and an issue, both assigned to the teammate.
    let task = ready_task(&service, "the task", json!({ "priority": "low" })).await;
    assign(&service, &teammate, &task).await;

    let issue = create(
        &service,
        "issue",
        "the issue",
        json!({ "priority": "high" }),
    )
    .await;
    create_child(&service, &issue, "checkbox", "- [ ] It works").await;
    link(&service, &project, "tasks", &issue).await;
    assign(&service, &teammate, &issue).await;

    // A task waiting on the teammate, not me.
    let theirs = ready_task(&service, "theirs", json!({ "priority": "highest" })).await;
    link(&service, &theirs, "waiting_on", &teammate).await;
    set(&service, &theirs, json!({ "status": "needs_input" })).await;

    // Both wait on me now: neither is ready, and both appear in Waiting on you,
    // highest priority first.
    link(&service, &task, "waiting_on", &me).await;
    set(&service, &task, json!({ "status": "needs_input" })).await;
    link(&service, &issue, "waiting_on", &me).await;
    set(&service, &issue, json!({ "status": "needs_input" })).await;

    assert!(!run(&service, "Ready tasks")
        .await
        .contains(&"the task".to_string()));
    assert!(!run(&service, "Ready issues")
        .await
        .contains(&"the issue".to_string()));
    assert_eq!(
        run(&service, "Waiting on you").await,
        ["the issue", "the task"]
    );
    assert_eq!(
        run(&service, WAITING_ON_YOU_QUERY_ID).await,
        ["the issue", "the task"]
    );

    // Assignee stays the teammate (tasks/in also includes the project).
    let assignee = service.get_related_nodes(&issue, "tasks", "in").await?;
    assert_eq!(
        assignee
            .iter()
            .filter(|n| n.node_type == "person")
            .map(|n| n.id.as_str())
            .collect::<Vec<_>>(),
        [teammate.as_str()]
    );

    // Moving back to open takes it out of Waiting on you (even if waiting_on
    // still exists) and puts it back in Ready issues.
    set(&service, &issue, json!({ "status": "open" })).await;
    assert_eq!(run(&service, "Waiting on you").await, ["the task"]);
    assert!(run(&service, "Ready issues")
        .await
        .contains(&"the issue".to_string()));

    // Replacing waiting_on with the teammate takes the task out of my queue.
    link(&service, &task, "waiting_on", &teammate).await;
    assert!(run(&service, "Waiting on you").await.is_empty());
    Ok(())
}

/// When one answer holds up several items, a separate question task takes
/// `needs_input` with `waiting_on` the person who owes the answer and `blocks`
/// the stalled items. Those items stay off "Ready issues" until the question
/// is finished or cancelled.
#[tokio::test]
async fn a_separate_question_task_in_needs_input_blocks_multiple_items() -> Result<()> {
    let (service, _tmp) = test_service_with_removed_queues().await?;
    let me = service.get_local_person().await?.unwrap().id;
    let project = create(&service, "software-project", "Core", json!({})).await;

    let work = create(&service, "issue", "the work", json!({})).await;
    create_child(&service, &work, "checkbox", "- [ ] It works").await;
    link(&service, &project, "tasks", &work).await;

    let question = create(&service, "task", "Which format?", json!({})).await;
    link(&service, &question, "waiting_on", &me).await;
    set(&service, &question, json!({ "status": "needs_input" })).await;
    link(&service, &question, "blocks", &work).await;

    assert_eq!(run(&service, "Waiting on you").await, ["Which format?"]);
    assert!(!run(&service, "Ready issues")
        .await
        .contains(&"the work".to_string()));

    set(&service, &question, json!({ "status": "done" })).await;
    assert!(run(&service, "Waiting on you").await.is_empty());
    assert!(run(&service, "Ready issues")
        .await
        .contains(&"the work".to_string()));
    Ok(())
}

/// An open task assigned to the reader is not in "Waiting on you": only
/// tasks in `needs_input` with `waiting_on` the reader are listed.
#[tokio::test]
async fn waiting_on_you_leaves_out_open_tasks_assigned_to_you() -> Result<()> {
    let (service, _tmp) = test_service().await?;
    let me = service.get_local_person().await?.unwrap().id;

    let mine = ready_task(&service, "my own work", json!({})).await;
    assign(&service, &me, &mine).await;
    assert!(run(&service, "Waiting on you").await.is_empty());
    Ok(())
}

/// ADR-072: a user's edit to a seeded query survives a reopen, and a reset
/// restores what ships.
#[tokio::test]
async fn an_edited_query_survives_a_reopen_and_a_reset_restores_it() -> Result<()> {
    for id in [AWAITING_REVIEW_QUERY_ID, READY_ISSUES_QUERY_ID] {
        let temp_dir = TempDir::new()?;
        let path = temp_dir.path().join("test.db");
        let limit = |node: &Node| QueryFields::from_node(node).unwrap().limit;

        {
            let service = open(&path).await?;
            set(&service, id, json!({ "limit": 3 })).await;
        }

        let service = open(&path).await?;
        let edited = service.get_node(id).await?.unwrap();
        assert_eq!(limit(&edited), Some(3), "{id}");

        let template = core_query_templates()
            .into_iter()
            .find(|template| template.id == id)
            .unwrap();
        service
            .reset_seed_node(&prepare_nodes_from_template(&template)?, true, false)
            .await?;
        let reset = service.get_node(id).await?.unwrap();
        assert_eq!(limit(&reset), None, "{id}");
        assert_eq!(
            QueryFields::from_node(&reset)?.filters,
            QueryFields::from_properties(&template.root_properties)?.filters,
            "{id}"
        );
    }
    Ok(())
}
