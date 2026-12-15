//! A decision links the design pages it shapes with the core relationship
//! `shapes`, which a page reads back as `shaped_by`. Only a decision may
//! declare the link, and only to a text node.

use anyhow::Result;
use nodespace_core::{db::SqliteStore, models::Node, ops::rel_ops, services::NodeService};
use serde_json::json;
use std::sync::Arc;
use tempfile::TempDir;

const DECISION: &str = "0b6f3c1e-5a52-4f7e-8a41-1d2f4c9a7b01";
const PAGE: &str = "0b6f3c1e-5a52-4f7e-8a41-1d2f4c9a7b02";
const TASK: &str = "0b6f3c1e-5a52-4f7e-8a41-1d2f4c9a7b03";
const OTHER_TEXT: &str = "0b6f3c1e-5a52-4f7e-8a41-1d2f4c9a7b04";

async fn service() -> Result<(Arc<NodeService>, TempDir)> {
    let dir = TempDir::new()?;
    let mut store = Arc::new(SqliteStore::new(dir.path().join("test.db")).await?);
    let svc = Arc::new(NodeService::new(&mut store).await?);
    for (id, node_type) in [
        (DECISION, "decision"),
        (PAGE, "text"),
        (TASK, "task"),
        (OTHER_TEXT, "text"),
    ] {
        svc.create_node(Node::new_with_id(
            id.to_string(),
            node_type.to_string(),
            format!("{node_type} node"),
            json!({}),
        ))
        .await?;
    }
    Ok((svc, dir))
}

fn get(node_id: &str, name: &str, direction: &str) -> rel_ops::GetRelatedInput {
    rel_ops::GetRelatedInput {
        node_id: node_id.to_string(),
        relationship_name: name.to_string(),
        direction: direction.to_string(),
    }
}

#[tokio::test]
async fn a_decision_links_a_page_and_both_ends_read_it() -> Result<()> {
    let (svc, _dir) = service().await?;
    svc.create_relationship(DECISION, "shapes", PAGE, json!({}))
        .await?;

    let pages = rel_ops::get_related_nodes(&svc, get(DECISION, "shapes", "out")).await?;
    assert_eq!(pages.count, 1);
    assert_eq!(pages.related_nodes[0]["id"], PAGE);

    let decisions = rel_ops::get_related_nodes(&svc, get(PAGE, "shaped_by", "out")).await?;
    assert_eq!(decisions.count, 1, "{decisions:?}");
    assert_eq!(decisions.related_nodes[0]["id"], DECISION);
    Ok(())
}

#[tokio::test]
async fn a_page_may_be_shaped_by_several_decisions() -> Result<()> {
    let (svc, _dir) = service().await?;
    svc.create_relationship(DECISION, "shapes", PAGE, json!({}))
        .await?;
    svc.create_relationship(DECISION, "shapes", OTHER_TEXT, json!({}))
        .await?;
    let pages = rel_ops::get_related_nodes(&svc, get(DECISION, "shapes", "out")).await?;
    assert_eq!(pages.count, 2);
    Ok(())
}

#[tokio::test]
async fn the_link_is_refused_from_another_type_and_to_another_type() -> Result<()> {
    let (svc, _dir) = service().await?;
    // From a task, which does not declare `shapes`.
    let from_task = svc
        .create_relationship(TASK, "shapes", PAGE, json!({}))
        .await;
    assert!(from_task.is_err(), "a task must not link with shapes");
    // To a task, which is not a text node.
    let to_task = svc
        .create_relationship(DECISION, "shapes", TASK, json!({}))
        .await;
    assert!(to_task.is_err(), "shapes must target a text node");
    Ok(())
}
