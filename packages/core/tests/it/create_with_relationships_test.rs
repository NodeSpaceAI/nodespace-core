//! `create_node` links the new node as it creates it: the node and every link
//! commit together, or none does.

use anyhow::Result;
use nodespace_core::{
    db::SqliteStore,
    models::Node,
    ops::{node_ops, rel_ops},
    schema::handle_create_schema,
    services::{InsertPositionOwned, NewRelationship, NodeService},
};
use serde_json::json;
use std::sync::Arc;
use tempfile::TempDir;

async fn service() -> Result<(Arc<NodeService>, TempDir)> {
    let dir = TempDir::new()?;
    let mut store = Arc::new(SqliteStore::new(dir.path().join("test.db")).await?);
    Ok((Arc::new(NodeService::new(&mut store).await?), dir))
}

async fn task(svc: &NodeService, content: &str) -> Result<String> {
    Ok(svc
        .create_node(Node::new(
            "task".to_string(),
            content.to_string(),
            json!({}),
        ))
        .await?)
}

fn link(name: &str, target_id: &str) -> NewRelationship {
    NewRelationship {
        name: name.to_string(),
        target_id: target_id.to_string(),
        edge_data: json!({}),
    }
}

fn input(content: &str, relationships: Vec<NewRelationship>) -> node_ops::CreateNodeInput {
    node_ops::CreateNodeInput {
        id: None,
        node_type: "task".to_string(),
        content: content.to_string(),
        parent_id: None,
        position: InsertPositionOwned::End,
        properties: json!({}),
        collections: Vec::new(),
        collection_ids: Vec::new(),
        lifecycle_status: None,
        relationships,
    }
}

async fn related(svc: &Arc<NodeService>, id: &str, name: &str, direction: &str) -> Result<usize> {
    let out = rel_ops::get_related_nodes(
        svc,
        rel_ops::GetRelatedInput {
            node_id: id.to_string(),
            relationship_name: name.to_string(),
            direction: direction.to_string(),
        },
    )
    .await?;
    Ok(out.count)
}

#[tokio::test]
async fn a_repeated_relationship_links_the_new_node_to_each_target() -> Result<()> {
    let (svc, _t) = service().await?;
    let a = task(&svc, "a").await?;
    let b = task(&svc, "b").await?;

    let out = node_ops::create_node(
        &svc,
        input("new", vec![link("blocks", &a), link("relates_to", &b)]),
    )
    .await?;

    assert_eq!(related(&svc, &out.node_id, "blocks", "out").await?, 1);
    assert_eq!(related(&svc, &out.node_id, "relates_to", "out").await?, 1);
    Ok(())
}

/// A type that declares `superseded_by` as an `in` name: the edge written
/// through it is stored forward, from the other node, as `supersedes`.
async fn create_adr_schema(svc: &Arc<NodeService>) -> Result<()> {
    handle_create_schema(
        svc,
        json!({
            "name": "link-create-adr",
            "fields": [],
            "relationships": [
                {
                    "name": "supersedes",
                    "targetType": "link-create-adr",
                    "direction": "out",
                    "cardinality": "one",
                    "reverseName": "superseded_by",
                    "reverseCardinality": "one"
                },
                {
                    "name": "superseded_by",
                    "targetType": "link-create-adr",
                    "direction": "in",
                    "cardinality": "one",
                    "reverseName": "supersedes",
                    "reverseCardinality": "one"
                }
            ]
        }),
    )
    .await
    .map_err(|e| anyhow::anyhow!("adr schema: {e}"))?;
    Ok(())
}

#[tokio::test]
async fn a_reverse_name_links_in_the_declared_direction() -> Result<()> {
    let (svc, _t) = service().await?;
    create_adr_schema(&svc).await?;
    let old = svc
        .create_node(Node::new(
            "link-create-adr".to_string(),
            "Old".to_string(),
            json!({}),
        ))
        .await?;

    // `new superseded_by old` reads "old supersedes new", and the stored edge
    // is the forward one, `old supersedes new`.
    let mut newer = input("New", vec![link("superseded_by", &old)]);
    newer.node_type = "link-create-adr".to_string();
    let out = node_ops::create_node(&svc, newer).await?;

    assert_eq!(related(&svc, &old, "supersedes", "out").await?, 1);
    assert_eq!(related(&svc, &out.node_id, "supersedes", "out").await?, 0);
    Ok(())
}

#[tokio::test]
async fn a_refused_link_creates_no_node() -> Result<()> {
    let (svc, _t) = service().await?;
    let a = task(&svc, "a").await?;
    let missing = uuid::Uuid::new_v4().to_string();

    for (case, relationships) in [
        (
            "unknown name",
            vec![link("blocks", &a), link("no_such_link", &a)],
        ),
        (
            "missing target",
            vec![link("blocks", &a), link("blocks", &missing)],
        ),
    ] {
        let err = node_ops::create_node(&svc, input(case, relationships))
            .await
            .expect_err(case);
        let message = err.to_string();
        assert!(
            message.contains("no_such_link") || message.contains(&missing),
            "{case}: the error names the pair: {message}"
        );
        let created = svc.query_nodes_by_type("task", false).await?;
        assert_eq!(created.len(), 1, "{case}: only the first task exists");
        assert_eq!(related(&svc, &a, "blocks", "in").await?, 0, "{case}");
    }
    Ok(())
}

#[tokio::test]
async fn member_of_files_the_node_into_the_collection() -> Result<()> {
    let (svc, _t) = service().await?;
    let collection = svc
        .create_node(Node::new(
            "collection".to_string(),
            "Reading".to_string(),
            json!({}),
        ))
        .await?;

    let out =
        node_ops::create_node(&svc, input("new", vec![link("member_of", &collection)])).await?;

    assert_eq!(out.collection_ids, vec![collection.clone()]);
    assert_eq!(related(&svc, &out.node_id, "member_of", "out").await?, 1);
    Ok(())
}

#[tokio::test]
async fn has_child_is_refused_and_creates_nothing() -> Result<()> {
    let (svc, _t) = service().await?;
    let a = task(&svc, "a").await?;

    let err = node_ops::create_node(&svc, input("new", vec![link("has_child", &a)]))
        .await
        .expect_err("has_child");
    assert!(err.to_string().contains("has_child"), "{err}");
    assert_eq!(svc.query_nodes_by_type("task", false).await?.len(), 1);
    Ok(())
}

/// A reverse name derived from another type's declaration (`project` for a
/// project's `tasks`) is stored as the forward edge from the other node.
#[tokio::test]
async fn a_derived_reverse_name_is_stored_as_the_forward_edge() -> Result<()> {
    let (svc, _t) = service().await?;
    let project = svc
        .create_node(Node::new(
            "project".to_string(),
            "Roadmap".to_string(),
            json!({}),
        ))
        .await?;

    let out = node_ops::create_node(&svc, input("new", vec![link("project", &project)])).await?;

    assert_eq!(related(&svc, &project, "tasks", "out").await?, 1);
    assert_eq!(related(&svc, &out.node_id, "project", "in").await?, 1);
    Ok(())
}

/// The other end of a built-in relationship is not written by a create either:
/// `child_of` would make the target the child's parent.
#[tokio::test]
async fn a_built_in_reverse_name_is_refused_and_creates_nothing() -> Result<()> {
    let (svc, _t) = service().await?;
    let a = task(&svc, "a").await?;

    let err = node_ops::create_node(&svc, input("new", vec![link("child_of", &a)]))
        .await
        .expect_err("child_of");
    assert!(err.to_string().contains("child_of"), "{err}");
    assert_eq!(svc.query_nodes_by_type("task", false).await?.len(), 1);
    Ok(())
}

/// A node created under a parent takes its links in the same transaction as
/// its parent edge: a refused link leaves neither.
#[tokio::test]
async fn links_and_a_parent_commit_together_or_not_at_all() -> Result<()> {
    let (svc, _t) = service().await?;
    let parent = task(&svc, "parent").await?;
    let a = task(&svc, "a").await?;

    let mut child = input("child", vec![link("blocks", &a)]);
    child.parent_id = Some(parent.clone());
    let out = node_ops::create_node(&svc, child).await?;
    assert_eq!(related(&svc, &out.node_id, "blocks", "out").await?, 1);
    assert_eq!(related(&svc, &parent, "has_child", "out").await?, 1);

    let mut refused = input("refused", vec![link("no_such_link", &a)]);
    refused.parent_id = Some(parent.clone());
    node_ops::create_node(&svc, refused)
        .await
        .expect_err("an undeclared name");
    assert_eq!(related(&svc, &parent, "has_child", "out").await?, 1);
    assert_eq!(svc.query_nodes_by_type("task", false).await?.len(), 3);
    Ok(())
}

/// The same collection named twice is joined once.
#[tokio::test]
async fn a_repeated_member_of_joins_the_collection_once() -> Result<()> {
    let (svc, _t) = service().await?;
    let collection = svc
        .create_node(Node::new(
            "collection".to_string(),
            "Reading".to_string(),
            json!({}),
        ))
        .await?;

    let out = node_ops::create_node(
        &svc,
        input(
            "new",
            vec![
                link("member_of", &collection),
                link("member_of", &collection),
            ],
        ),
    )
    .await?;

    assert_eq!(out.collection_ids, vec![collection]);
    assert_eq!(related(&svc, &out.node_id, "member_of", "out").await?, 1);
    Ok(())
}

/// An issue extends task, so it takes the project link a task does.
#[tokio::test]
async fn an_issue_takes_the_project_link() -> Result<()> {
    let (svc, _t) = service().await?;
    let project = svc
        .create_node(Node::new(
            "project".to_string(),
            "Roadmap".to_string(),
            json!({}),
        ))
        .await?;

    let mut issue = input("an issue", vec![link("project", &project)]);
    issue.node_type = "issue".to_string();
    let out = node_ops::create_node(&svc, issue).await?;

    assert_eq!(related(&svc, &project, "tasks", "out").await?, 1);
    assert_eq!(related(&svc, &out.node_id, "project", "in").await?, 1);
    Ok(())
}

/// The three links the question-task guidance puts on one create: the person
/// who owes the answer, the project, and the task the question blocks.
#[tokio::test]
async fn the_question_task_links_are_written_in_one_create() -> Result<()> {
    let (svc, _t) = service().await?;
    let person = svc
        .create_node(Node::new(
            "person".to_string(),
            String::new(),
            json!({ "first_name": "Rowan", "last_name": "Price" }),
        ))
        .await?;
    let project = svc
        .create_node(Node::new(
            "project".to_string(),
            "Roadmap".to_string(),
            json!({}),
        ))
        .await?;
    let stopped = task(&svc, "stopped").await?;

    let out = node_ops::create_node(
        &svc,
        input(
            "question",
            vec![
                link("assignee", &person),
                link("project", &project),
                link("blocks", &stopped),
            ],
        ),
    )
    .await?;

    assert_eq!(related(&svc, &person, "tasks", "out").await?, 1);
    assert_eq!(related(&svc, &project, "tasks", "out").await?, 1);
    assert_eq!(related(&svc, &out.node_id, "blocks", "out").await?, 1);
    Ok(())
}
