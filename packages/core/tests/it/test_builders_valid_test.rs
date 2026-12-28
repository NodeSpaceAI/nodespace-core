//! The test builders build values the real storage and operations accept: a
//! raw insert the store reads back as the node it describes, and a create
//! input the create operation takes without further fields.

use nodespace_core::db::SqliteStore;
use nodespace_core::ops::node_ops::{create_node, CreateNodeInput};
use nodespace_core::services::NodeService;
use nodespace_test_builders::{NodeBuilder, RawNodeInsert};
use serde_json::json;
use std::sync::Arc;
use tempfile::TempDir;

async fn service_in(dir: &TempDir) -> Arc<NodeService> {
    let mut store = Arc::new(
        SqliteStore::new(dir.path().join("test.db"))
            .await
            .expect("store opens"),
    );
    Arc::new(NodeService::new(&mut store).await.expect("service starts"))
}

#[tokio::test]
async fn a_raw_insert_is_a_row_the_store_reads_back_as_that_node() {
    let dir = TempDir::new().unwrap();
    let svc = service_in(&dir).await;
    let conn = libsql::Builder::new_local(dir.path().join("test.db"))
        .build()
        .await
        .unwrap()
        .connect()
        .unwrap();
    RawNodeInsert::new("raw-1", "text")
        .content("typed by hand")
        .title("By hand")
        .properties(json!({"note": {"a": 1}}))
        .version(3)
        .timestamps("2026-02-03T04:05:06Z")
        .execute(&conn)
        .await;
    let node = svc.get_node("raw-1").await.unwrap().expect("row is a node");
    assert_eq!(node.content, "typed by hand");
    assert_eq!(node.title.as_deref(), Some("By hand"));
    assert_eq!(node.version, 3);
    assert_eq!(node.lifecycle_status, "active");
    assert_eq!(node.created_at.to_rfc3339(), "2026-02-03T04:05:06+00:00");
}

#[tokio::test]
async fn a_raw_insert_with_or_replace_overwrites_a_row_of_the_same_id() {
    let dir = TempDir::new().unwrap();
    let svc = service_in(&dir).await;
    let conn = libsql::Builder::new_local(dir.path().join("test.db"))
        .build()
        .await
        .unwrap()
        .connect()
        .unwrap();
    RawNodeInsert::new("raw-2", "text")
        .content("one")
        .execute(&conn)
        .await;
    RawNodeInsert::new("raw-2", "text")
        .content("two")
        .or_replace()
        .execute(&conn)
        .await;
    assert_eq!(svc.get_node("raw-2").await.unwrap().unwrap().content, "two");
}

#[tokio::test]
async fn a_default_create_input_creates_a_root_node_appended_with_no_extras() {
    let dir = TempDir::new().unwrap();
    let svc = service_in(&dir).await;
    let out = create_node(
        &svc,
        CreateNodeInput::builder("text", "hello")
            .id("0b1c2d3e-0000-4000-8000-000000000001")
            .build(),
    )
    .await
    .unwrap();
    assert_eq!(out.node_id, "0b1c2d3e-0000-4000-8000-000000000001");
    assert!(out.parent_id.is_none());
    let node = svc
        .get_node("0b1c2d3e-0000-4000-8000-000000000001")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        (node.node_type.as_str(), node.content.as_str()),
        ("text", "hello")
    );
    assert_eq!(node.lifecycle_status, "active");
}

#[tokio::test]
async fn a_built_node_is_accepted_by_the_store_as_it_is() {
    let dir = TempDir::new().unwrap();
    let svc = service_in(&dir).await;
    let node = NodeBuilder::text("stored")
        .id("0b1c2d3e-0000-4000-8000-000000000002")
        .title("Stored")
        .build();
    svc.create_node(node).await.unwrap();
    let back = svc
        .get_node("0b1c2d3e-0000-4000-8000-000000000002")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(back.content, "stored");
}
