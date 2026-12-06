//! A context read returns the node's body: its children, theirs under them,
//! to a depth, cut at a node count, in the read's version. And a read finds
//! its node by a unique id prefix.

use anyhow::Result;
use nodespace_core::db::SqliteStore;
use nodespace_core::models::{Node, NodeUpdate};
use nodespace_core::ops::node_context_ops::{
    read_node_context, read_node_contexts, BodyNode, NodeContext, NodeContextInput,
    DEFAULT_BODY_DEPTH, MAX_BODY_DEPTH, MAX_BODY_NODES,
};
use nodespace_core::ops::query_ops::{run_saved_query_nodes, RunSavedQueryInput};
use nodespace_core::ops::OpsError;
use nodespace_core::services::{InsertPosition, NodeService};
use serde_json::json;
use std::sync::Arc;
use tempfile::TempDir;

async fn test_service() -> Result<(Arc<NodeService>, TempDir)> {
    let temp_dir = TempDir::new()?;
    let mut store = Arc::new(SqliteStore::new(temp_dir.path().join("test.db")).await?);
    let service = Arc::new(NodeService::new(&mut store).await?);
    Ok((service, temp_dir))
}

async fn create_with_id(
    service: &NodeService,
    id: Option<&str>,
    node_type: &str,
    content: &str,
) -> String {
    let mut node = Node::new(node_type.to_string(), content.to_string(), json!({}));
    if let Some(id) = id {
        node.id = id.to_string();
    }
    service
        .create_node(node)
        .await
        .unwrap_or_else(|e| panic!("creating the {node_type} '{content}' failed: {e}"))
}

async fn create(service: &NodeService, node_type: &str, content: &str) -> String {
    create_with_id(service, None, node_type, content).await
}

async fn create_child(
    service: &NodeService,
    parent: &str,
    node_type: &str,
    content: &str,
) -> String {
    let id = create(service, node_type, content).await;
    service
        .create_relationship(parent, "has_child", &id, json!({}))
        .await
        .unwrap_or_else(|e| panic!("placing '{content}' under {parent} failed: {e}"));
    id
}

async fn update(service: &NodeService, id: &str, update: NodeUpdate) {
    let version = service.get_node(id).await.unwrap().unwrap().version;
    service
        .update_node(id, version, update)
        .await
        .unwrap_or_else(|e| panic!("updating {id} failed: {e}"));
}

async fn try_read(
    service: &NodeService,
    node_id: &str,
    depth: usize,
) -> Result<NodeContext, OpsError> {
    read_node_context(
        service,
        NodeContextInput {
            node_id: node_id.to_string(),
            paths: Vec::new(),
            body_depth: depth,
        },
    )
    .await
}

async fn read(service: &NodeService, node_id: &str, depth: usize) -> NodeContext {
    try_read(service, node_id, depth)
        .await
        .unwrap_or_else(|e| panic!("reading {node_id} at depth {depth} failed: {e}"))
}

/// Each body node's content, indented two spaces per level.
fn outline(nodes: &[BodyNode]) -> Vec<String> {
    fn walk(nodes: &[BodyNode], level: usize, out: &mut Vec<String>) {
        for body_node in nodes {
            out.push(format!("{}{}", "  ".repeat(level), body_node.node.content));
            walk(&body_node.children, level + 1, out);
        }
    }
    let mut out = Vec::new();
    walk(nodes, 0, &mut out);
    out
}

/// A task whose body is a Behaviour section and a checklist under a header.
async fn task_with_body(service: &NodeService) -> (String, String, String) {
    let task = create(service, "task", "Ship the thing").await;
    let behaviour = create_child(service, &task, "header", "## Behaviour").await;
    create_child(service, &behaviour, "text", "It ships.").await;
    let criteria = create_child(service, &task, "header", "## Acceptance Criteria").await;
    let first = create_child(service, &criteria, "checkbox", "- [ ] It builds").await;
    create_child(service, &criteria, "checkbox", "- [ ] It runs").await;
    (task, criteria, first)
}

#[tokio::test]
async fn a_read_returns_the_whole_body_in_sibling_order() -> Result<()> {
    let (service, _temp) = test_service().await?;
    let (task, _, _) = task_with_body(&service).await;

    let context = read(&service, &task, DEFAULT_BODY_DEPTH).await;
    let body = context.body.expect("a depth above 0 reads the body");
    assert_eq!(
        outline(&body.children),
        [
            "## Behaviour",
            "  It ships.",
            "## Acceptance Criteria",
            "  - [ ] It builds",
            "  - [ ] It runs",
        ]
    );
    assert_eq!(body.node_count, 5);
    assert!(!body.depth_reached);
    assert!(!body.limit_reached);

    // The markdown holds the node and every body node, each under its id
    // and version.
    assert!(body
        .markdown
        .starts_with(&format!("<!-- {task} v1 -->\nShip the thing\n")));
    for line in [
        "## Behaviour",
        "It ships.",
        "## Acceptance Criteria",
        "- [ ] It builds",
        "- [ ] It runs",
    ] {
        assert!(
            body.markdown.contains(line),
            "{line} missing from:\n{}",
            body.markdown
        );
    }
    assert_eq!(body.markdown.matches("<!-- ").count(), 6);
    Ok(())
}

#[tokio::test]
async fn a_depth_of_zero_reads_no_body_and_a_depth_cuts_it() -> Result<()> {
    let (service, _temp) = test_service().await?;
    let (task, _, _) = task_with_body(&service).await;

    assert!(read(&service, &task, 0).await.body.is_none());

    let body = read(&service, &task, 1).await.body.unwrap();
    assert_eq!(
        outline(&body.children),
        ["## Behaviour", "## Acceptance Criteria"]
    );
    assert_eq!(body.node_count, 2);
    assert!(
        body.depth_reached,
        "the headers have children below depth 1"
    );
    assert!(!body.markdown.contains("It ships."), "{}", body.markdown);

    let refused = try_read(&service, &task, MAX_BODY_DEPTH + 1).await;
    assert!(
        matches!(&refused, Err(OpsError::InvalidParams(message)) if message.contains("at most")),
        "{refused:?}"
    );
    Ok(())
}

#[tokio::test]
async fn a_deep_outline_is_cut_at_the_default_depth() -> Result<()> {
    let (service, _temp) = test_service().await?;
    let root = create(&service, "text", "Outline").await;
    let mut parent = root.clone();
    for level in 1..=DEFAULT_BODY_DEPTH + 3 {
        parent = create_child(&service, &parent, "text", &format!("level {level}")).await;
    }

    let body = read(&service, &root, DEFAULT_BODY_DEPTH)
        .await
        .body
        .unwrap();
    assert_eq!(body.node_count, DEFAULT_BODY_DEPTH);
    assert!(body.depth_reached);
    assert!(body
        .markdown
        .contains(&format!("level {DEFAULT_BODY_DEPTH}\n")));
    assert!(!body
        .markdown
        .contains(&format!("level {}\n", DEFAULT_BODY_DEPTH + 1)));
    Ok(())
}

#[tokio::test]
async fn a_wide_body_is_cut_at_the_node_limit() -> Result<()> {
    let (service, _temp) = test_service().await?;
    let root = create(&service, "text", "Long list").await;
    for item in 0..MAX_BODY_NODES + 5 {
        create_child(&service, &root, "text", &format!("item {item}")).await;
    }

    let body = read(&service, &root, 1).await.body.unwrap();
    assert_eq!(body.node_count, MAX_BODY_NODES);
    assert_eq!(body.children.len(), MAX_BODY_NODES);
    assert!(body.limit_reached);
    assert_eq!(body.children[0].node.content, "item 0");
    Ok(())
}

#[tokio::test]
async fn an_archived_body_node_is_left_out_with_what_is_under_it() -> Result<()> {
    let (service, _temp) = test_service().await?;
    let (task, criteria, _) = task_with_body(&service).await;
    update(
        &service,
        &criteria,
        NodeUpdate::new().with_lifecycle_status("archived".to_string()),
    )
    .await;

    let body = read(&service, &task, DEFAULT_BODY_DEPTH)
        .await
        .body
        .unwrap();
    assert_eq!(outline(&body.children), ["## Behaviour", "  It ships."]);
    assert!(!body.markdown.contains("It builds"));
    Ok(())
}

#[tokio::test]
async fn the_version_covers_the_body() -> Result<()> {
    let (service, _temp) = test_service().await?;
    let (task, criteria, first) = task_with_body(&service).await;
    let before = read(&service, &task, DEFAULT_BODY_DEPTH).await.version;
    assert_eq!(
        read(&service, &task, DEFAULT_BODY_DEPTH).await.version,
        before
    );
    // The read without a body is another read, with another version.
    assert_ne!(read(&service, &task, 0).await.version, before);

    // An edit two levels down changes it.
    update(
        &service,
        &first,
        NodeUpdate::new().with_content("- [x] It builds".to_string()),
    )
    .await;
    let edited = read(&service, &task, DEFAULT_BODY_DEPTH).await.version;
    assert_ne!(edited, before);

    // So does a node added under the checklist.
    create_child(&service, &criteria, "checkbox", "- [ ] It is fast").await;
    let added = read(&service, &task, DEFAULT_BODY_DEPTH).await.version;
    assert_ne!(added, edited);

    // A reorder of two criteria.
    let version = node_version(&service, &first).await;
    service
        .reorder_node(&first, version, InsertPosition::End)
        .await
        .expect("reordering a criterion");
    let reordered = read(&service, &task, DEFAULT_BODY_DEPTH).await.version;
    assert_ne!(reordered, added);

    // A move of a criterion under the Behaviour heading.
    let behaviour = node_service_child(&service, &task, "## Behaviour").await;
    let version = node_version(&service, &first).await;
    service
        .move_node(&first, version, Some(&behaviour), InsertPosition::End)
        .await
        .expect("moving a criterion");
    assert_ne!(
        read(&service, &task, DEFAULT_BODY_DEPTH).await.version,
        reordered
    );
    Ok(())
}

#[tokio::test]
async fn a_shallow_read_fetches_no_deeper_than_one_level_past_its_depth() -> Result<()> {
    let (service, _temp) = test_service().await?;
    let (task, criteria, first) = task_with_body(&service).await;
    let below = create_child(&service, &first, "text", "A note under the criterion").await;

    let (_, nodes, _) = service.get_subtree_data_to_depth(&task, 2).await?;
    assert!(nodes.contains_key(&criteria));
    assert!(nodes.contains_key(&first));
    assert!(
        !nodes.contains_key(&below),
        "a node three levels down was fetched"
    );

    // The one level past the depth is what tells the walk the body goes on.
    let body = read(&service, &task, 1).await.body.expect("a body");
    assert!(body.depth_reached);
    Ok(())
}

async fn node_version(service: &NodeService, id: &str) -> i64 {
    service
        .get_node(id)
        .await
        .expect("reading a node")
        .expect("the node exists")
        .version
}

/// The child of `parent` whose content is `content`.
async fn node_service_child(service: &NodeService, parent: &str, content: &str) -> String {
    service
        .get_children(parent)
        .await
        .expect("reading the children")
        .into_iter()
        .find(|child| child.content == content)
        .unwrap_or_else(|| panic!("no child '{content}' under {parent}"))
        .id
}

#[tokio::test]
async fn a_unique_id_prefix_reads_its_node() -> Result<()> {
    let (service, _temp) = test_service().await?;
    let one = create_with_id(
        &service,
        Some("aaaa1111-0000-4000-8000-000000000001"),
        "text",
        "One",
    )
    .await;
    create_with_id(
        &service,
        Some("aaaa2222-0000-4000-8000-000000000001"),
        "text",
        "Two",
    )
    .await;
    create_with_id(
        &service,
        Some("aaaa2222-0000-4000-8000-000000000002"),
        "text",
        "Three",
    )
    .await;

    let context = read(&service, "aaaa1111", 0).await;
    assert_eq!(context.node.node.id, one);
    // Read in either case: ids are stored lowercase.
    assert_eq!(read(&service, "AAAA1111-0000", 0).await.node.node.id, one);

    // Several ids start with it: the matches are listed, nothing is read.
    match try_read(&service, "aaaa2222", 0).await {
        Err(OpsError::InvalidParams(message)) => {
            assert!(message.contains("matches 2 nodes"), "{message}");
            assert!(
                message.contains("aaaa2222-0000-4000-8000-000000000001 [text] Two"),
                "{message}"
            );
            assert!(
                message.contains("aaaa2222-0000-4000-8000-000000000002 [text] Three"),
                "{message}"
            );
        }
        other => panic!("expected the matches, got {other:?}"),
    }

    // None does, or the prefix is too short to be one.
    for unknown in ["bbbb1111", "aaaa111"] {
        match try_read(&service, unknown, 0).await {
            Err(OpsError::NotFound { id }) => assert_eq!(id, unknown),
            other => panic!("expected {unknown} not to be found, got {other:?}"),
        }
    }
    Ok(())
}

#[tokio::test]
async fn a_saved_query_run_reads_each_item_with_its_body() -> Result<()> {
    let (service, _temp) = test_service().await?;
    let (task, _, _) = task_with_body(&service).await;
    let query = service
        .create_node(Node::new(
            "query".to_string(),
            "Every task".to_string(),
            json!({ "target_type": "task", "filters": [] }),
        ))
        .await?;
    let run = run_saved_query_nodes(
        &service,
        RunSavedQueryInput {
            query: query.clone(),
            filters: Vec::new(),
            limit: None,
            max_rows: None,
        },
    )
    .await?;

    let items = read_node_contexts(&service, run.nodes, &run.query_id, &[], 1).await?;
    let item = items
        .items
        .iter()
        .find(|item| item.node.node.id == task)
        .unwrap();
    let body = item.body.as_ref().unwrap();
    assert_eq!(
        outline(&body.children),
        ["## Behaviour", "## Acceptance Criteria"]
    );
    // The item's version is the one a read of it at that depth returns: the
    // task mentions nothing, so a read by id returns what the item holds.
    assert_eq!(item.version, read(&service, &task, 1).await.version);
    Ok(())
}
